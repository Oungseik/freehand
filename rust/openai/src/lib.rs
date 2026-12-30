//! ChatGPT plan inference over a single authenticated Responses WebSocket.
mod decode;
mod request;
mod retry;
mod stream;
mod transport;

pub use request::RejectedInput;
pub use retry::{Retries, RetryPolicy};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
pub use transport::{Attempt, Client, Error, Progress, TransportStats};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Api {
    pub model: String,
    pub reasoning_effort: Option<String>,
    #[serde(flatten)]
    pub retry: RetryPolicy,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Api {
    fn enabled(&self, option: &str) -> bool {
        self.extra
            .get(option)
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }
}

pub fn user(text: &str) -> Value {
    user_with_images(text, vec![])
}

pub fn user_with_images(text: &str, images: Vec<String>) -> Value {
    let mut content = Vec::new();
    if !text.is_empty() {
        content.push(json!({"type":"input_text", "text":text}));
    }
    content.extend(
        images
            .into_iter()
            .map(|url| json!({"type":"input_image", "image_url":url})),
    );
    json!({"type":"message", "role":"user", "content":content})
}

pub fn note(text: &str) -> Value {
    json!({"type":"message","role":"developer","content":[{"type":"input_text","text":text}]})
}
pub fn tool_result(id: &str, output: &str) -> Value {
    json!({"type":"function_call_output","call_id":id,"output":output})
}

/// Only the OAuth module creates access credentials. They never enter requests or traces.
pub struct Access {
    token: String,
    fixture: Option<std::net::SocketAddrV4>,
}

impl Access {
    pub fn chatgpt(token: String) -> Self {
        Self {
            token,
            fixture: None,
        }
    }
    pub fn loopback(token: String, port: u16) -> Self {
        Self {
            token,
            fixture: Some(std::net::SocketAddrV4::new(
                std::net::Ipv4Addr::LOCALHOST,
                port,
            )),
        }
    }
    pub fn catalog_url(&self) -> String {
        match self.fixture {
            None => "https://api.openai.com/v1/models".into(),
            Some(addr) => format!("http://{addr}/v1/models"),
        }
    }
    pub fn bearer(&self) -> &str {
        &self.token
    }
}

/// Expand content-addressed images only in the selected wire items. A failed
/// expansion replaces the image with text, so that response cannot anchor a prefix.
pub type ExpandImages<'a> = dyn Fn(&mut [Value]) -> bool + Sync + 'a;

pub struct Request<'a> {
    pub api: &'a Api,
    pub access: &'a Access,
    pub session_id: &'a str,
    pub prompt: &'a str,
    pub items: &'a [Value],
    pub expand_images: Option<&'a ExpandImages<'a>>,
    pub tools: &'a [Value],
}

#[derive(Clone, Debug)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub invalid: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Incomplete {
    ContextExhausted,
    Other,
}

#[derive(Debug, Default)]
pub struct Reply {
    /// IDs of reasoning in the request that the service discarded.
    pub removed_reasoning: Vec<String>,
    pub items: Vec<Value>,
    pub text: String,
    pub calls: Vec<Call>,
    pub usage: Usage,
    pub incomplete: Option<Incomplete>,
}

#[cfg(test)]
mod tests;
