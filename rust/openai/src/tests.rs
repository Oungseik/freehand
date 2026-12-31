use super::*;
use crate::stream::Stream;
use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::TcpListener,
    time::{Duration, timeout},
};
use tokio_tungstenite::{accept_async, tungstenite::Message};

fn api() -> Api {
    Api {
        model: "fixture".into(),
        reasoning_effort: Some("high".into()),
        retry: RetryPolicy {
            stream_max_retries: 0,
            request_max_retries: 0,
            ..RetryPolicy::default()
        },
        extra: Map::new(),
    }
}
fn request<'a>(api: &'a Api, access: &'a Access, items: &'a [Value]) -> Request<'a> {
    Request {
        api,
        access,
        items,
        expand_images: None,
        session_id: "session",
        prompt: "instructions",
        tools: &[],
    }
}
fn output(text: &str) -> Value {
    json!({"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":text}]})
}

#[test]
fn extension_requires_matching_input_output_and_settings() {
    let mut api = api();
    let access = Access::chatgpt("token".into());
    let items = [user("hello"), output("hi"), user("again")];
    let first = request(&api, &access, &items[..1]);
    let reply = Reply {
        items: vec![items[1].clone()],
        ..Reply::default()
    };
    let (_, input) = first.body(&first.settings(), None);
    let base = input
        .unwrap()
        .completed(Some("resp".into()), first.settings(), &reply);
    let body = |req: &Request<'_>| req.body(&req.settings(), base.as_ref()).0;
    let wire = body(&request(&api, &access, &items));
    assert_eq!(wire["previous_response_id"], "resp");
    assert_eq!(wire["input"], json!([items[2]]));
    for input in [
        &items[..1],
        &items[..2],
        &[user("changed"), output("hi"), user("again")],
        &[user("hello"), output("edited"), user("again")],
    ] {
        let wire = body(&request(&api, &access, input));
        assert!(wire.get("previous_response_id").is_none());
        assert_eq!(wire["input"], json!(input));
    }
    let mut changed = request(&api, &access, &items);
    changed.prompt = "new instructions";
    assert!(body(&changed).get("previous_response_id").is_none());
    api.reasoning_effort = Some("low".into());
    assert!(
        body(&request(&api, &access, &items))
            .get("previous_response_id")
            .is_none()
    );
    api.reasoning_effort = Some("high".into());
    api.model = "other".into();
    assert!(
        body(&request(&api, &access, &items))
            .get("previous_response_id")
            .is_none()
    );
}

#[test]
fn astra_instructions_start_each_chain_but_stay_out_of_deltas_and_history() {
    let mut api = api();
    api.model = "gpt-6.3-astra".into();
    let access = Access::chatgpt("secret".into());
    let tools = [json!({"type":"function","name":"bash"})];
    let items = [user("task"), output("reply"), note("status")];
    let mut req = request(&api, &access, &items[..1]);
    req.tools = &tools;
    let settings = req.settings();
    let (full, input) = req.body(&settings, None);
    assert_eq!(full["instructions"], "");
    assert_eq!(full["input"], json!([note("instructions"), user("task")]));
    assert_eq!(full["prompt_cache_key"], "session");
    let reply = Reply {
        items: vec![items[1].clone()],
        ..Reply::default()
    };
    let base = input
        .unwrap()
        .completed(Some("resp".into()), settings, &reply);
    req.items = &items;
    let wire = |req: &Request<'_>| req.body(&req.settings(), base.as_ref()).0;
    let delta = wire(&req);
    assert_eq!(delta["previous_response_id"], "resp");
    assert_eq!(delta["instructions"], "");
    assert_eq!(delta["input"], json!([note("status")]));
    req.prompt = "changed";
    let replay = wire(&req);
    assert!(replay.get("previous_response_id").is_none());
    assert_eq!(replay["input"][0], note("changed"));
    assert_eq!(&replay["input"].as_array().unwrap()[1..], &items);
    assert_eq!(items[0], user("task"));
}

