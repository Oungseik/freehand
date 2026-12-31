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
    tungstenite::{self, Bytes, Message, client::IntoClientRequest, http::HeaderValue},
};

use crate::{
    RejectedInput, Reply, Request, RetryPolicy, decode::context_exhausted, request::Baseline,
    stream::Stream,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("recording the model request failed: {0}")]
    Recording(anyhow::Error),
    #[error("{0}")]
    Configuration(&'static str),
    // Resolve these before HTTP backoff or input repair. A retryable status
    // or Retry-After header cannot make the same request fit or restore credit.
    #[error("OpenAI: {message}")]
    ContextOverflow {
        status: Option<u16>,
        message: String,
    },
    #[error("OpenAI: the account has no credit or quota left. {message}")]
    QuotaExhausted {
        status: Option<u16>,
        message: String,
    },
    #[error(
        "The request is too large (HTTP 413): {0}\nEarlier images count toward the size limit. Try fewer or smaller attachments, or start a new conversation."
    )]
    PayloadTooLarge(String),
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
            Self::ContextOverflow { status, .. } | Self::QuotaExhausted { status, .. } => *status,
            Self::PayloadTooLarge(_) => Some(413),
            Self::PlanLimit => Some(429),
            _ => None,
        }
    }

    pub fn needs_refresh(&self) -> bool {
        matches!(self, Self::Http { status: 401, .. })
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
        let kind = err["type"].as_str().unwrap_or_default();
        let status = status.or_else(|| {
            body["status"]
                .as_u64()
                .or_else(|| body["status_code"].as_u64())
                .or_else(|| err["status"].as_u64())
                .or_else(|| err["status_code"].as_u64())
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
            _ if kind == "invalid_request_error" || rejected.is_some() => Some(400),
            _ => None,
        });
        let codes = [code, kind];
        if codes.into_iter().any(quota_exhausted) {
            return Self::QuotaExhausted { status, message };
        }
        if codes.into_iter().any(context_exhausted)
            || codes.contains(&"prompt_token_limit_exceeded")
            || (!codes.contains(&"rate_limit_exceeded") && overflow_detail(status, detail))
        {
            return Self::ContextOverflow { status, message };
        }
        match status {
            Some(413) => Self::PayloadTooLarge(message),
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

    // Never persist provider text, handshake headers or credentials in diagnostics.
    fn diagnostic(&self) -> &'static str {
        match self {
            Self::Connection(reason) | Self::Interrupted(reason) | Self::Configuration(reason) => {
                reason
            }
            Self::Http { .. } => "HTTP error",
            Self::ContextOverflow { .. } => "context overflow",
            Self::QuotaExhausted { .. } => "quota exhausted",
            Self::PayloadTooLarge(_) => "request too large",
            Self::MissingResponse => "previous response unavailable",
            Self::Model(_) => "model error",
            Self::Refusal => "refusal",
            Self::PlanLimit => "plan limit",
            Self::Recording(_) => "recording error",
        }
    }

    fn redact(mut self, token: &str) -> Self {
        if let Self::Http { message, .. }
        | Self::Model(message)
        | Self::ContextOverflow { message, .. }
        | Self::QuotaExhausted { message, .. }
        | Self::PayloadTooLarge(message) = &mut self
        {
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
                let body = response.body().as_deref().unwrap_or_default();
                let mut err = match serde_json::from_slice(body) {
                    Ok(data) => Self::reported(&data, Some(status)),
                    // Inspect a plain-text rejection, but never echo a proxy page
                    // or a partial handshake body into the session.
                    Err(_)
                        if std::str::from_utf8(body)
                            .is_ok_and(|s| overflow_detail(Some(status), s)) =>
                    {
                        return Self::ContextOverflow {
                            status: Some(status),
                            message: "Context window exceeded".into(),
                        };
                    }
                    Err(_) => Self::reported(
                        &Value::String("Responses WebSocket upgrade failed".into()),
                        Some(status),
                    ),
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

fn quota_exhausted(code: &str) -> bool {
    matches!(
        code,
        "credit_balance_exhausted"
            | "insufficient_quota"
            | "quota_exceeded"
            | "usage_limit_reached"
            | "billing_hard_limit_reached"
    )
}

// Adapted from runtime/compaction.py (see ../../core/data/compaction-LICENSE).
// A 413 by itself is a byte limit, not evidence of a full model window.
fn overflow_detail(status: Option<u16>, detail: &str) -> bool {
    let message = detail.to_ascii_lowercase();
    let has = |phrases: &[&str]| phrases.iter().any(|p| message.contains(p));
    if status == Some(429) || has(&["rate limit", "too many requests", "throttl"]) {
        return false;
    }
    if has(&[
        "prompt too long",
        "prompt is too long",
        "maximum prompt length",
        "prompt token limit exceeded",
        "exceeded model token limit",
        "reduce the length of the messages",
        "exceeds the available context size",
        "exceeded the model's context size",
    ]) {
        return true;
    }
    // Don't pair an exceeded byte limit with a separate aside about context.
    message.split(['\n', ';', '(', ')']).any(|clause| {
        if clause.contains("maximum context")
            && (status != Some(413) || clause.contains("exceed") || clause.contains("tokens"))
        {
            return true;
        }
        let after = |phrase| {
            clause
                .split_once(phrase)
                .map(|(_, rest)| rest)
                .unwrap_or("")
        };
        [
            "context length",
            "context window",
            "context_length",
            "context_window",
        ]
        .iter()
        .any(|phrase| {
            after(*phrase).contains("exceed")
                || (status != Some(413) && after(*phrase).contains("limit"))
        }) || after("exceeds").contains("context window")
            || after("exceeds").contains("context length")
            || after("input token count").contains("exceeds")
    })
}

/// Text is provisional until the response completes. A reconnect replaces it.
pub enum Progress<'a> {
    Text(&'a str),
    Reconnected,
    Reconnect {
        attempt: u64,
        wait: Duration,
        reason: &'static str,
    },
}

/// Event and pong offsets are relative to the start of the request write.
/// A reused socket has no connect time. Control frames are not model events.
#[derive(Default, serde::Serialize)]
pub struct TransportStats {
    connect_ms: Option<u128>,
    write_ms: Option<u128>,
    first_event_ms: Option<u128>,
    last_event_ms: Option<u128>,
    last_pong_ms: Option<u128>,
    error_type: Option<&'static str>,
}

pub enum Attempt<'a> {
    ConnectFailed {
        elapsed_ms: u128,
        reason: &'static str,
        status: Option<u16>,
    },
    Sending(&'a Value),
    Received(&'a Result<Reply, Error>, TransportStats),
}

const REUSE_LIMIT: Duration = Duration::from_secs(60);
const PROBE_AFTER: Duration = Duration::from_secs(20);
const PONG_TIMEOUT: Duration = Duration::from_secs(10);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Connection {
    socket: Socket,
    identity: [u8; 32],
    baseline: Option<Baseline>,
    last_active: Instant,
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
            last_active: Instant::now(),
        })
    }
    // Check transport liveness independently of the model deadline. A matching
    // pong buys another quiet interval, never more time for the model event.
    async fn next_event(
        &mut self,
        started: Instant,
        deadline: Instant,
        timeout_reason: &'static str,
        stats: &mut TransportStats,
    ) -> Result<Bytes, Error> {
        let mut probe = Instant::now() + PROBE_AFTER;
        let mut pending = None;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Interrupted(timeout_reason));
            }
            if now >= probe {
                if pending.is_some() {
                    return Err(Error::Interrupted("pong timeout"));
                }
                let nonce = Bytes::copy_from_slice(&started.elapsed().as_nanos().to_be_bytes());
                probe = now + PONG_TIMEOUT;
                timeout_at(
                    probe.min(deadline),
                    self.socket.send(Message::Ping(nonce.clone())),
                )
                .await
                .map_err(|_| Error::Interrupted("ping write timeout"))?
                .map_err(|_| Error::Interrupted("could not send ping"))?;
                pending = Some(nonce);
            }
            let Ok(message) = timeout_at(probe.min(deadline), self.socket.next()).await else {
                continue;
            };
            match message {
                Some(Ok(msg @ (Message::Text(_) | Message::Binary(_)))) => {
                    return Ok(msg.into_data());
                }
                Some(Ok(Message::Pong(payload))) if pending.as_ref() == Some(&payload) => {
                    stats.last_pong_ms = Some(started.elapsed().as_millis());
                    pending = None;
                    probe = Instant::now() + PROBE_AFTER;
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                _ => {
                    return Err(Error::Interrupted(
                        "socket closed before response.completed",
                    ));
                }
            }
        }
    }

    async fn exchange(
        &mut self,
        body: &Value,
        policy: RetryPolicy,
        stats: &mut TransportStats,
        mut delta: impl FnMut(&str),
    ) -> Result<(Option<String>, Reply), Error> {
        let idle = Duration::from_millis(policy.stream_idle_timeout_ms);
        let write = Duration::from_millis(policy.stream_write_timeout_ms).min(idle);
        let first = Duration::from_millis(policy.stream_first_event_timeout_ms).min(idle);
        let message = Message::text(body.to_string());
        let started = Instant::now();
        let sent = timeout(write, self.socket.send(message)).await;
        stats.write_ms = Some(started.elapsed().as_millis());
        sent.map_err(|_| Error::Interrupted("write timeout"))?
            .map_err(|_| Error::Interrupted("could not send request"))?;
        let mut stream = Stream::default();
        let mut wait = first;
        let mut reason = "first event timeout";
        loop {
            let data = self
                .next_event(started, Instant::now() + wait, reason, stats)
                .await?;
            let elapsed = started.elapsed().as_millis();
            stats.first_event_ms.get_or_insert(elapsed);
            stats.last_event_ms = Some(elapsed);
            if let Some(reply) = stream.push(&data, &mut delta)? {
                self.last_active = Instant::now();
                return Ok(reply);
            }
            wait = idle;
            reason = "idle timeout";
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
        let settings = request.settings();
        let mut conn = self.connection.take().filter(|c| {
            c.last_active.elapsed() < REUSE_LIMIT && c.identity == Connection::identity(&request)
        });
        loop {
            // Only build and trace a request once there is a socket to send it on.
            let mut stats = TransportStats::default();
            let socket = match conn.take() {
                Some(c) => Ok(c),
                None => {
                    let started = Instant::now();
                    let opened = Connection::open(&request).await;
                    stats.connect_ms = Some(started.elapsed().as_millis());
                    opened
                }
            };
            let err = match socket {
                Err(err) => {
                    record(Attempt::ConnectFailed {
                        elapsed_ms: stats.connect_ms.unwrap_or_default(),
                        reason: err.diagnostic(),
                        status: err.status(),
                    })
                    .map_err(Error::Recording)?;
                    err.redact(request.access.bearer())
                }
                Ok(mut c) => {
                    retries.connected(&mut progress);
                    let (body, fingerprint) = request.body(&settings, c.baseline.as_ref());
                    record(Attempt::Sending(&body)).map_err(Error::Recording)?;
                    let mut streamed = false;
                    let result = c
                        .exchange(&body, request.api.retry, &mut stats, |s| {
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
                    stats.error_type = result.as_ref().err().map(Error::diagnostic);
                    record(Attempt::Received(&result, stats)).map_err(Error::Recording)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use tungstenite::http::Response;

    #[test]
    fn terminal_limits_preserve_status_but_never_echo_credentials() {
        for (status, code) in [
            (413, "request_too_large"),
            (503, "context_length_exceeded"),
            (401, "insufficient_quota"),
        ] {
            let body = serde_json::json!({"code":code, "message":"fixture-secret\nrejected"});
            let error = Error::reported(&body, Some(status)).redact("fixture-secret");
            assert_eq!(error.status(), Some(status));
            assert!(!error.needs_refresh());
            assert!(!error.to_string().contains("fixture-secret"));
            assert!(error.to_string().contains("[redacted]rejected"));
        }
        assert!(
            Error::reported(&serde_json::json!({"code":"invalid_token"}), None).needs_refresh()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn handshake_limits_bypass_retry_after_without_spending_the_retry() {
        let handshake = |status, body: &str| {
            let response = Response::builder()
                .status(status)
                .header("retry-after", "10")
                .body(Some(body.as_bytes().to_vec()))
                .unwrap();
            Error::handshake(tungstenite::Error::Http(Box::new(response)))
        };
        let mut retries = RetryPolicy {
            request_max_retries: 1,
            ..Default::default()
        }
        .retries();
        for error in [
            handshake(
                503,
                r#"{"error":{"message":"Maximum context length exceeded"}}"#,
            ),
            handshake(503, "Prompt is too long"),
            handshake(429, r#"{"error":{"code":"credit_balance_exhausted"}}"#),
            handshake(413, ""),
        ] {
            assert!(
                !retries
                    .wait(&error, |_| panic!("unexpected retry for {error}"))
                    .await
            );
        }
        let transient = handshake(503, "unavailable");
        let start = Instant::now();
        assert!(retries.wait(&transient, |_| {}).await);
        assert_eq!(start.elapsed(), Duration::from_secs(10));
    }
}
