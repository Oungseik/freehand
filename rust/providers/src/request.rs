use serde_json::{Value, json};

use crate::{Api, Provider, Request};

impl Api {
    // LiteLLM can route prefixed model names to individual accounts.
    fn deployment(&self) -> String {
        if let Some(accounts) = self.extra.get("accounts").and_then(Value::as_object) {
            for (prefix, account) in accounts {
                if let Some(model) = self.model.strip_prefix(prefix)
                    && let Some(account) = account.as_str()
                    && !prefix.is_empty()
                    && !model.is_empty()
                    && !account.is_empty()
                {
                    return format!("{}/{model}@{account}", prefix.trim_end_matches('-'));
                }
            }
        }
        self.model.clone()
    }
}

impl Request<'_> {
    pub(crate) fn body(&self) -> Value {
        let mut body = match self.api.provider {
            Provider::Responses => self.responses(),
            Provider::Chat => self.chat(),
            Provider::Anthropic => self.anthropic(),
        };
        body["model"] = json!(self.api.deployment());
        if self.api.provider == Provider::Chat
            && let Some(params) = self
                .api
                .extra
                .get("request_extra")
                .and_then(Value::as_object)
        {
            for (key, value) in params {
                body[key] = value.clone();
            }
        }
        body
    }

    fn responses(&self) -> Value {
        let api = self.api;
        let plan = api.is_chatgpt();
        // Item IDs belong to one connection. Stateless calls need only the tool call IDs.
        let mut items = self.items.to_vec();
        items.retain_mut(|item| {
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
                if plan && fields.get("role").is_some_and(|role| role == "system") {
                    fields.insert("role".into(), json!("developer"));
                }
            }
            true
        });
        let mut body = json!({
            "instructions": self.prompt, "input":items, "tools":self.tools,
            "parallel_tool_calls": api.enabled("parallel_tool_calls"),
            "reasoning": {"effort": api.reasoning_effort.as_deref().unwrap_or("medium")},
            "store": false, "include": ["reasoning.encrypted_content"],
            "stream": plan || api.enabled("stream")
        });
        if plan && !self.tools.is_empty() {
            body["tools"] = json!([{
                "type": "namespace",
                "name": "freehand",
                "description": "Local tools for the current Linux project.",
                "tools": self.tools
            }]);
        }
        if let Some(tier) = api.extra.get("service_tier").filter(|t| !t.is_null()) {
            body["service_tier"] = tier.clone();
        }
        if let Some(summary) = api.extra.get("reasoning_summary").and_then(Value::as_str) {
            body["reasoning"]["summary"] = json!(summary);
        }
        if api.enabled("prompt_cache_key") {
            body["prompt_cache_key"] = json!(self.session_id);
        }
        if !plan && let Some(limit) = api.number("max_output_tokens").filter(|&n| n > 0) {
            body["max_output_tokens"] = json!(limit);
        }
        body
    }

    fn chat(&self) -> Value {
        let api = self.api;
        let slug = api
            .model
            .rsplit('/')
            .next()
            .unwrap_or(&api.model)
            .to_ascii_lowercase();
        let router = api.api_base.contains("openrouter.ai");
        let deepseek = slug.starts_with("deepseek") || api.api_base.contains("deepseek.com");
        let keep_reasoning = match api.extra.get("send_reasoning") {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) if matches!(s.as_str(), "on" | "true" | "always") => true,
            Some(Value::String(s)) if matches!(s.as_str(), "off" | "false" | "never") => false,
            _ => {
                router
                    || deepseek
                    || ["kimi", "qwen", "glm", "minimax"]
                        .iter()
                        .any(|s| slug.starts_with(s))
                    || self
                        .items
                        .iter()
                        .any(|item| item.get("reasoning_details").is_some())
            }
        };

        let mut messages = vec![json!({"role":"system", "content":self.prompt})];
        for mut item in self.items.iter().cloned() {
            if item["role"] == "assistant"
                && let Some(fields) = item.as_object_mut()
            {
                if !keep_reasoning {
                    for k in ["reasoning", "reasoning_content", "reasoning_details"] {
                        fields.remove(k);
                    }
                } else if deepseek && fields.contains_key("tool_calls") {
                    fields.entry("reasoning_content").or_insert(json!(""));
                }
                if item["content"].is_null() {
                    item["content"] = json!("");
                }
            }
            messages.push(item);
        }
        let tools: Vec<_> = self.tools.iter().map(|spec| json!({
            "type":"function","function":{
                "name":spec["name"], "description":spec["description"], "parameters":spec["parameters"]
            }
        })).collect();
        let stream = api.enabled("stream");
        let mut body = json!({"messages": messages, "tools": tools, "stream":stream});
        if stream {
            body["stream_options"] = json!({"include_usage":true});
        }
        let modern = ["o1", "o3", "o4", "gpt-5", "gpt-6"]
            .iter()
            .any(|s| slug.starts_with(s));
        if let Some(limit) = api.number("max_output_tokens").filter(|&n| n > 0) {
            body[if modern {
                "max_completion_tokens"
            } else {
                "max_tokens"
            }] = json!(limit);
        }
        if let Some(effort) = &api.reasoning_effort {
            if router {
                body["reasoning"] = json!({"effort":effort});
            } else if deepseek {
                body["thinking"] =
                    json!({"type": if effort == "none" { "disabled" } else { "enabled" }});
                if slug.starts_with("deepseek-v4") && effort != "none" {
                    body["reasoning_effort"] = json!(effort);
                }
            } else if modern || slug.starts_with("gemini-") || slug.starts_with("qwen3") {
                body["reasoning_effort"] = json!(effort);
            }
        }
        body
    }

    fn anthropic(&self) -> Value {
        let api = self.api;
        let old = [
            "claude-3",
            "claude-haiku-4-5",
            "claude-sonnet-4-5",
            "claude-sonnet-4-0",
            "claude-opus-4-0",
            "claude-opus-4-1",
            "claude-opus-4-5",
        ]
        .iter()
        .any(|s| api.model.contains(s));
        let max = api
            .number("max_output_tokens")
            .filter(|&t| t > 0)
            .unwrap_or(if old { 64_000 } else { 128_000 });
        let tools: Vec<_> = self
            .tools
            .iter()
            .map(|spec| {
                json!({
                    "name":spec["name"], "description":spec["description"],
                    "input_schema":spec["parameters"], "eager_input_streaming":true
                })
            })
            .collect();
        let mut body = json!({
            "system":self.prompt,"messages":anthropic_messages(self.items),
            "max_tokens": max,"tools": tools, "cache_control":{"type":"ephemeral"},
            "stream":api.enabled("stream")
        });
        if !old {
            let effort = api.reasoning_effort.as_deref().unwrap_or("medium");
            if matches!(effort, "off" | "none") {
                body["thinking"] = json!({"type":"disabled"});
            } else {
                body["thinking"] = json!({"type":"adaptive"});
                if api
                    .extra
                    .get("reasoning_summary")
                    .is_some_and(|v| !v.is_null())
                {
                    body["thinking"]["display"] = json!("summarized");
                }
                body["output_config"] = json!({"effort":effort});
            }
        }
        if !api.enabled("parallel_tool_calls") {
            body["tool_choice"] = json!({"type":"auto","disable_parallel_tool_use":true});
        }
        body
    }
}

fn anthropic_messages(items: &[Value]) -> Vec<Value> {
    let mut messages = Vec::<Value>::new();
    let mut join = false;
    for mut item in items.iter().cloned() {
        let user = item["role"] == "user";
        if let Some(blocks) = item.get_mut("content").and_then(Value::as_array_mut) {
            blocks.retain(|block| match block["type"].as_str() {
                Some("thinking") => block["signature"].as_str().is_some_and(|s| !s.is_empty()),
                Some("redacted_thinking") => block["data"].as_str().is_some_and(|s| !s.is_empty()),
                Some("text") => block["text"].as_str().is_some_and(|s| !s.is_empty()),
                _ => true,
            });
            if blocks.is_empty() {
                continue;
            }
            let results = user && blocks.iter().all(|b| b["type"] == "tool_result");
            // Parallel calls expect one adjacent result message, even on compatible gateways.
            if results
                && join
                && let Some(last) = messages.last_mut()
                && let Some(previous) = last["content"].as_array_mut()
            {
                previous.append(blocks);
                continue;
            }
            join = results;
        } else {
            join = false;
        }
        messages.push(item);
    }
    messages
}