#[test]
fn astra_prefix_is_separate_from_cache_key_and_excludes_one_off_requests() {
    let access = Access::chatgpt("secret".into());
    let tools = [json!({"type":"function","name":"bash"})];
    let items = [user("task")];
    for (model, effort, tools, prompt, prefix) in [
        ("gpt-6.3-astra", "high", tools.as_slice(), "fixed", true),
        ("other", "high", &tools, "fixed", false),
        ("gpt-6.3-astra", "persistent", &tools, "fixed", false),
        ("gpt-6.3-astra", "high", &[], "summary", false),
        ("gpt-6.3-astra", "high", &tools, "", false),
    ] {
        let mut api = api();
        api.model = model.into();
        api.reasoning_effort = Some(effort.into());
        api.extra.insert("prompt_cache_key".into(), json!(false));
        let mut req = request(&api, &access, &items);
        req.tools = tools;
        req.prompt = prompt;
        let body = req.body(&req.settings(), None).0;
        assert!(body.get("prompt_cache_key").is_none());
        if prefix {
            assert_eq!(body["input"], json!([note(prompt), items[0]]));
            assert_eq!(body["instructions"], "");
        } else {
            assert_eq!(body["input"], json!(items));
            assert_eq!(body["instructions"], prompt);
        }
    }
}

#[test]
fn astra_repairs_map_wire_items_not_the_prefix_or_filtered_reasoning() {
    let mut api = api();
    api.model = "gpt-6.3-astra".into();
    let access = Access::chatgpt("secret".into());
    let items = [
        user_with_images("first", vec!["one".into()]),
        json!({"type":"reasoning"}),
        json!({"type":"reasoning","encrypted_content":"opaque"}),
        user_with_images("last", vec!["two".into(), "three".into()]),
    ];
    let mut req = request(&api, &access, &items[..3]);
    let tools = [json!({"name":"bash"})];
    req.tools = &tools;
    let settings = req.settings();
    let (_, input) = req.body(&settings, None);
    let base = input
        .unwrap()
        .completed(Some("resp".into()), settings.clone(), &Reply::default());
    req.items = &items;
    for (baseline, param, expected) in [
        (None, "input.1.content.1", vec![(0, 1)]),
        (None, "input", vec![(0, 1), (3, 1), (3, 2)]),
        (base.as_ref(), "input[0].content[1]", vec![(3, 1)]),
        (base.as_ref(), "input", vec![(3, 1), (3, 2)]),
    ] {
        let body = req.body(&settings, baseline).0;
        let mut err = Error::reported(&json!({"code":"invalid_image","param":param}), Some(400));
        req.locate_error(&mut err, baseline, &body);
        assert!(
            matches!(err.rejected_input(), Some(RejectedInput::Images(parts)) if parts == &expected)
        );
    }
    for (baseline, diagnostic) in [
        (
            None,
            json!({"code":"invalid_image", "message":"Invalid image at input[3].content[1].image_url"}),
        ),
        (
            None,
            json!({"code":"invalid_image", "param":"input", "message":"Invalid image: input.3.content.1"}),
        ),
        (
            base.as_ref(),
            json!({"code":"invalid_image", "message":"Invalid image at input[0].content[1]"}),
        ),
    ] {
        let body = req.body(&settings, baseline).0;
        let mut err = Error::reported(&diagnostic, Some(400));
        req.locate_error(&mut err, baseline, &body);
        assert!(
            matches!(err.rejected_input(), Some(RejectedInput::Images(parts)) if parts == &[(3, 1)]),
            "{err:?}"
        );
    }
    let body = req.body(&settings, None).0;
    for diagnostic in [
        json!({"param":"input[0].content[0]", "code":"invalid_image"}),
        json!({"param":"input", "code":"invalid_image", "message":"Invalid value: input[1] or input[3]"}),
        json!({"param":"input.0"}),
        json!({"message":"input[0].content: invalid type"}),
        json!({"message":"Invalid value: Input.0"}),
        json!({"param":"input", "message":"Invalid value: input[0]", "code":"invalid_image"}),
    ] {
        let mut err = Error::reported(&diagnostic, Some(400));
        req.locate_error(&mut err, None, &body);
        assert!(
            !err.rejects_input() && err.rejected_input().is_none(),
            "{diagnostic}"
        );
    }
}

