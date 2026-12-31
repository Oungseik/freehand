use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Error, Reply, Request, note};

/// The cached prefix includes the model's output but excludes locally executed
/// tool results. Only the server on this particular socket has that prefix.
pub(crate) struct Baseline {
    id: String,
    settings: Value,
    count: usize,
    digest: [u8; 32],
}

// Hash the local items once per attempt. After checking the old prefix, we can
// extend that same hash with the delta and reply rather than re-reading history.
#[derive(Default)]
pub(crate) struct Fingerprint {
    hash: Sha256,
    count: usize,
}

impl Fingerprint {
    fn extend(mut self, items: &[Value]) -> Self {
        for item in items {
            item.serialize(&mut serde_json::Serializer::new(&mut self.hash))
                .expect("JSON value");
            self.hash.update(b"\n");
        }
        self.count += items.len();
        self
    }

    pub(crate) fn completed(
        self,
        id: Option<String>,
        settings: Value,
        reply: &Reply,
    ) -> Option<Baseline> {
        if reply.incomplete.is_some() {
            return None;
        }
        let id = id.filter(|s| !s.is_empty())?;
        let full = self.extend(&reply.items);
        Some(Baseline {
            id,
            settings,
            count: full.count,
            digest: full.hash.finalize().into(),
        })
    }
}

impl Baseline {
    fn continuation<'a>(
        &self,
        settings: &Value,
        items: &'a [Value],
    ) -> Option<(Fingerprint, &'a [Value])> {
        let (prefix, tail) = items.split_at_checked(self.count)?;
        if tail.is_empty() || settings != &self.settings {
            return None;
        }
        let checked = Fingerprint::default().extend(prefix);
        let digest: [u8; 32] = checked.hash.clone().finalize().into();
        (digest == self.digest).then_some((checked, tail))
    }
}

