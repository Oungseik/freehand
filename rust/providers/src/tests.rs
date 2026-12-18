use super::*;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

fn api(provider: Provider) -> Api {
    Api {
        provider,
        model: "example".to_owned(),
        api_base: provider.api_base().to_owned(),
        reasoning_effort: Some("high".to_owned()),
        extra: Map::from_iter([
            ("request_max_retries".into(), json!(0)),
            ("stream_max_retries".into(), json!(0)),
        ]),
    }
}

fn request<'a>(api: &'a Api, items: &'a [Value], tools: &'a [Value]) -> Request<'a> {
    Request {
        api,
        key: None,
        session_id: "session",
        prompt: "system prompt",
        items,
        tools,
    }
}

#[test]
fn provider_names_and_native_items() {
    for provider in [Provider::Responses, Provider::Chat, Provider::Anthropic] {
        let name = provider.to_string();
        assert_eq!(name.parse::<Provider>().unwrap(), provider);
        assert_eq!(json!(provider), name);
        assert_eq!(provider.user("hello")["role"], "user");
    }
    assert!("openai".parse::<Provider>().is_err());
    assert_eq!(Provider::Responses.note("status")["role"], "developer");
    assert_eq!(Provider::Chat.note("status")["content"], "status");
    assert_eq!(
        Provider::Responses.tool_result("step", "ok")["call_id"],
        "step"
    );
    assert_eq!(
        Provider::Chat.tool_result("step", "ok")["tool_call_id"],
        "step"
    );
    assert_eq!(
        Provider::Anthropic.tool_result("step", "ok")["content"][0]["tool_use_id"],
        "step"
    );
}

#[test]
fn stateless_responses_preserve_call_ids_and_encrypted_reasoning() {
    let mut api = api(Provider::Responses);
    api.extra.insert("stream".into(), json!(false));
    api.extra.insert("auth".into(), json!("chatgpt"));
    api.extra.insert("max_output_tokens".into(), json!(123));
    api.extra.insert("service_tier".into(), json!("priority"));
    let items = [
        json!({"type":"reasoning","id":"r","encrypted_content":"opaque"}),
        json!({"type":"reasoning","id":"unusable"}),
        json!({"type":"function_call","id":"fc","call_id":"123","name":"bash","arguments":"{}"}),
        Provider::Responses.tool_result("123", "ok"),
    ];
    let wire = request(&api, &items, &[]).body();
    assert_eq!(wire["stream"], true);
    assert_eq!(wire["store"], false);
    assert_eq!(wire["service_tier"], "priority");
    assert!(wire.get("max_output_tokens").is_none());
    assert_eq!(wire["input"].as_array().unwrap().len(), 3);
    assert_eq!(
        wire["input"][0],
        json!({"type":"reasoning","encrypted_content":"opaque"})
    );
    assert_eq!(wire["input"][1]["call_id"], "123");
    assert!(wire["input"][1].get("id").is_none());
    assert_eq!(items[2]["id"], "fc");
}

#[test]
fn chat_options_and_anthropic_parallel_tools_use_native_wire_shapes() {
    let tools = [
        json!({"type":"function","name":"bash","description":"run","parameters":{"type":"object"}}),
    ];
    let mut chat = api(Provider::Chat);
    chat.extra.insert(
        "request_extra".into(),
        json!({"stream":false,"custom":true}),
    );
    let wire = request(&chat, &[chat.provider.user("hello")], &tools).body();
    assert_eq!(
        wire["messages"][0],
        json!({"role":"system","content":"system prompt"})
    );
    assert_eq!(
        wire["messages"][1],
        json!({"role":"user","content":"hello"})
    );
    assert_eq!(wire["tools"][0]["function"]["name"], "bash");
    assert_eq!(wire["custom"], true);
    assert_eq!(wire["stream"], false);
    let anthropic = api(Provider::Anthropic);
    let items = [
        anthropic.provider.tool_result("one", "1"),
        anthropic.provider.tool_result("two", "2"),
        anthropic.provider.note("status"),
    ];
    let wire = request(&anthropic, &items, &tools).body();
    assert_eq!(wire["messages"].as_array().unwrap().len(), 2);
    assert_eq!(wire["messages"][0]["content"][1]["tool_use_id"], "two");
    assert_eq!(wire["tools"][0]["input_schema"]["type"], "object");
    assert_eq!(wire["system"], "system prompt");
}