#[test]
fn full_input_replays_only_portable_reasoning_and_call_fields() {
    let mut api = api();
    api.extra.insert("max_output_tokens".into(), json!(20));
    let access = Access::chatgpt("secret".into());
    let items = [
        json!({"type":"reasoning","id":"r","encrypted_content":"opaque"}),
        json!({"type":"reasoning","id":"unfinished"}),
        json!({"type":"function_call","namespace":"freehand","name":"bash","id":"fc","call_id":"a","arguments":"{}"}),
        tool_result("a", "result"),
        json!({"type":"message","role":"system","content":"rules"}),
    ];
    let req = request(&api, &access, &items);
    let (body, _) = req.body(&req.settings(), None);
    for key in [
        "stream",
        "stream_id",
        "background",
        "previous_response_id",
        "max_output_tokens",
    ] {
        assert!(body.get(key).is_none(), "unexpected request field: {key}");
    }
    assert_eq!(body["input"].as_array().unwrap().len(), 4);
    assert_eq!(
        body["input"][0],
        json!({"type":"reasoning","encrypted_content":"opaque"})
    );
    assert_eq!(body["input"][1]["namespace"], "freehand");
    assert_eq!(body["input"][2]["call_id"], "a");
    assert_eq!(body["input"][3]["role"], "developer");
    assert!(!body.to_string().contains("secret"));
    assert_eq!(items[4]["role"], "system");
}

