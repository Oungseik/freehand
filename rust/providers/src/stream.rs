//! Reassemble a completed provider-native reply before exposing any executable calls.
use std::{collections::BTreeMap, time::Duration};

use eventsource_stream2::Eventsource;
use futures_util::StreamExt;
use serde_json::{Map, Value, json};

use crate::{Error, Provider};

pub(crate) async fn read(
    provider: Provider,
    response: reqwest::Response,
    idle: Duration,
    on_delta: &mut (impl FnMut(&str) + Send),
) -> Result<Value, Error> {
    let mut events = response.bytes_stream().eventsource();
    let mut state = State::new(provider);
    while let Some(event) = tokio::time::timeout(idle, events.next())
        .await
        .map_err(|_| Error::Interrupted("stream idle timeout"))?
    {
        let event = event.map_err(|_| Error::Interrupted("could not read the response stream"))?;
        if event.data.trim() == "[DONE]" {
            return state.finish(true);
        }
        if event.data.trim().is_empty() {
            continue;
        }
        let chunk: Value = serde_json::from_str(&event.data)
            .map_err(|_| Error::Interrupted("invalid event data"))?;
        if let Some(reply) = state.push(&event.event, chunk, on_delta)? {
            return Ok(reply);
        }
    }
    state.finish(false)
}

enum State {
    Responses(BTreeMap<u64, Value>),
    Chat(Chat),
    Anthropic(Anthropic),
}

impl State {
    fn new(provider: Provider) -> Self {
        match provider {
            Provider::Responses => Self::Responses(BTreeMap::new()),
            Provider::Chat => Self::Chat(Chat::default()),
            Provider::Anthropic => Self::Anthropic(Anthropic::default()),
        }
    }

    fn push(
        &mut self,
        event: &str,
        mut chunk: Value,
        on_delta: &mut impl FnMut(&str),
    ) -> Result<Option<Value>, Error> {
        let kind = chunk["type"].as_str().unwrap_or(event);
        if !chunk["error"].is_null() || kind == "error" {
            return Err(Error::model(chunk.get("error").unwrap_or(&chunk)));
        }
        match self {
            Self::Responses(items) => match kind {
                "response.output_item.done" if chunk["item"].is_object() => {
                    let index = chunk["output_index"].as_u64().unwrap_or(items.len() as u64);
                    items.insert(index, chunk["item"].take());
                }
                "response.output_text.delta" => {
                    if let Some(s) = chunk["delta"].as_str() {
                        on_delta(s);
                    }
                }
                "response.completed" | "response.incomplete" => {
                    let status = if kind == "response.completed" {
                        "completed"
                    } else {
                        "incomplete"
                    };
                    let mut response = chunk
                        .get_mut("response")
                        .filter(|v| v.is_object())
                        .ok_or(Error::Interrupted("missing final response"))?
                        .take();
                    if response["status"].is_null() {
                        response["status"] = json!(status);
                    }
                    if !items.is_empty() {
                        response["output"] =
                            Value::Array(std::mem::take(items).into_values().collect());
                    }
                    return Ok(Some(response));
                }
                "response.failed" => return Err(Error::model(&chunk["response"]["error"])),
                _ => {}
            },
            Self::Chat(chat) => chat.push(&chunk, on_delta),
            Self::Anthropic(anthropic) => return anthropic.push(kind, &chunk, on_delta),
        }
        Ok(None)
    }

    fn finish(self, done: bool) -> Result<Value, Error> {
        match self {
            Self::Chat(chat) => chat.finish(done),
            Self::Responses(_) => Err(Error::Interrupted(
                "the stream ended before response.completed",
            )),
            Self::Anthropic(_) => Err(Error::Interrupted("the stream ended before message_stop")),
        }
    }
}

#[derive(Default)]
struct Chat {
    content: String,
    reasoning: String,
    details: Vec<Value>,
    calls: BTreeMap<u64, ChatCall>,
    usage: Value,
    finish: Option<String>,
    refused: bool,
}

#[derive(Default)]
struct ChatCall {
    id: Option<String>,
    name: String,
    arguments: String,
    extra: Map<String, Value>,
}

