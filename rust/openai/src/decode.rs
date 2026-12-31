use crate::{Call, Error, Incomplete, Reply, Usage};
use serde_json::{Value, json};

pub(crate) fn context_exhausted(reason: &str) -> bool {
    matches!(
        reason,
        "model_context_window_exceeded" | "context_window_exceeded" | "context_length_exceeded"
    )
}

impl Reply {
    pub(crate) fn decode(mut data: Value) -> Result<Self, Error> {
        let incomplete = match data["status"].as_str() {
            Some("completed") => None,
            Some("incomplete") => Some(match data["incomplete_details"]["reason"].as_str() {
                Some(reason) if context_exhausted(reason) => Incomplete::ContextExhausted,
                _ => Incomplete::Other,
            }),
            _ => {
                return Err(Error::Interrupted(
                    "missing completed or incomplete response",
                ));
            }
        };
        let usage = &data["usage"];
        let removed_reasoning = data["input_transformations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["type"] == "reasoning" && entry["action"] == "removed")
            .filter_map(|entry| {
                entry["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
            })
            .collect();
        let mut reply = Self {
            incomplete,
            removed_reasoning,
            usage: Usage {
                input_tokens: usage["input_tokens"].as_u64().unwrap_or(0),
                output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
                cached_tokens: usage["input_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .unwrap_or(0),
            },
            ..Self::default()
        };
        // An exhausted window leaves no usable output. Even a call ID or the
        // entire output array can be missing; still return usage and removals.
        if incomplete != Some(Incomplete::ContextExhausted) {
            reply.decode_output(&mut data)?;
        }
        Ok(reply)
    }

    fn decode_output(&mut self, data: &mut Value) -> Result<(), Error> {
        let output = data
            .get_mut("output")
            .and_then(Value::as_array_mut)
            .ok_or(Error::Interrupted("missing Responses output"))?;
        for mut item in output.drain(..) {
            match item["type"].as_str() {
                Some("reasoning") => {
                    if item["encrypted_content"].as_str().is_none_or(str::is_empty) {
                        continue;
                    }
                    keep_fields(
                        &mut item,
                        &["type", "id", "summary", "encrypted_content", "content"],
                    );
                }
                Some("message") if item["role"] != "user" => {
                    self.text.push_str(&text(&item["content"])?);
                    if item["role"].is_null() {
                        item["role"] = json!("assistant");
                    }
                    keep_fields(&mut item, &["type", "role", "id", "content", "phase"]);
                }
                Some("function_call") => {
                    self.add_call(&item["call_id"], &item["name"], &item["arguments"])?;
                    keep_fields(
                        &mut item,
                        &["type", "id", "call_id", "name", "namespace", "arguments"],
                    );
                }
                _ => {}
            }
            self.items.push(item);
        }
        Ok(())
    }

    fn add_call(&mut self, id: &Value, name: &Value, args: &Value) -> Result<(), Error> {
        let id = id
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(Error::Interrupted("missing tool call ID"))?;
        self.calls.push(Call {
            id: id.into(),
            name: name.as_str().unwrap_or("").into(),
            arguments: match args {
                Value::String(s) => s.clone(),
                Value::Null => "{}".to_owned(),
                other => other.to_string(),
            },
            invalid: self.incomplete.is_some().then(|| {
                "the response was cut off before this call was complete; it was not run".to_owned()
            }),
        });
        Ok(())
    }
}

fn keep_fields(v: &mut Value, fields: &[&str]) {
    if let Some(map) = v.as_object_mut() {
        map.retain(|field, _| fields.contains(&field.as_str()));
    }
}

fn text(content: &Value) -> Result<String, Error> {
    if let Some(s) = content.as_str() {
        return Ok(s.to_owned());
    }
    let mut text = String::new();
    for part in content.as_array().into_iter().flatten() {
        if part["type"] == "refusal" {
            return Err(Error::Refusal);
        }
        if let Some(s) = part["text"].as_str() {
            text.push_str(s);
        }
    }
    Ok(text)
}