#[test]
fn indexed_output_is_ordered_and_requires_a_terminal_event() {
    let mut stream = Stream::default();
    let mut deltas = String::new();
    let mut push = |e: Value| stream.push(e.to_string().as_bytes(), &mut |s| deltas.push_str(s));
    for event in [
        json!({"type":"response.created","response":{"id":"resp"}}),
        json!({"type":"response.output_text.delta","delta":"文字"}),
        json!({"type":"response.output_item.done","output_index":1,"item":output("文字")}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","encrypted_content":"opaque"}}),
    ] {
        assert!(push(event).unwrap().is_none());
    }
    let (id,reply)=push(json!({"type":"response.completed","response":{"id":"resp","usage":{"input_tokens":80,"input_tokens_details":{"cached_tokens":60}}}})).unwrap().unwrap();
    assert_eq!(id.as_deref(), Some("resp"));
    assert_eq!(reply.text, deltas);
    assert_eq!(reply.items[0]["encrypted_content"], "opaque");
    assert_eq!(reply.usage.cached_tokens, 60);
}

#[test]
fn exhausted_context_discards_even_buffered_items_before_output_validation() {
    // Missing output and a call without an ID would normally be stream errors.
    let call = json!({"type":"function_call","name":"request_user_input"});
    for (reason, buffered) in [
        ("model_context_window_exceeded", Some(call)),
        ("context_window_exceeded", Some(output("partial"))),
        ("context_length_exceeded", None),
    ] {
        let mut stream = Stream::default();
        let mut push = |event: Value| {
            stream
                .push(event.to_string().as_bytes(), &mut |_| {})
                .unwrap()
        };
        if let Some(item) = buffered {
            let event = json!({"type":"response.output_item.done","output_index":0,"item":item});
            assert!(push(event).is_none());
        }
        let (id, reply) = push(json!({"type":"response.incomplete","response":{
            "id":"cut", "incomplete_details":{"reason":reason}, "usage":{"output_tokens":17},
            "input_transformations":[{"type":"reasoning","action":"removed","id":"old"}]
        }}))
        .unwrap();
        assert_eq!(reply.incomplete, Some(Incomplete::ContextExhausted));
        assert_eq!(reply.usage.output_tokens, 17);
        assert_eq!(reply.removed_reasoning, ["old"]);
        assert!(reply.items.is_empty() && reply.calls.is_empty() && reply.text.is_empty());
        let (_, input) =
            request(&api(), &Access::chatgpt("secret".into()), &[]).body(&json!({}), None);
        assert!(input.unwrap().completed(id, json!({}), &reply).is_none());
    }
}

#[test]
fn incomplete_call_is_never_executable_or_a_continuation() {
    let data = json!({"type":"response.incomplete","response":{"id":"cut","output":[
        {"type":"function_call","call_id":"a","name":"bash","arguments":"{}"}]}});
    let (id, reply) = Stream::default()
        .push(data.to_string().as_bytes(), &mut |_| {})
        .unwrap()
        .unwrap();
    assert_eq!(reply.incomplete, Some(Incomplete::Other));
    assert!(reply.calls[0].invalid.is_some());
    let (_, input) = request(&api(), &Access::chatgpt("secret".into()), &[]).body(&json!({}), None);
    assert!(input.unwrap().completed(id, json!({}), &reply).is_none());
}

#[test]
fn only_explicit_context_limits_trigger_recovery() {
    for detail in [
        "",
        "Request Entity Too Large",
        "Payload too large (independent of context window limits)",
        "Request exceeds the byte limit (independent of context window)",
        "Payload too large (unrelated to maximum context length)",
        "Rate limit, maximum context exceeded",
    ] {
        let error = Error::reported(&json!({"message":detail}), Some(413));
        assert!(matches!(error, Error::PayloadTooLarge(_)), "{error}");
        assert_eq!(error.status(), Some(413));
    }
    for (status, error) in [
        (Some(413), json!({"code":"context_length_exceeded"})),
        (Some(413), json!({"message":"Prompt token limit exceeded"})),
        (
            Some(413),
            json!({"message":"This model's maximum context length is 200000 tokens"}),
        ),
        (
            Some(503),
            json!({"message":"Input token count exceeds 200000"}),
        ),
        (None, json!({"message":"Prompt is too long"})),
        (None, json!({"code":"model_context_window_exceeded"})),
    ] {
        let error = Error::reported(&error, status);
        assert!(matches!(error, Error::ContextOverflow { .. }), "{error}");
        assert_eq!(error.status(), status);
        assert!(!error.is_transient());
    }
    let throttled = json!({"code":"rate_limit_exceeded", "message":"Maximum context length exceeded per minute"});
    assert!(matches!(
        Error::reported(&throttled, Some(503)),
        Error::Http { .. }
    ));
    for (status, detail) in [
        (400, "invalid tool result"),
        (429, "too many requests"),
        (503, "Throttled: maximum context exceeded"),
    ] {
        let error = Error::reported(&json!({"message":detail}), Some(status));
        assert!(matches!(error, Error::Http { .. }), "{error}");
        assert_eq!(error.is_transient(), status != 400);
    }
}

#[test]
fn plan_limits_are_terminal_in_both_error_formats() {
    let error = json!({"code":"subscription_sharing_usage_limit_exceeded"});
    for data in [
        json!({"type":"error","status":429,"error":error}),
        json!({"type":"response.failed","response":{"error":error}}),
    ] {
        assert!(matches!(
            Stream::default().push(data.to_string().as_bytes(), &mut |_| {}),
            Err(Error::PlanLimit)
        ));
    }
}

async fn fixture() -> (TcpListener, Access) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let access = Access::loopback(
        "fixture-credential".into(),
        listener.local_addr().unwrap().port(),
    );
    (listener, access)
}