#[test]
fn json_replies_recover_calls_and_detect_incomplete_or_malformed_results() {
    let call = json!({"type":"function_call","call_id":"a","name":"bash","arguments":"{}"});
    let reply = Reply::decode(
        Provider::Responses,
        json!({"status":"incomplete","output":[call]}),
        true,
    )
    .unwrap();
    assert!(reply.incomplete && reply.calls[0].invalid.is_some());
    let reply = Reply::decode(
        Provider::Anthropic,
        json!({"stop_reason":"tool_use","content":[
            {"type":"tool_use","name":"bash","id":"a","input":{"command":"pwd"}}
        ]}),
        true,
    )
    .unwrap();
    assert_eq!(reply.calls[0].arguments, r#"{"command":"pwd"}"#);
    let reply = Reply::decode(
        Provider::Chat,
        json!({"choices":[{"finish_reason":"stop",
       "message":{"role":"assistant","content":"ready"}}]}),
        true,
    )
    .unwrap();
    assert_eq!(reply.text, "ready");
    for p in [Provider::Responses, Provider::Chat, Provider::Anthropic] {
        assert!(matches!(
            Reply::decode(p, json!({"error":{"message":"failed"}}), true),
            Err(Error::Model(_))
        ));
        assert!(matches!(
            Reply::decode(p, json!({}), true),
            Err(Error::Interrupted(_))
        ));
    }
}

struct Response(u16, &'static str, String);

fn sse(events: &[Value]) -> Response {
    let data = events
        .iter()
        .map(|event| format!("data: {event}\r\n\r\n"))
        .collect();
    Response(200, "text/event-stream", data)
}

// Loopback only. The server reads the full body so even a short scripted reply can close cleanly.
async fn run(mut api: Api, replies: Vec<Response>) -> (Result<Reply, Error>, String, Vec<Value>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    api.api_base = format!("http://{}/v1", listener.local_addr().unwrap());
    let key = uuid::Uuid::new_v4().to_string();
    let auth = match api.provider {
        Provider::Anthropic => format!("x-api-key: {key}"),
        _ => format!("authorization: Bearer {key}"),
    };
    let endpoint = match api.provider {
        Provider::Chat => "chat/completions",
        Provider::Responses => "responses",
        Provider::Anthropic => "messages",
    };
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for Response(code, mime, body) in replies {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert!(socket.read_line(&mut headers).await.unwrap() > 0);
            }
            assert!(headers.starts_with(&format!("POST /v1/{endpoint} HTTP/1.1")));
            assert!(headers.contains(&auth));
            let size: usize = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            let mut buf = vec![0; size];
            socket.read_exact(&mut buf).await.unwrap();
            requests.push(serde_json::from_slice(&buf).unwrap());
            let body = body.replace("{{AUTH}}", &auth);
            let wire = format!(
                "HTTP/1.1 {code} Test\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nRetry-After: 0\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.get_mut().write_all(wire.as_bytes()).await.unwrap();
        }
        requests
    });
    let mut request = request(&api, &[], &[]);
    request.key = Some(&key);
    let mut deltas = String::new();
    let result = Client::new()
        .unwrap()
        .complete(request, |s| deltas.push_str(s))
        .await;
    if let Err(error) = &result {
        assert!(!error.to_string().contains(&key));
    }
    let requests = tokio::time::timeout(std::time::Duration::from_secs(3), server)
        .await
        .expect("mock server did not receive the scripted requests")
        .unwrap();
    (result, deltas, requests)
}