fn on_wire(item: &Value) -> bool {
    item["type"] != "reasoning"
        || item["encrypted_content"]
            .as_str()
            .is_some_and(|v| !v.is_empty())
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

    // Astra renders top-level instructions after the cacheable messages. Only
    // agent requests have tools; summaries and `check` keep their own instructions.
    fn prefix_instructions(&self) -> bool {
        self.api.model == "gpt-6.3-astra"
            && self.api.reasoning_effort.as_deref() != Some("persistent")
            && !self.tools.is_empty()
            && !self.prompt.is_empty()
    }

    pub(crate) fn body(
        &self,
        settings: &Value,
        baseline: Option<&Baseline>,
    ) -> (Value, Option<Fingerprint>) {
        let mut body = settings.clone();
        let (prefix, items) = if let Some(base) = baseline
            && let Some(delta) = base.continuation(settings, self.items)
        {
            body["previous_response_id"] = json!(base.id);
            delta
        } else {
            (Fingerprint::default(), self.items)
        };
        // Preserve the real prompt in the baseline settings. A delta inherits
        // the developer message from the previous response on this socket.
        let mut input = Vec::with_capacity(items.len() + 1);
        if self.prefix_instructions() {
            body["instructions"] = json!("");
            if body.get("previous_response_id").is_none() {
                input.push(note(self.prompt));
            }
        }
        input.extend_from_slice(items);
        input.retain_mut(|item| {
            let kind = item["type"].as_str();
            if !on_wire(item) {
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
        (body, reusable.then(|| prefix.extend(items)))
    }

    pub(crate) fn locate_error(
        &self,
        error: &mut Error,
        baseline: Option<&Baseline>,
        body: &Value,
    ) {
        let Error::Http {
            param,
            message,
            rejected,
            ..
        } = error
        else {
            return;
        };
        let delta = body.get("previous_response_id").is_some();
        let prefixed = !delta && self.prefix_instructions();
        // Some providers give a generic `param: "input"` and put the actual
        // item/part in the diagnostic. Don't repair every attachment in that case.
        let detail;
        let field = match param.as_deref() {
            None | Some("input") if prefixed || rejected.is_some() => {
                detail = message.to_ascii_lowercase();
                let mut paths = detail
                    .split(|c: char| {
                        !c.is_ascii_alphanumeric() && !matches!(c, '_' | '[' | ']' | '.')
                    })
                    .filter(|p| {
                        p.starts_with("input[")
                            || p.strip_prefix("input.")
                                .is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit()))
                    });
                let first = paths.next();
                if paths.any(|p| Some(p) != first) {
                    // Ambiguous diagnostics are not evidence for changing history.
                    *rejected = None;
                    *param = Some("ambiguous".into());
                    return;
                }
                first
            }
            field => field,
        };
        // A problem with our synthetic message must not roll back an edit or summary.
        if prefixed
            && field.is_some_and(|p| {
                p.starts_with("input[0]") || p == "input.0" || p.starts_with("input.0.")
            })
        {
            *param = Some("instructions".into());
            *rejected = None;
            return;
        }
        if let Some(target) = rejected {
            let start = baseline.filter(|_| delta).map_or(0, |b| b.count);
            let wire = body["input"].as_array().expect("request input");
            target.locate(field, self.items, start, wire, usize::from(prefixed));
        }
    }
}

/// Coordinates in the local transcript, not the possibly incremental wire input.
#[derive(Debug)]
pub enum RejectedInput {
    Images(Vec<(usize, usize)>),
    Reasoning(Vec<usize>),
}

impl RejectedInput {
    pub(crate) fn classify(code: &str, detail: &str, param: Option<&str>) -> Option<Self> {
        if let Some(p) = param.filter(|p| !p.is_empty())
            && p != "input"
            && !p.starts_with("input[")
            && !p.starts_with("input.")
        {
            return None;
        }
        if code == "invalid_encrypted_content" {
            return Some(Self::Reasoning(Vec::new()));
        }
        let text = detail.to_ascii_lowercase();
        let text = text.trim().trim_end_matches(['.', '!']);
        if matches!(
            code,
            "invalid_image"
                | "invalid_image_format"
                | "invalid_image_url"
                | "invalid_image_data"
                | "invalid_base64_image"
                | "image_parse_error"
                | "image_file_invalid"
                | "invalid_image_mode"
                | "unsupported_image_media_type"
        ) || text.contains("input_image image_url normalization error")
            || matches!(
                text,
                "invalid image" | "invalid image url" | "invalid image format"
            )
            || (text.contains("image data")
                && (text.contains("invalid")
                    || text.contains("decode")
                    || text.contains("valid image")))
            || (code == "invalid_request_error"
                && matches!(
                    text,
                    "could not process image" | "could not process the image"
                ))
        {
            return Some(Self::Images(Vec::new()));
        }
        None
    }

    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::Images(parts) => parts.is_empty(),
            Self::Reasoning(items) => items.is_empty(),
        }
    }

    // Map input[n].content[m] (or input.n.content.m) through exactly the
    // filtering and prefix selection used to send this attempt. Without an
    // index, limit repair to parts that actually reached the wire.
    fn locate(
        &mut self,
        param: Option<&str>,
        items: &[Value],
        start: usize,
        wire: &[Value],
        offset: usize,
    ) {
        let mut fields = param
            .unwrap_or("input")
            .split(['.', '[', ']'])
            .filter(|v| !v.is_empty())
            .skip(1);
        let Ok(index) = fields.next().map(str::parse::<usize>).transpose() else {
            return;
        };
        let part = if fields.next() == Some("content") {
            let Ok(n) = fields.next().map(str::parse::<usize>).transpose() else {
                return;
            };
            n
        } else {
            None
        };
        let local = items
            .iter()
            .enumerate()
            .skip(start)
            .filter(|(_, v)| on_wire(v));
        for ((n, _), (i, item)) in local.zip(wire.iter().enumerate().skip(offset)) {
            if index.is_some_and(|j| j != i) {
                continue;
            }
            match self {
                Self::Reasoning(indices) if item["type"] == "reasoning" => indices.push(n),
                Self::Images(parts) if item["role"] == "user" => {
                    if let Some(content) = item["content"].as_array() {
                        for (k, p) in content.iter().enumerate() {
                            if part.is_none_or(|j| j == k) && p["type"] == "input_image" {
                                parts.push((n, k));
                            }
                        }
                    }
                }
                _ => (),
            }
        }
    }
}