#[tokio::test]
async fn cancellation_discards_late_frames_and_the_socket() {
    let (listener, access) = fixture().await;
    let (started, waiting) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        socket.next().await.unwrap().unwrap();
        started.send(()).unwrap();
        let mut next = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let body = next.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(!body.contains("previous_response_id"));
        next.send(Message::text(
            json!({"type":"response.completed","response":{"id":"new","output":[output("fresh")]}})
                .to_string(),
        ))
        .await
        .unwrap();
    });
    let mut client = Client::default();
    let api = api();
    let items = [user("hi")];
    tokio::select! {
        _=waiting=>{},
        _=client.complete(request(&api,&access,&items))=>panic!("cancelled response completed"),
        _=tokio::time::sleep(Duration::from_secs(3))=>panic!("server timed out"),
    }
    let reply = timeout(
        Duration::from_secs(3),
        client.complete(request(&api, &access, &items)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(reply.text, "fresh");
    server.await.unwrap();
}

#[tokio::test]
async fn repeated_stream_interruptions_are_bounded_even_when_connection_retries_are_not() {
    let (listener, access) = fixture().await;
    let server = async {
        for _ in 0..2 {
            let mut socket = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            socket.next().await.unwrap().unwrap();
            let delta = json!({"type":"response.output_text.delta","delta":"partial"});
            socket.send(Message::text(delta.to_string())).await.unwrap();
            socket.close(None).await.unwrap();
        }
    };
    let mut api = api();
    api.retry.stream_max_retries = 1;
    let mut client = Client::default();
    let call = client.complete(request(&api, &access, &[]));
    let (_, result) = timeout(Duration::from_secs(3), async { tokio::join!(server, call) })
        .await
        .unwrap();
    assert!(matches!(result, Err(Error::Interrupted(_))));
}

// Advance the deadlines without letting virtual time race the TCP handshake.
async fn elapse(seconds: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::time::resume();
}

fn completed() -> Message {
    Message::text(
        json!({"type":"response.completed","response":{"id":"resp","output":[output("hi")]}})
            .to_string(),
    )
}

#[tokio::test]
async fn idle_socket_is_replaced_before_sending_even_without_retries() {
    let (listener, access) = fixture().await;
    let items = [user("hello"), output("hi"), user("again")];
    let server = async {
        for input in [&items[..1], &items[..]] {
            let mut socket = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            let message = socket.next().await.unwrap().unwrap();
            let body: Value = serde_json::from_slice(&message.into_data()).unwrap();
            assert!(body.get("previous_response_id").is_none());
            assert_eq!(body["input"], json!(input));
            socket.send(completed()).await.unwrap();
        }
    };
    let calls = async {
        let mut client = Client::default();
        let api = api();
        client
            .complete(request(&api, &access, &items[..1]))
            .await
            .unwrap();
        elapse(80).await;
        client
            .complete(request(&api, &access, &items))
            .await
            .unwrap();
    };
    tokio::join!(server, calls);
}

#[tokio::test]
async fn silent_half_open_socket_fails_in_thirty_seconds_not_five_minutes() {
    let (listener, access) = fixture().await;
    let server = async {
        let mut socket = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        socket.next().await.unwrap().unwrap();
        tokio::time::pause();
        (socket, tokio::time::Instant::now()) // Keep TCP open, never process a ping.
    };
    let api = api();
    let mut client = Client::default();
    let ((_socket, start), result) =
        tokio::join!(server, client.complete(request(&api, &access, &[])));
    assert!(
        start.elapsed() < Duration::from_secs(31),
        "waited {:?}",
        start.elapsed()
    );
    assert!(matches!(result, Err(Error::Interrupted("pong timeout"))));
}

#[tokio::test]
async fn responsive_socket_gets_time_to_reason_but_pongs_cannot_replace_model_events() {
    for started in [false, true] {
        let (listener, access) = fixture().await;
        let server = async {
            let mut socket = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            socket.next().await.unwrap().unwrap();
            if started {
                socket
                    .send(Message::text(r#"{"type":"response.created"}"#))
                    .await
                    .unwrap();
            }
            for _ in 0..if started { 5 } else { 2 } {
                // The returned pong ensures the preceding frames have been read.
                socket.send(Message::Ping(vec![7].into())).await.unwrap();
                assert_eq!(
                    socket.next().await.unwrap().unwrap(),
                    Message::Pong(vec![7].into())
                );
                elapse(21).await;
                let ping = timeout(Duration::from_secs(1), socket.next())
                    .await
                    .expect("no liveness probe")
                    .unwrap()
                    .unwrap();
                assert!(ping.is_ping());
                socket.flush().await.unwrap(); // Tungstenite replies to the ping.
            }
            if started {
                socket.send(completed()).await.unwrap();
            } else {
                elapse(5).await;
            }
            socket
        };
        let api = api();
        let mut client = Client::default();
        let (_socket, result) = tokio::join!(server, client.complete(request(&api, &access, &[])));
        if started {
            assert_eq!(result.unwrap().text, "hi");
        } else {
            assert!(matches!(
                result,
                Err(Error::Interrupted("first event timeout"))
            ));
        }
    }
}