#[tokio::test]
async fn responses_stream_reassembles_indexed_items_with_usage() {
    let response = sse(&[
        json!({"type":"response.output_text.delta","delta":"文字"}),
        json!({"type":"response.output_item.done","output_index":1,
            "item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"文字"}]}}),
        json!({"type":"response.output_item.done","output_index":0,
            "item":{"type":"reasoning","encrypted_content":"opaque"}}),
        json!({"type":"response.completed","response":{"status":"completed","output":[],
            "usage":{"input_tokens":80,"output_tokens":3,"input_tokens_details":{"cached_tokens":60}}}}),
    ]);
    let (result, deltas, _) = run(api(Provider::Responses), vec![response]).await;
    let reply = result.unwrap();
    assert_eq!(reply.text, "文字");
    assert_eq!(deltas, reply.text);
    assert_eq!(reply.items[0]["encrypted_content"], "opaque");
    assert_eq!(reply.usage.input_tokens, 80);
    assert_eq!(reply.usage.cached_tokens, 60);
}

#[tokio::test]
async fn chat_accumulates_interleaved_calls_and_usage_after_finish() {
    let response = sse(&[
        json!({"choices":[{"delta":{"tool_calls":[
            {"index":1,"id":"b","function":{"name":"bash","arguments":"{"}},
            {"index":0,"id":"a","function":{"name":"ba","arguments":"{\"command\":"},"extra_content":{"tag":1}}
        ]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"sh","arguments":"\"pwd\"}"}},
            {"index":1,"function":{"arguments":"}"}}]},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":99,"completion_tokens":55,"cost":0.02}}),
    ]);
    let (result, _, _) = run(api(Provider::Chat), vec![response]).await;
    let reply = result.unwrap();
    assert_eq!(reply.usage.input_tokens, 99);
    assert_eq!(reply.usage.cost_usd, Some(0.02));
    assert_eq!(reply.calls[0].id, "a");
    assert_eq!(reply.calls[0].name, "bash");
    assert_eq!(reply.calls[0].arguments, r#"{"command":"pwd"}"#);
    assert_eq!(reply.calls[1].id, "b");
    assert_eq!(reply.items[0]["tool_calls"][0]["extra_content"]["tag"], 1);
}

#[tokio::test]
async fn anthropic_keeps_signatures_and_joins_partial_inputs() {
    let response = sse(&[
        json!({"type":"message_start","message":{"usage":{
            "input_tokens":4,"cache_read_input_tokens":5,"cache_creation_input_tokens":3}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"s"}}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"a","name":"bash"}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"x\":"}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"1}"}}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":17}}),
        json!({"type":"message_stop"}),
    ]);
    let (result, _, _) = run(api(Provider::Anthropic), vec![response]).await;
    let reply = result.unwrap();
    assert_eq!(reply.items[0]["content"][0]["signature"], "s");
    assert_eq!(reply.usage.input_tokens, 12);
    assert_eq!(reply.usage.output_tokens, 17);
    assert_eq!(reply.calls[0].arguments, r#"{"x":1}"#);
}

#[tokio::test]
async fn broken_stream_never_yields_a_command() {
    let response = sse(&[json!({"type":"response.output_item.done",
        "item":{"type":"function_call","name":"bash","call_id":"a","arguments":"{}"}})]);
    let (result, _, _) = run(api(Provider::Responses), vec![response]).await;
    assert!(matches!(result, Err(Error::Interrupted(_))));
}

#[tokio::test]
async fn retries_503_and_unsupported_options_then_accepts_json() {
    let mut api = api(Provider::Chat);
    api.extra.insert("request_max_retries".into(), json!(1));
    let replies = vec![
        Response(503, "text/plain", "busy".into()),
        Response(
            400,
            "application/json",
            r#"{"error":{"message":"stream_options unsupported"}}"#.into(),
        ),
        Response(
            200,
            "application/json",
            json!({"choices":[{"finish_reason":"stop","message":{"content":"ok"}}]}).to_string(),
        ),
    ];
    let (result, deltas, requests) = run(api, replies).await;
    assert_eq!(result.unwrap().text, "ok");
    assert_eq!(deltas, "ok");
    assert!(requests[1].get("stream_options").is_some());
    assert!(requests[2].get("stream_options").is_none());
}

#[tokio::test]
async fn rejection_is_typed_and_secret_is_redacted() {
    let response = Response(422, "text/plain", "bad {{AUTH}}".into());
    let (result, _, _) = run(api(Provider::Chat), vec![response]).await;
    let err = result.unwrap_err();
    assert_eq!(err.status(), Some(422));
    assert!(err.to_string().contains("[redacted]"));
}

#[tokio::test]
async fn subscription_limit_stops_without_retries() {
    let mut plan = api(Provider::Responses);
    plan.extra.insert("auth".into(), json!("chatgpt"));
    plan.extra.insert("request_max_retries".into(), json!(3));
    let error = json!({"code":"subscription_sharing_usage_limit_exceeded"});
    for response in [
        Response(429, "application/json", json!({"error":error}).to_string()),
        sse(&[json!({"type":"response.failed","response":{"error":error}})]),
    ] {
        let (result, _, requests) = run(plan.clone(), vec![response]).await;
        assert!(matches!(result, Err(Error::PlanLimit)));
        assert_eq!(requests.len(), 1);
    }
}

#[test]
fn plan_tool_namespace_and_phase_survive_stateless_replay() {
    let mut plan = api(Provider::Responses);
    plan.extra.insert("auth".into(), json!("chatgpt"));
    let tools = [json!({"type":"function","name":"bash","parameters":{"type":"object"}})];
    let reply = Reply::decode(Provider::Responses,json!({
        "status":"completed","output":[
            {"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Reading."}]},
            {"type":"function_call","namespace":"freehand","name":"bash","call_id":"x","arguments":"{}"}
        ]
    }),true).unwrap();
    assert_eq!(reply.calls[0].name, "bash");
    let mut items = reply.items;
    items.push(Provider::Responses.tool_result("x", "result"));
    items.push(json!({"type":"message","role":"system","content":"updated"}));
    let wire = request(&plan, &items, &tools).body();
    assert_eq!(wire["tools"][0]["type"], "namespace");
    assert_eq!(wire["tools"][0]["tools"][0]["name"], "bash");
    assert_eq!(wire["input"][0]["phase"], "commentary");
    assert_eq!(wire["input"][1]["namespace"], "freehand");
    assert_eq!(wire["input"][3]["role"], "developer");
    assert_eq!(items[3]["role"], "system");
    assert!(wire.get("previous_response_id").is_none());
}