impl Chat {
    fn push(&mut self, chunk: &Value, on_delta: &mut impl FnMut(&str)) {
        if chunk["usage"].is_object() {
            self.usage = chunk["usage"].clone();
        }
        let choice = &chunk["choices"][0];
        if let Some(finish) = choice["finish_reason"].as_str() {
            self.finish = Some(finish.to_owned());
        }
        let delta = &choice["delta"];
        self.refused |= delta["refusal"].as_str().is_some_and(|s| !s.is_empty());
        if let Some(text) = delta["content"].as_str() {
            on_delta(text);
            self.content.push_str(text);
        }
        if let Some(s) = delta["reasoning_content"]
            .as_str()
            .or_else(|| delta["reasoning"].as_str())
        {
            self.reasoning.push_str(s);
        }
        for item in delta["reasoning_details"].as_array().into_iter().flatten() {
            let Some(fields) = item.as_object() else {
                continue;
            };
            if let Some(index) = item["index"].as_u64()
                && let Some(cur) = self.details.get_mut(index as usize)
                && cur["type"] == item["type"]
            {
                for (k, v) in fields {
                    if matches!(k.as_str(), "text" | "summary" | "data" | "signature")
                        && let Some(text) = v.as_str()
                    {
                        cur[k] = json!(format!("{}{text}", cur[k].as_str().unwrap_or("")));
                    } else if !v.is_null() {
                        cur[k] = v.clone();
                    }
                }
            } else {
                self.details.push(item.clone());
            }
        }
        for fragment in delta["tool_calls"].as_array().into_iter().flatten() {
            let index = fragment["index"]
                .as_u64()
                .unwrap_or(self.calls.len() as u64);
            let call = self.calls.entry(index).or_default();
            if let Some(id) = fragment["id"].as_str().filter(|id| !id.is_empty()) {
                call.id = Some(id.to_owned());
            }
            let function = &fragment["function"];
            call.name.push_str(function["name"].as_str().unwrap_or(""));
            call.arguments
                .push_str(function["arguments"].as_str().unwrap_or(""));
            if let Some(fields) = fragment.as_object() {
                for (k, v) in fields {
                    // Several gateways require a provider-specific thought signature on replay.
                    if !matches!(k.as_str(), "id" | "index" | "type" | "function") && !v.is_null() {
                        call.extra.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }

    fn finish(self, done: bool) -> Result<Value, Error> {
        if !done && self.finish.is_none() {
            return Err(Error::Interrupted(
                "the stream ended before its final chunk",
            ));
        }
        if self.refused {
            return Err(Error::Refusal);
        }
        let mut message = json!({"role":"assistant","content":self.content});
        if !self.calls.is_empty() {
            message["tool_calls"] = Value::Array(
                self.calls
                    .into_values()
                    .enumerate()
                    .map(|(i, c)| {
                        let mut call = Value::Object(c.extra);
                        call["id"] = json!(c.id.unwrap_or_else(|| format!("call_{i}")));
                        call["type"] = json!("function");
                        call["function"] = json!({"name":c.name,"arguments":c.arguments});
                        call
                    })
                    .collect(),
            );
        }
        if !self.reasoning.is_empty() {
            message["reasoning_content"] = json!(self.reasoning);
        }
        if !self.details.is_empty() {
            message["reasoning_details"] = Value::Array(self.details);
        }
        Ok(
            json!({"choices":[{"message":message, "finish_reason":self.finish.as_deref().unwrap_or("stop")}],
                  "usage":self.usage}),
        )
    }
}

#[derive(Default)]
struct Anthropic {
    blocks: BTreeMap<u64, Value>,
    args: BTreeMap<u64, String>,
    stop: Option<String>,
    usage: Map<String, Value>,
}

impl Anthropic {
    fn push(
        &mut self,
        kind: &str,
        event: &Value,
        on_delta: &mut impl FnMut(&str),
    ) -> Result<Option<Value>, Error> {
        let index = event["index"].as_u64().unwrap_or(0);
        let delta = &event["delta"];
        match kind {
            "message_start" => {
                if let Some(u) = event["message"]["usage"].as_object() {
                    self.usage = u.clone();
                }
            }
            "content_block_start" if event["content_block"].is_object() => {
                self.blocks.insert(index, event["content_block"].clone());
            }
            "content_block_delta" => {
                let block = self
                    .blocks
                    .get_mut(&index)
                    .ok_or(Error::Interrupted("delta without a content block"))?;
                if let Some(s) = delta["partial_json"].as_str() {
                    self.args.entry(index).or_default().push_str(s);
                }
                for key in ["text", "thinking", "signature"] {
                    if let Some(s) = delta[key].as_str() {
                        if key == "text" {
                            on_delta(s);
                        }
                        match &mut block[key] {
                            Value::String(text) => text.push_str(s),
                            v => *v = json!(s),
                        }
                    }
                }
            }
            "message_delta" => {
                if let Some(stop) = delta["stop_reason"].as_str() {
                    self.stop = Some(stop.to_owned());
                }
                if let Some(u) = event["usage"].as_object() {
                    self.usage.extend(u.clone());
                }
            }
            "message_stop" => {
                for (index, args) in std::mem::take(&mut self.args) {
                    let block = self
                        .blocks
                        .get_mut(&index)
                        .ok_or(Error::Interrupted("tool input without a content block"))?;
                    block["input"] =
                        if self.stop.as_deref() == Some("max_tokens") || args.is_empty() {
                            json!({})
                        } else {
                            serde_json::from_str(&args)
                                .map_err(|_| Error::Interrupted("unfinished tool input"))?
                        };
                }
                return Ok(Some(
                    json!({"content":self.blocks.values().collect::<Vec<_>>(),
                    "usage":self.usage,"stop_reason":self.stop}),
                ));
            }
            _ => {}
        }
        Ok(None)
    }
}
