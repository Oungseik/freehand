use std::time::{Duration, SystemTime};

use reqwest::{Url, header, redirect};
use serde_json::Value;

use crate::{Api, Provider, Reply, Request, stream};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("recording the model request failed: {0}")]
    Recording(anyhow::Error),
    #[error("{0}")]
    Configuration(&'static str),
    #[error("HTTP {status}: {message}")]
    Http {
        status: u16,
        message: String,
        retry_after: Option<Duration>,
    },
    #[error("model request failed: {0}")]
    Network(reqwest::Error),
    #[error("model response interrupted: {0}")]
    Interrupted(&'static str),
    #[error("model error: {0}")]
    Model(String),
    #[error("the model refused this request")]
    Refusal,
    #[error(
        "ChatGPT usage limit reached for this app or plan. Check https://chatgpt.com/settings/usage before trying again."
    )]
    PlanLimit,
}

impl Error {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } => Some(*status),
            Self::PlanLimit => Some(429),
            _ => None,
        }
    }

    pub(crate) fn model(error: &Value) -> Self {
        if error["code"] == "subscription_sharing_usage_limit_exceeded" {
            return Self::PlanLimit;
        }
        Self::Model(Self::detail(error, "the provider reported a failure"))
    }

    fn detail(error: &Value, default: &str) -> String {
        let message = error["message"]
            .as_str()
            .or_else(|| error.as_str())
            .unwrap_or(default);
        match error["code"].as_str() {
            Some("context_length_exceeded") => format!("context_length_exceeded: {message}"),
            Some("subscription_sharing_user_not_eligible") =>
                "ChatGPT plan access is unavailable for this account or workspace. Check the selected account and workspace policy.".into(),
            Some("subscription_sharing_unsupported_capability") => {
                let param = error["param"].as_str().unwrap_or("request option");
                format!("ChatGPT plan does not support {param}. {message}")
            }
            _ => message.to_owned(),
        }
    }

    fn redact(mut self, key: Option<&str>) -> Self {
        if let Self::Http { message, .. } | Self::Model(message) = &mut self {
            if let Some(key) = key.filter(|s| !s.is_empty()) {
                *message = message.replace(key, "[redacted]");
            }
            *message = message
                .chars()
                .take(1500)
                .filter(|c| !c.is_control())
                .collect();
        }
        self
    }
}

