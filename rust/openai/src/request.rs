use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Reply, Request};

/// The cached prefix includes the model's output but excludes locally executed
/// tool results. Only the server on this particular socket has that prefix.
pub(crate) struct Baseline {
    id: String,
    settings: Value,
    count: usize,
    digest: [u8; 32],
}

enum RequestMode<'a> {
    FullContext(&'a [Value]),
    Incremental {
        previous_response_id: &'a str,
        items: &'a [Value],
    },
}

fn fingerprint<'a>(items: impl Iterator<Item = &'a Value>) -> [u8; 32] {
    let mut hash = Sha256::new();
    for item in items {
        item.serialize(&mut serde_json::Serializer::new(&mut hash))
            .expect("JSON value");
        hash.update(b"\n");
    }
    hash.finalize().into()
}

impl Baseline {
    pub(crate) fn completed(
        id: Option<String>,
        settings: Value,
        request: &Request<'_>,
        reply: &Reply,
    ) -> Option<Self> {
        if reply.incomplete {
            return None;
        }
        Some(Self {
            id: id.filter(|s| !s.is_empty())?,
            settings,
            count: request.items.len() + reply.items.len(),
            digest: fingerprint(request.items.iter().chain(&reply.items)),
        })
    }

    fn continuation<'a>(&'a self, settings: &Value, items: &'a [Value]) -> Option<RequestMode<'a>> {
        let (prefix, tail) = items.split_at_checked(self.count)?;
        if tail.is_empty()
            || settings != &self.settings
            || fingerprint(prefix.iter()) != self.digest
        {
            return None;
        }
        Some(RequestMode::Incremental {
            previous_response_id: &self.id,
            items: tail,
        })
    }
}

impl Request<'_> {
    pub(crate) fn settings(&self) -> Value {
        let tools = if self.tools.is_empty() {
            json!([])
        } else {
            json!([{"type":"namespace", "name":"freehand",
                "description":"Local tools for the current Linux project.", "tools":self.tools}])
        };
        // One response at a time per socket. Use the default stream because
        // ChatGPT plan connections can reject an explicit stream_id.
        let mut settings = json!({
            "type":"response.create", "model": self.api.model,
            "store":false, "instructions": self.prompt, "tools":tools,
            "parallel_tool_calls": self.api.enabled("parallel_tool_calls"),
            "reasoning":{"effort":self.api.reasoning_effort.as_deref().unwrap_or("medium")},
            "include":["reasoning.encrypted_content"]
        });
        if let Some(tier) = self.api.extra.get("service_tier").and_then(Value::as_str) {
            settings["service_tier"] = json!(tier);
        }
        if let Some(summary) = self
            .api
            .extra
            .get("reasoning_summary")
            .and_then(Value::as_str)
        {
            settings["reasoning"]["summary"] = json!(summary);
        }
        if self.api.enabled("prompt_cache_key") {
            settings["prompt_cache_key"] = json!(self.session_id);
        }
        settings
    }

    pub(crate) fn body(&self, settings: &Value, baseline: Option<&Baseline>) -> (Value, bool) {
        let mut body = settings.clone();
        let mode = baseline
            .and_then(|b| b.continuation(settings, self.items))
            .unwrap_or(RequestMode::FullContext(self.items));
        let items = match mode {
            RequestMode::FullContext(items) => items,
            RequestMode::Incremental {
                previous_response_id,
                items,
            } => {
                body["previous_response_id"] = json!(previous_response_id);
                items
            }
        };
        let mut input = items.to_vec();
        input.retain_mut(|item| {
            let kind = item["type"].as_str();
            if kind == Some("reasoning")
                && item["encrypted_content"].as_str().is_none_or(str::is_empty)
            {
                return false;
            }
            if matches!(kind, Some("message" | "function_call" | "reasoning"))
                && let Some(fields) = item.as_object_mut()
            {
                fields.remove("id");
            }
            if item["role"] == "system" {
                item["role"] = json!("developer");
            }
            true
        });
        let reusable = self.expand_images.is_none_or(|expand| expand(&mut input));
        body["input"] = Value::Array(input);
        (body, reusable)
    }
}
