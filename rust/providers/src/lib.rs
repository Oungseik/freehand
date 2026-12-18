//! Stateless model requests. The editable transcript retains each API's native items.
mod decode;
mod request;
mod stream;
mod transport;

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
pub use transport::{Attempt, Client, Error};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum Provider {
    #[default]
    #[serde(rename = "openai-responses")]
    Responses,
    #[serde(rename = "openai-chat")]
    Chat,
    #[serde(rename = "anthropic")]
    Anthropic,
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Responses => "openai-responses",
            Self::Chat => "openai-chat",
            Self::Anthropic => "anthropic",
        })
    }
}

impl FromStr for Provider {
    type Err = serde_json::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::deserialize(serde::de::value::StrDeserializer::new(s))
    }
}

impl Provider {
    pub fn api_base(self) -> &'static str {
        match self {
            Self::Responses => "https://api.openai.com/v1",
            Self::Chat => "",
            Self::Anthropic => "https://api.anthropic.com",
        }
    }

    pub fn image_part(self) -> &'static str {
        match self {
            Self::Responses => "an input_image part",
            Self::Chat => "an image_url part",
            Self::Anthropic => "an image block",
        }
    }

    pub fn user(self, text: &str) -> Value {
        match self {
            Self::Responses => {
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
            }
            Self::Chat => json!({"role":"user","content":text}),
            Self::Anthropic => json!({"role":"user","content":[{"type":"text","text":text}]}),
        }
    }

    pub fn note(self, text: &str) -> Value {
        let mut item = self.user(text);
        if self == Self::Responses {
            item["role"] = json!("developer");
        }
        item
    }

    pub fn tool_result(self, id: &str, output: &str) -> Value {
        match self {
            Self::Responses => json!({"type":"function_call_output","call_id":id,"output":output}),
            Self::Chat => json!({"role":"tool","tool_call_id":id,"content":output}),
            Self::Anthropic => {
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":output}]})
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Api {
    pub provider: Provider,
    pub model: String,
    pub api_base: String,
    pub reasoning_effort: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Api {
    pub fn is_chatgpt(&self) -> bool {
        self.provider == Provider::Responses
            && self.extra.get("auth").and_then(Value::as_str) == Some("chatgpt")
    }

    fn enabled(&self, option: &str) -> bool {
        self.extra
            .get(option)
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }

    fn number(&self, option: &str) -> Option<u64> {
        self.extra.get(option).and_then(Value::as_u64)
    }
}

/// Borrow credentials for the duration of one request. Keep them out of debug and serde.
pub struct Request<'a> {
    pub api: &'a Api,
    pub key: Option<&'a str>,
    pub session_id: &'a str,
    pub prompt: &'a str,
    pub items: &'a [Value],
    pub tools: &'a [Value],
}

#[derive(Clone, Debug)]
pub struct Call {
    pub id: String,
    pub name: String,
    /// Parsing belongs to the agent so malformed arguments produce a tool error for the model.
    pub arguments: String,
    pub invalid: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Default)]
pub struct Reply {
    pub items: Vec<Value>,
    pub text: String,
    pub calls: Vec<Call>,
    pub usage: Usage,
    pub incomplete: bool,
}

#[cfg(test)]
mod tests;