/// An observation boundary that never exposes authorization headers.
pub enum Attempt<'a> {
    Sending(&'a Value),
    Received(&'a Result<Reply, Error>),
}

#[derive(Clone)]
pub struct Client {
    remote: reqwest::Client,
    local: reqwest::Client,
}

impl Client {
    pub fn new() -> anyhow::Result<Self> {
        let builder = || {
            reqwest::Client::builder()
                .user_agent(concat!("freehand/", env!("CARGO_PKG_VERSION")))
                .redirect(redirect::Policy::none())
                .connect_timeout(Duration::from_secs(30))
        };
        Ok(Self {
            remote: builder().build()?,
            // Local model servers and test fixtures must stay on the loopback interface.
            local: builder().no_proxy().build()?,
        })
    }

    /// Dropping this future cancels both network reads and retry waits.
    pub async fn complete(
        &self,
        request: Request<'_>,
        on_delta: impl FnMut(&str) + Send,
    ) -> Result<Reply, Error> {
        self.observe(request, on_delta, |_| Ok(())).await
    }

    pub async fn observe(
        &self,
        request: Request<'_>,
        mut on_delta: impl FnMut(&str) + Send,
        mut record: impl FnMut(Attempt<'_>) -> anyhow::Result<()> + Send,
    ) -> Result<Reply, Error> {
        let api = request.api;
        let url = endpoint(api)?;
        let mut body = request.body();
        let mut retries = api.number("request_max_retries").unwrap_or(4).min(100);
        let mut stream_retries = api.number("stream_max_retries").unwrap_or(5).min(100);
        let mut backoff = Duration::from_millis(200);
        let mut budget = api
            .extra
            .get("retry_budget_s")
            .and_then(Value::as_f64)
            .and_then(|s| Duration::try_from_secs_f64(s).ok())
            .unwrap_or(Duration::MAX);
        loop {
            record(Attempt::Sending(&body)).map_err(Error::Recording)?;
            let mut streamed = false;
            let result = self
                .once(&request, url.clone(), &body, &mut |s| {
                    if !s.is_empty() {
                        streamed = true;
                        on_delta(s);
                    }
                })
                .await
                .map_err(|e| e.redact(request.key));
            record(Attempt::Received(&result)).map_err(Error::Recording)?;
            let err = match result {
                Ok(reply) => {
                    if !streamed && !reply.text.is_empty() {
                        on_delta(&reply.text);
                    }
                    return Ok(reply);
                }
                Err(error) if streamed => return Err(error),
                Err(error) => error,
            };
            // Some Chat gateways support streaming but reject the usage extension.
            if let Error::Http {
                status: 400,
                message,
                ..
            } = &err
                && api.provider == Provider::Chat
                && message.contains("stream_options")
                && let Some(map) = body.as_object_mut()
                && map.remove("stream_options").is_some()
            {
                continue;
            }
            let mut delay = backoff;
            match &err {
                Error::Http {
                    status: 429 | 500..=599,
                    retry_after,
                    ..
                } if retries > 0 => {
                    retries -= 1;
                    delay = retry_after.unwrap_or(backoff);
                }
                Error::Network(error)
                    if retries > 0 && (error.is_connect() || error.is_timeout()) =>
                {
                    retries -= 1;
                }
                Error::Interrupted(_) if stream_retries > 0 => stream_retries -= 1,
                _ => return Err(err),
            }
            if delay > budget {
                return Err(err);
            }
            budget -= delay;
            tokio::time::sleep(delay).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    }

    async fn once(
        &self,
        request: &Request<'_>,
        url: Url,
        body: &Value,
        on_delta: &mut (impl FnMut(&str) + Send),
    ) -> Result<Reply, Error> {
        let api = request.api;
        let client = if matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")) {
            &self.local
        } else {
            &self.remote
        };
        let mut post = client.post(url).json(body);
        if api.provider == Provider::Anthropic {
            let key = request
                .key
                .ok_or(Error::Configuration("Anthropic requires an API key"))?;
            let mut header = header::HeaderValue::from_str(key)
                .map_err(|_| Error::Configuration("invalid API key header"))?;
            header.set_sensitive(true);
            post = post
                .header("x-api-key", header)
                .header("anthropic-version", "2023-06-01");
        } else if let Some(key) = request.key {
            post = post.bearer_auth(key);
        }
        if let Ok(id) = uuid::Uuid::parse_str(request.session_id) {
            if api.provider == Provider::Responses && api.enabled("prompt_cache_key") {
                post = post.header("session_id", id.to_string());
            } else if api.provider == Provider::Chat && api.api_base.contains("openrouter.ai") {
                post = post.header("x-session-id", id.to_string());
            }
        }
        let idle = Duration::from_millis(
            api.number("stream_idle_timeout_ms")
                .filter(|&ms| ms > 0)
                .unwrap_or(300_000),
        );
        let response = tokio::time::timeout(idle, post.send())
            .await
            .map_err(|_| Error::Interrupted("timeout waiting for response headers"))?
            .map_err(|e| Error::Network(e.without_url()))?;
        let status = response.status();
        let headers = response.headers();
        if !status.is_success() {
            let retry_after = headers
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(retry_after);
            let text = tokio::time::timeout(idle, response.text())
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_else(|| status.to_string());
            let parsed = serde_json::from_str::<Value>(&text).ok();
            if let Some(data) = &parsed
                && (data["error"]["code"] == "subscription_sharing_usage_limit_exceeded"
                    || data["code"] == "subscription_sharing_usage_limit_exceeded")
            {
                return Err(Error::PlanLimit);
            }
            let message = match parsed.as_ref() {
                Some(body) if !body["error"].is_null() => Error::detail(&body["error"], &text),
                Some(body) => Error::detail(body, &text),
                None => text,
            };
            return Err(Error::Http {
                status: status.as_u16(),
                message,
                retry_after,
            });
        }
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let data = if content_type.contains("event-stream")
            || (body["stream"] == true && !content_type.contains("json"))
        {
            stream::read(api.provider, response, idle, on_delta).await?
        } else {
            tokio::time::timeout(idle, response.json())
                .await
                .map_err(|_| Error::Interrupted("timeout reading JSON reply"))?
                .map_err(|_| Error::Interrupted("invalid JSON reply"))?
        };
        Reply::decode(api.provider, data, api.enabled("keep_reasoning_items"))
    }
}

fn endpoint(api: &Api) -> Result<Url, Error> {
    let base = if api.api_base.is_empty() {
        api.provider.api_base()
    } else {
        &api.api_base
    };
    if base.is_empty() {
        return Err(Error::Configuration(
            "openai-chat needs api_base, e.g. https://openrouter.ai/api/v1",
        ));
    }
    let mut url = Url::parse(base).map_err(|_| Error::Configuration("invalid API base URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(Error::Configuration(
            "expected an HTTP(S) API base without embedded credentials",
        ));
    }
    let path = url.path().trim_end_matches('/');
    let suffix = match api.provider {
        Provider::Responses => "/responses",
        Provider::Chat => "/chat/completions",
        Provider::Anthropic if path.ends_with("/v1") => "/messages",
        Provider::Anthropic => "/v1/messages",
    };
    url.set_path(&format!("{path}{suffix}"));
    Ok(url)
}

fn retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<f64>() {
        return Duration::try_from_secs_f64(seconds).ok();
    }
    httpdate::parse_http_date(value)
        .ok()?
        .duration_since(SystemTime::now())
        .ok()
}
