use super::*;
use crate::{request::Baseline, stream::Stream};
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
        extra: Map::from_iter([
            ("stream_max_retries".into(), json!(0)),
            ("request_max_retries".into(), json!(0)),
        ]),
    }
}
fn request<'a>(api: &'a Api, access: &'a Access, items: &'a [Value]) -> Request<'a> {
    Request {
        api,
        access,
        items,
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
    let base = Baseline::completed(Some("resp".into()), first.settings(), &first, &reply);
    let body = |req: &Request<'_>| req.body(&req.settings(), base.as_ref());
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
    let body = req.body(&req.settings(), None);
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
fn incomplete_call_is_never_executable_or_a_continuation() {
    let data = json!({"type":"response.incomplete","response":{"id":"cut","output":[
        {"type":"function_call","call_id":"a","name":"bash","arguments":"{}"}]}});
    let (id, reply) = Stream::default()
        .push(data.to_string().as_bytes(), &mut |_| {})
        .unwrap()
        .unwrap();
    assert!(reply.incomplete && reply.calls[0].invalid.is_some());
    assert!(
        Baseline::completed(
            id,
            json!({}),
            &request(&api(), &Access::chatgpt("secret".into()), &[]),
            &reply
        )
        .is_none()
    );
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
async fn interrupted_text_does_not_replay_or_execute_unfinished_calls() {
    let (listener, access) = fixture().await;
    let server = tokio::spawn(async move {
        let mut socket = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        socket.next().await.unwrap().unwrap();
        for event in [
            json!({"type":"response.output_text.delta","delta":"partial"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","name":"bash","call_id":"bad","arguments":"{}"}}),
        ] {
            socket.send(Message::text(event.to_string())).await.unwrap();
        }
        socket.close(None).await.unwrap();
    });
    let mut api = api();
    api.extra.insert("stream_max_retries".into(), json!(2));
    let mut attempts = 0;
    let result = Client::default()
        .observe(
            request(&api, &access, &[]),
            |_| {},
            |a| {
                if matches!(a, Attempt::Sending(_)) {
                    attempts += 1;
                }
                Ok(())
            },
        )
        .await;
    server.await.unwrap();
    assert!(matches!(result, Err(Error::Interrupted(_))));
    assert_eq!(attempts, 1);
}
