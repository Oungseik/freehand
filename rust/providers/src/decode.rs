use serde_json::{Value, json};

use crate::{Call, Error, Provider, Reply, Usage};

impl Usage {
    fn decode(provider: Provider, u: &Value) -> Self {
        let count = |v: &Value| v.as_u64().unwrap_or(0);
        let input = count(&u["input_tokens"]);
        let output = count(&u["output_tokens"]);
        match provider {
            Provider::Responses => Self {
                input_tokens: input,
                output_tokens: output,
                cached_tokens: count(&u["input_tokens_details"]["cached_tokens"]),
                cache_write_tokens: count(&u["input_tokens_details"]["cache_write_tokens"]),
                cost_usd: u["cost_usd"].as_f64(),
            },
            Provider::Chat => Self {
                input_tokens: count(&u["prompt_tokens"]),
                output_tokens: count(&u["completion_tokens"]),
                cached_tokens: u["prompt_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .unwrap_or_else(|| count(&u["prompt_cache_hit_tokens"])),
                cache_write_tokens: count(&u["prompt_tokens_details"]["cache_write_tokens"]),
                cost_usd: u["cost"].as_f64(),
            },
            Provider::Anthropic => {
                let cached = count(&u["cache_read_input_tokens"]);
                let written = count(&u["cache_creation_input_tokens"]);
                Self {
                    input_tokens: input.saturating_add(cached).saturating_add(written),
                    output_tokens: output,
                    cached_tokens: cached,
                    cache_write_tokens: written,
                    cost_usd: None,
                }
            }
        }
    }
}

impl Reply {
    pub(crate) fn decode(
        provider: Provider,
        mut data: Value,
        keep_reasoning: bool,
    ) -> Result<Self, Error> {
        if !data["error"].is_null() {
            return Err(Error::model(&data["error"]));
        }
        let mut reply = Self {
            usage: Usage::decode(provider, &data["usage"]),
            ..Self::default()
        };
        match provider {
            Provider::Responses => reply.responses(&mut data, keep_reasoning)?,
            Provider::Chat => reply.chat(&mut data, keep_reasoning)?,
            Provider::Anthropic => reply.anthropic(&mut data, keep_reasoning)?,
        };
        Ok(reply)
    }

    fn responses(&mut self, data: &mut Value, keep_reasoning: bool) -> Result<(), Error> {
        self.incomplete = match data["status"].as_str() {
            Some("completed") => false,
            Some("incomplete") => true,
            _ => {
                return Err(Error::Interrupted(
                    "missing completed or incomplete response",
                ));
            }
        };
        let output = data
            .get_mut("output")
            .and_then(Value::as_array_mut)
            .ok_or(Error::Interrupted("missing Responses output"))?;
        for mut item in output.drain(..) {
            match item["type"].as_str() {
                Some("reasoning") => {
                    if !keep_reasoning
                        || item["encrypted_content"].as_str().is_none_or(str::is_empty)
                    {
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

    fn chat(&mut self, data: &mut Value, keep_reasoning: bool) -> Result<(), Error> {
        let choice = data
            .get_mut("choices")
            .and_then(|v| v.get_mut(0))
            .ok_or(Error::Interrupted("missing Chat Completions choice"))?;
        let finish = choice["finish_reason"]
            .as_str()
            .ok_or(Error::Interrupted("missing finish reason"))?;
        self.incomplete = finish == "length";
        if finish == "content_filter" || !choice["message"]["refusal"].is_null() {
            return Err(Error::Refusal);
        }
        let mut message = choice
            .get_mut("message")
            .filter(|v| v.is_object())
            .ok_or(Error::Interrupted("missing assistant message"))?
            .take();
        self.text = text(&message["content"])?;
        message["role"] = json!("assistant");
        if message["content"].is_null() {
            message["content"] = json!("");
        }
        if !keep_reasoning {
            keep_fields(&mut message, &["role", "content", "tool_calls"]);
        }
        if let Some(tools) = message["tool_calls"].as_array() {
            for call in tools {
                self.add_call(
                    &call["id"],
                    &call["function"]["name"],
                    &call["function"]["arguments"],
                )?;
            }
        }
        self.items.push(message);
        Ok(())
    }

    fn anthropic(&mut self, data: &mut Value, keep_reasoning: bool) -> Result<(), Error> {
        let stop = data["stop_reason"]
            .as_str()
            .ok_or(Error::Interrupted("missing Anthropic stop reason"))?;
        if stop == "refusal" {
            return Err(Error::Refusal);
        }
        self.incomplete = matches!(stop, "max_tokens" | "model_context_window_exceeded");
        let blocks = data
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .ok_or(Error::Interrupted("missing Anthropic content"))?;
        if !keep_reasoning {
            blocks
                .retain(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")));
        }
        for block in blocks.iter() {
            match block["type"].as_str() {
                Some("text") => self.text.push_str(block["text"].as_str().unwrap_or("")),
                Some("tool_use") => self.add_call(&block["id"], &block["name"], &block["input"])?,
                _ => {}
            }
        }
        if !blocks.is_empty() {
            self.items
                .push(json!({"role":"assistant","content":blocks}));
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
            invalid: self.incomplete.then(|| {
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
