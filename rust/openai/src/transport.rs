use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{
    net::TcpStream,
    time::{Instant, timeout, timeout_at},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{self, Message, client::IntoClientRequest, http::HeaderValue},
};

use crate::{RejectedInput, Reply, Request, request::Baseline, stream::Stream};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("recording the model request failed: {0}")]
    Recording(anyhow::Error),
    #[error("{0}")]
    Configuration(&'static str),
    #[error("OpenAI {status}: {message}")]
    Http {
        status: u16,
        message: String,
        param: Option<String>,
        rejected: Option<RejectedInput>,
        retry_after: Option<Duration>,
    },
    #[error("{0}")]
    Connection(&'static str),
    #[error("Responses WebSocket interrupted: {0}")]
    Interrupted(&'static str),
    #[error("OpenAI: {0}")]
    Model(String),
    #[error("the model refused this request")]
    Refusal,
    #[error(
        "ChatGPT usage limit reached. Check https://chatgpt.com/settings/usage before trying again."
    )]
    PlanLimit,
    #[error("The previous response is no longer available on this socket")]
    MissingResponse,
}

impl Error {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } => Some(*status),
            Self::PlanLimit => Some(429),
            _ => None,
        }
    }

    pub fn rejected_input(&self) -> Option<&RejectedInput> {
        match self {
            Self::Http {
                rejected: Some(rejection),
                ..
            } if !rejection.is_empty() => Some(rejection),
            _ => None,
        }
    }

    /// A bad request can also be a bad model, tool schema or plan setting.
    /// Only a diagnostic about the input history justifies changing that history.
    pub fn rejects_input(&self) -> bool {
        let Self::Http {
            status: 400 | 422,
            param,
            message,
            ..
        } = self
        else {
            return false;
        };
        if let Some(field) = param {
            return field == "input" || field.starts_with("input[") || field.starts_with("input.");
        }
        let text = message.to_ascii_lowercase();
        text.contains("no tool call found for function call output")
            || text.contains("no tool output found for function call")
            || text.contains("invalid_encrypted_content")
            || (text.contains("input[") || text.contains("input."))
                && [
                    "missing field",
                    "invalid type",
                    "unknown variant",
                    "unknown field",
                    "invalid value",
                    "missing required parameter",
                    "unsupported value",
                ]
                .iter()
                .any(|reason| text.contains(reason))
    }

    pub(crate) fn reported(body: &Value, status: Option<u16>) -> Self {
        let err = body.get("error").filter(|v| !v.is_null()).unwrap_or(body);
        let code = err["code"].as_str().unwrap_or_default();
        let status = status.or_else(|| {
            body["status"]
                .as_u64()
                .or_else(|| body["status_code"].as_u64())
                .or_else(|| err["status"].as_u64())
                .and_then(|s| u16::try_from(s).ok())
        });
        let detail = err["message"]
            .as_str()
            .or_else(|| err.as_str())
            .unwrap_or("request failed");
        let rejected = RejectedInput::classify(code, detail, err["param"].as_str());
        let message = match code {
            "previous_response_not_found" | "previous_response_id_not_found" => {
                return Self::MissingResponse;
            }
            "websocket_connection_limit_reached" | "websocket_connection_expired" => {
                return Self::Interrupted("socket lifetime expired");
            }
            "subscription_sharing_usage_limit_exceeded" => return Self::PlanLimit,
            "subscription_sharing_user_not_eligible" => {
                "ChatGPT plan access is unavailable for this account or workspace.".to_owned()
            }
            "subscription_sharing_unsupported_capability" => format!(
                "Unsupported ChatGPT plan option {}. {detail}",
                err["param"].as_str().unwrap_or("")
            ),
            "" => detail.to_owned(),
            _ => format!("{code}: {detail}"),
        };
        let status = status.or(match code {
            "invalid_api_key"
            | "token_expired"
            | "invalid_token"
            | "subscription_sharing_invalid_user" => Some(401),
            "invalid_request_error"
            | "validation_error"
            | "invalid_encrypted_content"
            | "context_length_exceeded" => Some(400),
            "rate_limit_exceeded" => Some(429),
            "server_error" | "subscription_sharing_usage_unavailable" => Some(503),
            // response.failed can carry only a typed error, with neither an
            // HTTP status nor a specific error code.
            _ if err["type"] == "invalid_request_error" || rejected.is_some() => Some(400),
            _ => None,
        });
        match status {
            Some(status) => Self::Http {
                status,
                message,
                rejected: rejected.filter(|_| matches!(status, 200 | 400 | 422)),
                param: err["param"]
                    .as_str()
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned),
                retry_after: None,
            },
            None => Self::Model(message),
        }
    }

    fn redact(mut self, token: &str) -> Self {
        if let Self::Http { message, .. } | Self::Model(message) = &mut self {
            *message = message
                .replace(token, "[redacted]")
                .chars()
                .take(1500)
                .filter(|c| !c.is_control())
                .collect();
        }
        self
    }

    fn handshake(err: tungstenite::Error) -> Self {
        match err {
            tungstenite::Error::Http(response) => {
                let status = response.status().as_u16();
                let mut err = if let Some(data) = response
                    .body()
                    .as_deref()
                    .and_then(|v| serde_json::from_slice(v).ok())
                {
                    Self::reported(&data, Some(status))
                } else {
                    Self::Http {
                        status,
                        message: "Responses WebSocket upgrade failed".into(),
                        param: None,
                        rejected: None,
                        retry_after: None,
                    }
                };
                if let Self::Http { retry_after, .. } = &mut err {
                    *retry_after = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok()?.parse().ok())
                        .and_then(|s| Duration::try_from_secs_f64(s).ok());
                }
                err
            }
            // The rustls connector also reports certificate failures as invalid I/O data.
            tungstenite::Error::Io(e) => match e.kind() {
                std::io::ErrorKind::InvalidData => {
                    Self::Configuration("Invalid TLS or WebSocket handshake")
                }
                std::io::ErrorKind::PermissionDenied => {
                    Self::Configuration("WebSocket connection denied")
                }
                _ => Self::Connection("Responses WebSocket unavailable: could not reach OpenAI"),
            },
            tungstenite::Error::Tls(_) => {
                Self::Configuration("Could not establish TLS with the OpenAI WebSocket endpoint")
            }
            _ => Self::Interrupted(
                "could not open the socket. Check that the network allows WebSockets",
            ),
        }
    }
}

/// Text is provisional until the response completes. A reconnect replaces it.
pub enum Progress<'a> {
    Text(&'a str),
    Reconnect {
        attempt: u64,
        wait: Duration,
        reason: &'static str,
    },
}

pub enum Attempt<'a> {
    Sending(&'a Value),
    Received(&'a Result<Reply, Error>),
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Connection {
    socket: Socket,
    identity: [u8; 32],
    baseline: Option<Baseline>,
}

impl Connection {
    fn identity(req: &Request<'_>) -> [u8; 32] {
        Sha256::new()
            .chain_update(req.access.bearer())
            .chain_update([0])
            .chain_update(req.session_id)
            .chain_update(req.access.catalog_url())
            .finalize()
            .into()
    }
    async fn open(req: &Request<'_>) -> Result<Self, Error> {
        let uri = match req.access.fixture {
            Some(addr) => format!("ws://{addr}/v1/responses"),
            None => "wss://api.openai.com/v1/responses".into(),
        };
        let mut upgrade = uri
            .into_client_request()
            .map_err(|_| Error::Configuration("invalid WebSocket URL"))?;
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", req.access.bearer()))
            .map_err(|_| Error::Configuration("invalid OAuth access token"))?;
        auth.set_sensitive(true);
        let headers = upgrade.headers_mut();
        headers.insert("authorization", auth);
        headers.insert(
            "user-agent",
            HeaderValue::from_static(concat!("freehand/", env!("CARGO_PKG_VERSION"))),
        );
        let (socket, _) = timeout(
            Duration::from_secs(30),
            connect_async_with_config(upgrade, None, true),
        )
        .await
        .map_err(|_| Error::Connection("Responses WebSocket unavailable: connection timed out"))?
        .map_err(Error::handshake)?;
        Ok(Self {
            socket,
            identity: Self::identity(req),
            baseline: None,
        })
    }
    async fn exchange(
        &mut self,
        body: &Value,
        idle: Duration,
        mut delta: impl FnMut(&str),
    ) -> Result<(Option<String>, Reply), Error> {
        timeout(idle, self.socket.send(Message::text(body.to_string())))
            .await
            .map_err(|_| Error::Interrupted("write timeout"))?
            .map_err(|_| Error::Interrupted("could not send request"))?;
        let mut stream = Stream::default();
        // A transport heartbeat does not mean the model is still responding.
        let mut deadline = Instant::now() + idle;
        loop {
            let message = timeout_at(deadline, self.socket.next())
                .await
                .map_err(|_| Error::Interrupted("idle timeout"))?;
            let done = match message {
                Some(Ok(Message::Text(text))) => stream.push(text.as_bytes(), &mut delta)?,
                Some(Ok(Message::Binary(bytes))) => stream.push(&bytes, &mut delta)?,
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
                _ => {
                    return Err(Error::Interrupted(
                        "socket closed before response.completed",
                    ));
                }
            };
            deadline = Instant::now() + idle;
            if let Some(reply) = done {
                return Ok(reply);
            }
        }
    }
}

/// One in-flight response. A cancelled future drops the checked-out socket and
/// its continuation together, so a late frame can never enter a later turn.
#[derive(Default)]
pub struct Client {
    connection: Option<Connection>,
}

impl Client {
    pub fn reset(&mut self) {
        self.connection = None;
    }
    pub fn invalidate_context(&mut self) {
        if let Some(conn) = self.connection.as_mut() {
            conn.baseline = None;
        }
    }

    pub async fn complete(&mut self, request: Request<'_>) -> Result<Reply, Error> {
        let mut retries = request.api.retry.retries();
        self.observe(request, &mut retries, |_| {}, |_| Ok(()))
            .await
    }

    pub async fn observe(
        &mut self,
        request: Request<'_>,
        retries: &mut crate::Retries,
        mut progress: impl FnMut(Progress<'_>) + Send,
        mut record: impl FnMut(Attempt<'_>) -> anyhow::Result<()> + Send,
    ) -> Result<Reply, Error> {
        let idle = Duration::from_millis(request.api.retry.stream_idle_timeout_ms);
        let settings = request.settings();
        let mut conn = self
            .connection
            .take()
            .filter(|c| c.identity == Connection::identity(&request));
        loop {
            // Only build and trace a request once there is a socket to send it on.
            let socket = match conn.take() {
                Some(c) => Ok(c),
                None => Connection::open(&request).await,
            };
            let err = match socket {
                Err(err) => err.redact(request.access.bearer()),
                Ok(mut c) => {
                    let (body, fingerprint) = request.body(&settings, c.baseline.as_ref());
                    record(Attempt::Sending(&body)).map_err(Error::Recording)?;
                    let mut streamed = false;
                    let result = c
                        .exchange(&body, idle, |s| {
                            streamed = true;
                            progress(Progress::Text(s));
                        })
                        .await
                        .map(|(id, reply)| {
                            c.baseline = fingerprint
                                .and_then(|input| input.completed(id, settings.clone(), &reply));
                            reply
                        })
                        .map_err(|mut e| {
                            if let Error::Http {
                                rejected: Some(target),
                                param,
                                ..
                            } = &mut e
                            {
                                target.locate(
                                    param.as_deref(),
                                    request.items,
                                    c.baseline.as_ref(),
                                    &body,
                                );
                            }
                            e.redact(request.access.bearer())
                        });
                    record(Attempt::Received(&result)).map_err(Error::Recording)?;
                    match result {
                        Ok(reply) => {
                            self.connection = Some(c);
                            if !streamed && !reply.text.is_empty() {
                                progress(Progress::Text(&reply.text));
                            }
                            return Ok(reply);
                        }
                        Err(Error::MissingResponse)
                            if !streamed && body.get("previous_response_id").is_some() =>
                        {
                            // The server evicted its prefix. Resend the whole transcript once.
                            c.baseline = None;
                            conn = Some(c);
                            continue;
                        }
                        Err(err) => err,
                    }
                }
            };
            if !retries.wait(&err, &mut progress).await {
                return Err(err);
            }
        }
    }
}
