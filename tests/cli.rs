//! Exercise the actual binary. All endpoints and user files are local to each test.
#[path = "support/sandbox.rs"]
mod sandbox;

use sandbox::{Sandbox, full_history};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output, Stdio},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

impl Sandbox {
    fn run(&self, args: &[&str]) -> Output {
        let output = self.cmd().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
    fn configure(&self, base: &str, mut options: Value) {
        fs::write(self.dir.path().join("issuer"), base).unwrap();
        fs::write(self.home.join("auth.json"),json!({
            "active":"fixture","accounts":{"fixture":{
                "subject":"fixture","client_id":"fixture","issuer":base,
                "access_token":"fixture-access","refresh_token":"fixture-refresh",
                "expires_at":4102444800u64,"plan_usage":true,"scopes":["chatgpt.tokens.use.direct"]
            }}
        }).to_string()).unwrap();
        for key in ["request_max_retries", "stream_max_retries"] {
            if options[key].is_null() {
                options[key] = json!(0);
            }
        }
        fs::write(self.home.join("config.json"), options.to_string()).unwrap();
    }
}

fn server(replies: Vec<(u16, Value)>) -> (String, JoinHandle<Vec<Value>>) {
    use tungstenite::{
        Message, accept_hdr,
        handshake::server::{Request, Response},
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let worker = thread::spawn(move || {
        let mut requests = vec![];
        let mut socket = None;
        let mut previous = None;
        for (status, mut body) in replies {
            let start = Instant::now();
            let frame = loop {
                if socket.is_none() {
                    let stream = loop {
                        if let Ok((stream, _)) = listener.accept() {
                            break stream;
                        }
                        assert!(
                            start.elapsed() < Duration::from_secs(6),
                            "missing socket request"
                        );
                        thread::sleep(Duration::from_millis(5));
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(6)))
                        .unwrap();
                    #[allow(clippy::result_large_err)]
                    let validate = |req: &Request, reply: Response| {
                        assert_eq!(req.uri().path(), "/v1/responses");
                        assert_eq!(req.headers()["authorization"], "Bearer fixture-access");
                        Ok(reply)
                    };
                    socket = Some(accept_hdr(stream, validate).unwrap());
                    previous = None;
                }
                match socket.as_mut().unwrap().read() {
                    Ok(Message::Text(text)) => break serde_json::from_str::<Value>(&text).unwrap(),
                    Ok(Message::Ping(_) | Message::Pong(_)) => continue,
                    _ => socket = None,
                }
            };
            assert_eq!(frame["type"], "response.create");
            assert_eq!(frame["store"], false);
            assert!(frame.get("stream").is_none() && frame.get("background").is_none());
            if let Some(id) = frame.get("previous_response_id") {
                assert_eq!(
                    Some(id),
                    previous.as_ref(),
                    "previous response belongs to another connection"
                );
            }
            requests.push(frame);
            if status == 0 {
                let events = body.as_array().unwrap();
                for event in events {
                    socket
                        .as_mut()
                        .unwrap()
                        .send(Message::text(event.to_string()))
                        .unwrap();
                }
                // A terminal incomplete event ends the response, not the connection.
                if events
                    .last()
                    .is_some_and(|e| e["type"] == "response.incomplete")
                {
                    previous = None;
                } else {
                    socket = None;
                }
                continue;
            }
            let msg = if status == 200 {
                body["id"] = json!(format!("resp_{}", requests.len()));
                previous = Some(body["id"].clone());
                json!({"type":"response.completed","response":body})
            } else {
                previous = None;
                json!({"type":"error","status":status,"error":body["error"]})
            };
            socket
                .as_mut()
                .unwrap()
                .send(Message::text(msg.to_string()))
                .unwrap();
        }
        requests
    });
    (url, worker)
}

fn reply(text: &str) -> (u16, Value) {
    (
        200,
        json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}],"usage":{"input_tokens":123,"output_tokens":11,"input_tokens_details":{"cached_tokens":33}}}),
    )
}

fn bash(cmd: &str) -> (u16, Value) {
    (
        200,
        json!({"status":"completed","output":[{"type":"function_call","name":"bash","call_id":"call-1","arguments":json!({"command":cmd,"description":"Exercise local files"}).to_string()}]}),
    )
}

fn json_lines(out: &Output) -> Vec<Value> {
    std::str::from_utf8(&out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn skills_use_only_the_personal_and_trusted_project_agents_directories() {
    let s = Sandbox::new();
    let home = s.dir.path();
    let project = &s.project;
    let nested = project.join("src");
    fs::create_dir(&nested).unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(project)
            .status()
            .unwrap()
            .success()
    );
    for (base, name, description) in [
        (
            home.join(".agents/skills"),
            "personal",
            "Personal instructions",
        ),
        (home.join(".agents/skills"), "review", "Personal review"),
        (project.join(".agents/skills"), "review", "Project review"),
        (
            project.join(".agents/skills"),
            "local",
            "Project instructions",
        ),
        (
            nested.join(".agents/skills"),
            "nested",
            "Ignored nested skill",
        ),
        (s.home.join("skills"), "custom", "Ignored custom home"),
        (
            home.join(".freehand/skills"),
            "old",
            "Ignored personal skill",
        ),
        (
            project.join(".freehand/skills"),
            "legacy",
            "Ignored project skill",
        ),
        (home.join(".codex/skills"), "codex", "Ignored Codex skill"),
    ] {
        let folder = base.join(name);
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n"),
        )
        .unwrap();
    }
    let list = || {
        let out = s.cmd().current_dir(&nested).arg("skills").output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let untrusted = list();
    assert!(untrusted.contains("Personal instructions") && untrusted.contains("Personal review"));
    assert!(!untrusted.contains("Project") && !untrusted.contains("Ignored"));

    let (url, worker) = server(vec![reply("reviewed")]);
    s.configure(
        &url,
        json!({"projects":{(project.display().to_string()):"trusted"}}),
    );
    let trusted = list();
    assert!(trusted.contains("Personal instructions") && trusted.contains("Project instructions"));
    assert!(trusted.contains("Project review") && !trusted.contains("Personal review"));
    assert!(!trusted.contains("Ignored"));
    let out = s
        .cmd()
        .current_dir(nested)
        .args(["-p", "/review changes"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = worker.join().unwrap();
    let text = full_history(&requests[0])[0]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("Personal instructions") && text.contains("Project instructions"));
    assert!(!text.contains("Ignored") && !text.contains("Personal review"));
    let path = project.join(".agents/skills/review/SKILL.md");
    assert!(text.contains(&format!("read {} first", path.display())) && text.ends_with("changes"));
}

#[test]
fn shell_edits_context_and_resume_keeps_the_unedited_history() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.project.join("AGENTS.md"), "project instructions").unwrap();
    let (url, worker) = server(vec![
        bash(
            r#"printf 'alpha\n' > task.txt; printf '%s' '{"items":[{"role":"user","content":"edited"}]}' > "$FREEHAND_SESSION/transcript.json"; cat task.txt"#,
        ),
        reply("first answer"),
        reply("second answer"),
        reply("different answer"),
    ]);
    sandbox.configure(
        &url,
        json!({"projects":{(sandbox.project.display().to_string()):"trusted"}}),
    );
    let mut child = sandbox
        .cmd()
        .args(["--json", "-p", "-"])
        .env("OPENAI_API_KEY", "local-canary")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all("first request 🌏".as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let events = json_lines(&out);
    assert!(out.status.success(), "{events:?}");
    assert_eq!(events[0]["type"], "session");
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "context_edit" && e["tail"] == 2)
    );
    let done = events.last().unwrap();
    assert_eq!(done["summary"], "first answer");
    assert_eq!(
        done["usage"],
        json!({
            "model_calls": 2,
            "tool_calls": 1,
            "input_tokens": 123,
            "output_tokens": 11,
            "cached_tokens": 33
        })
    );
    assert_eq!(
        fs::read_to_string(sandbox.project.join("task.txt")).unwrap(),
        "alpha\n"
    );
    let id = events[0]["id"].as_str().unwrap();
    let dir = sandbox.home.join("sessions").join(id);
    assert_eq!(
        fs::metadata(dir.join("transcript.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let next = sandbox.run(&["-c", "-p", "next request"]);
    assert_eq!(next.stdout, b"second answer\n");
    let fork = sandbox.run(&["--fork", "--resume", id, "-p", "forked", "--json"]);
    assert_ne!(json_lines(&fork)[0]["id"], id);
    let export = String::from_utf8(sandbox.run(&["sessions", "export", id]).stdout).unwrap();
    assert!(export.contains("first request 🌏") && export.contains("second answer"));
    assert!(!export.contains("forked"));
    let req = worker.join().unwrap();
    assert_eq!(req[0]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(req[0]["tools"][0]["tools"][0]["name"], "bash");
    assert!(
        full_history(&req[0])[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("project instructions")
    );
    assert!(req.iter().all(|r| r.get("previous_response_id").is_none()));
    let edited = full_history(&req[1]);
    assert_eq!(edited[0]["content"], "edited");
    assert_eq!(edited[1]["call_id"], "call-1");
    assert!(
        edited[2]["output"]
            .as_str()
            .unwrap()
            .starts_with("alpha\n[exit 0,")
    );
    // Only the edited turn should show an estimate. Usage above is still the
    // provider's actual token count, and the following turn has exact usage.
    assert!(
        req[1]["input"]
            .to_string()
            .contains("[harness] turn 1 | context ~")
    );
    assert!(
        req[2]["input"]
            .to_string()
            .contains("[harness] turn 2 | context 123 tokens")
    );
    assert!(req[2]["input"].to_string().contains("next request"));
    assert!(!req[3]["input"].to_string().contains("local-canary"));

    // A later /context edit may replace the entire model transcript. Rewind
    // should still restore the context that was active before "next request".
    let home = freehand_core::Home(sandbox.home.clone());
    let session = freehand_core::Session::open(&home, id).unwrap();
    fs::write(dir.join("transcript.json"), r#"{"items":[]}"#).unwrap();
    let mut edited = session.fork().unwrap();
    assert!(edited.items.is_empty());
    edited.rewind(2, true, None).unwrap();
    assert_eq!(edited.items[0]["content"], "edited");
    assert!(!json!(edited.items).to_string().contains("next request"));
}

#[test]
fn invalid_edit_recovery_and_hook_block_commands() {
    let sandbox = Sandbox::new();
    let (url, worker) = server(vec![
        bash(r#"echo 42 > "$FREEHAND_SESSION/transcript.json""#),
        bash("touch forbidden"),
        reply("safe"),
    ]);
    sandbox.configure(&url,json!({"hooks":{"pre_bash":["case $(cat) in *forbidden*) echo denied >&2; exit 2;; esac"]}}));
    fs::write(
        sandbox.project.join("AGENTS.md"),
        "project should be ignored",
    )
    .unwrap();
    let output = sandbox.run(&["-p", "hello"]);
    assert_eq!(output.stdout, b"safe\n");
    assert!(!sandbox.project.join("forbidden").exists());
    let req = worker.join().unwrap();
    assert!(
        !req[0]["input"]
            .to_string()
            .contains("project should be ignored")
    );
    assert!(
        req[1]["input"]
            .to_string()
            .contains("previous transcript is used")
    );
    assert!(
        req[2]["input"]
            .to_string()
            .contains("blocked by hook: denied")
    );
}

#[test]
fn failing_websocket_event_is_not_an_answer() {
    let sandbox = Sandbox::new();
    let (url, worker) = server(vec![(403, json!({"error":{"message":"no access"}}))]);
    sandbox.configure(&url, json!({}));
    let output = sandbox.cmd().args(["-p", "hello"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("403"));
    worker.join().unwrap();
}

#[test]
fn max_turns_stops_before_the_next_call() {
    let sandbox = Sandbox::new();
    let (url, worker) = server(vec![bash("printf test")]);
    sandbox.configure(&url, json!({"max_turns":1}));
    let events = json_lines(&sandbox.run(&["-p", "hello", "--json"]));
    assert_eq!(events.last().unwrap()["status"], "stopped_max_turns");
    worker.join().unwrap();
}

#[test]
fn old_model_settings_and_sessions_use_astra_but_explicit_unknown_ids_fail() {
    let sandbox = Sandbox::new();
    let (url, worker) = server(vec![reply("first"), reply("next")]);
    sandbox.configure(&url, json!({"model":"old-model"}));
    let first = sandbox.run(&["-p", "hello", "--json"]);
    let events = json_lines(&first);
    let path =
        PathBuf::from(events.last().unwrap()["session"].as_str().unwrap()).join("config.json");
    let mut saved = freehand_core::read_json(&path).unwrap();
    saved["model"] = json!("old-model");
    fs::write(path, saved.to_string()).unwrap();
    sandbox.run(&["-c", "-p", "continue"]);
    for request in worker.join().unwrap() {
        assert_eq!(request["model"], "gpt-6.3-astra");
    }
    let out = sandbox
        .cmd()
        .args(["--model", "other-model", "-p", "hello"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Unsupported model"));
}

#[test]
fn bad_config_and_unknown_sessions_do_not_touch_user_files() {
    let sandbox = Sandbox::new();
    let path = sandbox.home.join("config.json");
    fs::write(&path, "{!}").unwrap();
    let out = sandbox.cmd().args(["doctor"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("line 1 column"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "{!}");
    fs::write(&path, "{}").unwrap();
    let out = sandbox
        .cmd()
        .args(["sessions", "rm", "..", "-y"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(path.exists());
}

#[test]
fn rejected_edit_restores_a_known_good_transcript() {
    let sandbox = Sandbox::new();
    let (url, worker) = server(vec![
        bash(
            r#"echo run >> counter; echo '[{"role":"user","content":"edited bad message"}]' > "$FREEHAND_SESSION/transcript.json"; cat counter"#,
        ),
        (
            422,
            json!({"error":{"message":"input[1].content: invalid type"}}),
        ),
        reply("recovered"),
    ]);
    sandbox.configure(&url, json!({}));
    let output = sandbox.run(&["-p", "original message", "--json"]);
    let events = json_lines(&output);
    assert_eq!(events.last().unwrap()["summary"], "recovered");
    let req = worker.join().unwrap();
    assert!(req[1]["input"].to_string().contains("edited bad message"));
    let restored = full_history(&req[2]);
    assert!(
        !restored
            .iter()
            .any(|item| item["content"] == "edited bad message")
    );
    assert_eq!(restored[1]["type"], "function_call");
    assert_eq!(restored[1]["call_id"], "call-1");
    assert_eq!(restored[2]["type"], "function_call_output");
    assert_eq!(restored[2]["call_id"], "call-1");
    assert!(
        restored[2]["output"]
            .as_str()
            .unwrap()
            .starts_with("run\n[exit 0,")
    );
    assert_eq!(
        fs::read_to_string(sandbox.project.join("counter")).unwrap(),
        "run\n"
    );
    assert!(req[2]["input"].to_string().contains("original message"));
    let id = events[0]["id"].as_str().unwrap();
    sandbox.run(&["trace", id, "--verify"]);
    let recorded = sandbox.run(&["trace", id, "--request", "2"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&recorded.stdout).unwrap(),
        req[1]
    );
    let session = sandbox.home.join("sessions").join(id);
    assert!(!session.join(".state/snapshots").exists());
    sandbox.run(&["sessions", "rm", id, "-y"]);
    assert!(!session.exists());
    assert!(!sandbox.home.join("trace").join(id).exists());
    let before = sandbox.home.join("trash").read_dir().unwrap().count();
    sandbox.run(&["gc", "--days", "0", "--dry-run"]);
    assert_eq!(
        sandbox.home.join("trash").read_dir().unwrap().count(),
        before
    );
    sandbox.run(&["gc", "--days", "0"]);
    assert_eq!(sandbox.home.join("trash").read_dir().unwrap().count(), 0);
}

#[test]
fn rejected_edit_keeps_the_follow_up_that_triggered_validation() {
    let s = Sandbox::new();
    let (url, worker) = server(vec![
        reply("first answer"),
        (
            0,
            json!([{"type":"response.failed","response":{"error":{
                "type":"invalid_request_error","param":"input[1].content","message":"Invalid value"
            }}}]),
        ),
        reply("recovered"),
    ]);
    s.configure(&url, json!({"unbounded_connection_retries":false}));
    let first = json_lines(&s.run(&["-p", "original task", "--json"]));
    let dir = PathBuf::from(first[0]["path"].as_str().unwrap());
    fs::write(
        dir.join("transcript.json"),
        r#"[{"role":"user","content":42}]"#,
    )
    .unwrap();
    s.run(&["-c", "-p", "new instruction"]);
    let requests = worker.join().unwrap();
    assert_eq!(full_history(&requests[1])[0]["content"], 42);
    let restored = requests[2]["input"].to_string();
    assert!(restored.contains("first answer"));
    assert_eq!(restored.matches("new instruction").count(), 1);
}

#[test]
fn configuration_failure_leaves_an_edit_pending_across_resume() {
    let s = Sandbox::new();
    let (url, worker) = server(vec![
        bash(
            r#"echo '[{"role":"user","content":"new context"}]' > "$FREEHAND_SESSION/transcript.json"; printf recorded"#,
        ),
        (
            400,
            json!({"error":{"code":"invalid_request_error","param":"service_tier","message":"Unsupported setting"}}),
        ),
    ]);
    s.configure(&url, json!({"unbounded_connection_retries":false}));
    let out = s
        .cmd()
        .args(["-p", "original task", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    worker.join().unwrap();
    let events = json_lines(&out);
    assert!(
        events.last().unwrap()["summary"]
            .as_str()
            .unwrap()
            .contains("Unsupported setting")
    );
    // The prefix is a setting, not the edited transcript. Even an input
    // rejection at its wire index must leave the edit pending.
    let (url, worker) = server(vec![(
        400,
        json!({"error":{
            "param":"input[0].content", "message":"Invalid instructions"
        }}),
    )]);
    s.configure(&url, json!({"unbounded_connection_retries":false}));
    let out = s.cmd().args(["-c", "-p", "check edit"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Invalid instructions"));
    assert_eq!(
        full_history(&worker.join().unwrap()[0])[0]["content"],
        "new context"
    );
    let (url, worker) = server(vec![
        (
            400,
            json!({"error":{"message":"No tool call found for function call output with call_id call_x"}}),
        ),
        reply("recovered"),
    ]);
    s.configure(&url, json!({}));
    s.run(&["-c", "-p", "try again"]);
    let requests = worker.join().unwrap();
    assert_eq!(full_history(&requests[0])[0]["content"], "new context");
    let restored = requests[1]["input"].to_string();
    assert!(restored.contains("original task") && restored.contains("try again"));
    assert!(
        full_history(&requests[1])[2]["output"]
            .as_str()
            .unwrap()
            .starts_with("recorded")
    );
}

fn exhausted() -> (u16, Value) {
    (
        0,
        json!([
            {"type":"response.output_text.delta","delta":"discard-this-text"},
            {"type":"response.incomplete","response":{
                "id":"cut", "incomplete_details":{"reason":"model_context_window_exceeded"},
                "usage":{"input_tokens":400,"output_tokens":22,"input_tokens_details":{"cached_tokens":200}},
                "output":[reply("discard-this-text").1["output"][0],
                    {"type":"reasoning","id":"partial","encrypted_content":"discard-this-reasoning"},
                    bash("touch discard-this-file").1["output"][0]]
            }}
        ]),
    )
}

#[test]
fn exhausted_context_without_a_summary_preserves_completed_work_on_resume() {
    let s = Sandbox::new();
    let mut first = bash("echo completed >> runs");
    for id in ["keep", "drop"] {
        first.1["output"].as_array_mut().unwrap().insert(
            0,
            json!({"type":"reasoning","id":id,"encrypted_content":id}),
        );
    }
    let mut cut = exhausted();
    cut.1[1]["response"]["input_transformations"] =
        json!([{"type":"reasoning","action":"removed","id":"drop"}]);
    let (url, worker) = server(vec![first, cut, reply("resumed")]);
    s.configure(
        &url,
        json!({"max_turns":2,"unbounded_connection_retries":false}),
    );
    let out = s
        .cmd()
        .args(["-p", "initial task", "--json"])
        .output()
        .unwrap();
    let events = json_lines(&out);
    let result = events.last().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(result["status"], "context_full");
    assert_eq!(
        result["usage"],
        json!({"model_calls":2,"tool_calls":1,"input_tokens":400,"cached_tokens":200,"output_tokens":22})
    );
    assert!(
        events
            .windows(2)
            .any(|pair| pair[0]["type"] == "text" && pair[1]["type"] == "discard_text")
    );
    let dir = PathBuf::from(events[0]["path"].as_str().unwrap());
    for file in [
        "messages.jsonl",
        "transcript.json",
        ".state/transcript.last_good.json",
    ] {
        assert!(
            !fs::read_to_string(dir.join(file))
                .unwrap()
                .contains("discard-this")
        );
    }
    s.run(&["-c", "-p", "continue work"]);
    let requests = worker.join().unwrap();
    let input = requests[2]["input"].as_array().unwrap();
    assert!(
        input
            .iter()
            .any(|item| item["type"] == "function_call_output")
    );
    assert!(input.iter().any(|item| item["encrypted_content"] == "keep"));
    assert!(!input.iter().any(|item| item["encrypted_content"] == "drop"));
    assert!(!requests[2].to_string().contains("discard-this"));
    assert_eq!(
        fs::read_to_string(s.project.join("runs")).unwrap(),
        "completed\n"
    );
    assert!(!s.project.join("discard-this-file").exists());
}

#[test]
fn exhausted_context_recovers_once_and_rolls_back_only_rejected_input() {
    let failed = (
        0,
        json!([
            {"type":"response.output_text.delta","delta":"discard-this-text"},
            {"type":"response.failed","response":{"error":{"code":"context_length_exceeded"}}}
        ]),
    );
    for (next, status, rejected, discards) in [
        (reply("finished"), "replied", false, 1),
        (exhausted(), "context_full", false, 2),
        (failed, "context_full", true, 2),
        (
            (400, json!({"error":{"code":"context_length_exceeded"}})),
            "context_full",
            true,
            1,
        ),
    ] {
        let s = Sandbox::new();
        let (url, worker) = server(vec![
            reply("earlier answer"),
            exhausted(),
            reply("checkpoint"),
            next,
        ]);
        s.configure(&url, json!({
            "max_turns":2, "unbounded_connection_retries":false, "compaction":{"keep_recent_tokens":0}
        }));
        s.run(&["-p", &"prior task ".repeat(70)]);
        let out = s
            .cmd()
            .args(["-c", "-p", "latest instruction", "--json"])
            .output()
            .unwrap();
        let events = json_lines(&out);
        let result = events.last().unwrap();
        let requests = worker.join().unwrap();
        assert_eq!(result["status"], status);
        assert_eq!(
            events
                .iter()
                .filter(|e| e["type"] == "discard_text")
                .count(),
            discards
        );
        assert_eq!(result["usage"]["tool_calls"], 0);
        assert_eq!(result["usage"]["model_calls"], if rejected { 3 } else { 4 });
        assert_eq!(
            events
                .iter()
                .filter(|e| e["type"] == "compaction_start")
                .count(),
            1
        );
        assert!(requests[2]["input"].to_string().contains("earlier answer"));
        assert!(requests[3]["input"].to_string().contains("<summary>"));
        for request in &requests[2..] {
            assert!(request.get("previous_response_id").is_none());
            assert!(!request.to_string().contains("discard-this"));
        }
        let dir = PathBuf::from(events[0]["path"].as_str().unwrap());
        let transcript = fs::read_to_string(dir.join("transcript.json")).unwrap();
        assert_eq!(transcript.contains("earlier answer"), rejected);
        assert_eq!(transcript.contains("<summary>"), !rejected);
        assert_eq!(transcript.matches("latest instruction").count(), 1);
        assert!(!transcript.contains("discard-this"));
        assert!(!s.project.join("discard-this-file").exists());
    }
}

#[test]
fn payload_limit_keeps_earlier_images_without_repair_or_compaction() {
    let s = Sandbox::new();
    let detail = "Payload too large (independent of context window)";
    let (url, worker) = server(vec![
        reply("earlier answer"),
        (413, json!({"error":{"message":detail,"param":"input"}})),
        reply("resumed"),
    ]);
    s.configure(
        &url,
        json!({
            "request_max_retries":1, "unbounded_connection_retries":false,
            "compaction":{"keep_recent_tokens":0}
        }),
    );
    let first = json_lines(&s.run(&["-p", &"prior task ".repeat(70), "--json"]));
    let path = PathBuf::from(first[0]["path"].as_str().unwrap()).join("transcript.json");
    let mut history = freehand_core::read_json(&path).unwrap();
    let image = json!({"type":"input_image","image_url":"https://example.org/chart.png"});
    history["items"][0]["content"]
        .as_array_mut()
        .unwrap()
        .push(image.clone());
    fs::write(&path, history.to_string()).unwrap();
    let out = s
        .cmd()
        .args(["-c", "-p", "follow up", "--json"])
        .output()
        .unwrap();
    let events = json_lines(&out);
    let result = events.last().unwrap();
    assert_eq!(result["status"], "error");
    let message = result["summary"].as_str().unwrap();
    for phrase in ["HTTP 413", detail, "images", "attachments"] {
        assert!(message.contains(phrase), "{message}");
    }
    assert!(!events.iter().any(|e| matches!(
        e["type"].as_str(),
        Some("compaction_start" | "retry" | "reconnect")
    )));
    let saved = freehand_core::read_json(&path).unwrap();
    s.run(&["-c", "-p", "continue"]);
    let requests = worker.join().unwrap();
    assert_eq!(
        saved["items"].as_array().unwrap(),
        full_history(&requests[1])
    );
    assert_eq!(full_history(&requests[2])[0]["content"][1], image);
}

#[test]
fn only_transient_provider_errors_spend_request_retries() {
    for (error, retry) in [
        (
            (429, json!({"error":{"code":"credit_balance_exhausted"}})),
            false,
        ),
        ((503, json!({"error":{"type":"insufficient_quota"}})), false),
        (
            (
                0,
                json!([{"type":"response.failed","response":{"error":{"code":"credit_balance_exhausted"}}}]),
            ),
            false,
        ),
        ((429, json!({"error":{"code":"rate_limit_exceeded"}})), true),
        ((503, json!({"error":{"code":"server_error"}})), true),
    ] {
        let s = Sandbox::new();
        let mut responses = vec![error];
        if retry {
            responses.push(reply("recovered"));
        }
        let (url, worker) = server(responses);
        s.configure(
            &url,
            json!({"request_max_retries":1, "unbounded_connection_retries":false}),
        );
        let out = s.cmd().args(["-p", "work", "--json"]).output().unwrap();
        let events = json_lines(&out);
        assert_eq!(worker.join().unwrap().len(), 1 + usize::from(retry));
        assert_eq!(
            events.iter().filter(|e| e["type"] == "reconnect").count(),
            usize::from(retry),
            "{events:?}"
        );
        let result = events.last().unwrap();
        if retry {
            assert_eq!(result["status"], "done");
            assert_eq!(result["summary"], "recovered");
        } else {
            assert_eq!(result["status"], "error");
            assert!(
                result["summary"]
                    .as_str()
                    .unwrap()
                    .contains("no credit or quota left"),
                "{result}"
            );
        }
    }
}

#[test]
fn exhausted_quota_during_proactive_compaction_stops_the_submission() {
    let s = Sandbox::new();
    let (url, worker) = server(vec![
        reply("earlier answer"),
        (429, json!({"error":{"code":"insufficient_quota"}})),
    ]);
    s.configure(
        &url,
        json!({
            "unbounded_connection_retries":false,
            "compaction":{"enabled":true,"threshold_tokens":1,"keep_recent_tokens":0}
        }),
    );
    s.run(&["-p", &"prior task ".repeat(70)]);
    let out = s
        .cmd()
        .args(["-c", "-p", "continue", "--json"])
        .output()
        .unwrap();
    let events = json_lines(&out);
    assert_eq!(worker.join().unwrap().len(), 2);
    assert!(events.iter().any(|e| e["type"] == "compaction_failed"));
    let result = events.last().unwrap();
    assert_eq!(result["status"], "error");
    assert!(
        result["summary"]
            .as_str()
            .unwrap()
            .contains("no credit or quota left"),
        "{result}"
    );
}

#[test]
fn exhausted_context_shares_one_recovery_attempt_with_rejected_requests() {
    let overflow = || (400, json!({"error":{"code":"context_length_exceeded"}}));
    for (first, last, calls) in [
        (exhausted(), exhausted(), 5),
        (exhausted(), overflow(), 4),
        (overflow(), exhausted(), 4),
        (overflow(), overflow(), 3),
        (
            (
                413,
                json!({"error":{"message":"Prompt token limit exceeded (201 > 200 tokens)"}}),
            ),
            (503, json!({"error":{"code":"context_length_exceeded"}})),
            3,
        ),
    ] {
        let s = Sandbox::new();
        let (url, worker) = server(vec![
            reply("earlier answer"),
            first,
            reply("checkpoint"),
            bash("printf complete"),
            last,
        ]);
        s.configure(&url, json!({
            "max_turns":3, "request_max_retries":1, "unbounded_connection_retries":false, "compaction":{"keep_recent_tokens":0}
        }));
        s.run(&["-p", &"prior task ".repeat(70)]);
        // The successful tool round has accepted the summary and created a fresh
        // compaction boundary. The same submission still gets only one recovery.
        let out = s
            .cmd()
            .args(["-c", "-p", &"new task ".repeat(70), "--json"])
            .output()
            .unwrap();
        let events = json_lines(&out);
        assert_eq!(worker.join().unwrap().len(), 5);
        let result = events.last().unwrap();
        assert_eq!(result["status"], "context_full");
        assert_eq!(result["usage"]["tool_calls"], 1);
        assert_eq!(result["usage"]["model_calls"], calls);
        assert_eq!(
            events
                .iter()
                .filter(|e| e["type"] == "compaction_start")
                .count(),
            1,
            "one recovery even when a tool separates exhaustion and overflow"
        );
    }
}

#[test]
fn exhausted_context_during_summary_keeps_prior_history_and_charges_usage() {
    let s = Sandbox::new();
    let (url, worker) = server(vec![reply("earlier answer"), exhausted(), exhausted()]);
    s.configure(
        &url,
        json!({"unbounded_connection_retries":false,"compaction":{"keep_recent_tokens":0}}),
    );
    s.run(&["-p", &"prior task ".repeat(70)]);
    let out = s
        .cmd()
        .args(["-c", "-p", "latest instruction", "--json"])
        .output()
        .unwrap();
    let events = json_lines(&out);
    let requests = worker.join().unwrap();
    assert_eq!(requests[2]["tools"], json!([]));
    let result = events.last().unwrap();
    assert_eq!(result["status"], "context_full");
    assert_eq!(result["usage"]["output_tokens"], 11 + 22 + 22);
    assert_eq!(result["usage"]["model_calls"], 3);
    assert_eq!(result["usage"]["tool_calls"], 0);
    assert!(events.iter().any(|e| e["type"] == "compaction_failed"));
    assert_eq!(events.iter().filter(|e| e["type"] == "text").count(), 1);
    let dir = PathBuf::from(events[0]["path"].as_str().unwrap());
    let saved = freehand_core::read_json(&dir.join("transcript.json")).unwrap();
    assert_eq!(
        saved["items"].as_array().unwrap(),
        full_history(&requests[1])
    );
}

#[test]
fn output_limit_still_continues_with_the_partial_answer() {
    let s = Sandbox::new();
    let (url, worker) = server(vec![
        (
            0,
            json!([{"type":"response.incomplete","response":{
                "incomplete_details":{"reason":"max_output_tokens"}, "output":reply("first part").1["output"]
            }}]),
        ),
        reply("last part"),
    ]);
    s.configure(&url, json!({"unbounded_connection_retries":false}));
    let events = json_lines(&s.run(&["-p", "write", "--json"]));
    let requests = worker.join().unwrap();
    assert!(requests[1]["input"].to_string().contains("first part"));
    assert_eq!(events.last().unwrap()["summary"], "last part");
}

#[test]
fn rejected_compaction_restores_the_pending_edit_and_stops() {
    let s = Sandbox::new();
    let (url, worker) = server(vec![
        reply("first answer"),
        reply("concise checkpoint"),
        (
            400,
            json!({"error":{"param":"input[1]","message":"Invalid message"}}),
        ),
    ]);
    s.configure(&url, json!({"unbounded_connection_retries":false,"compaction":{"enabled":true,"threshold_tokens":1,"keep_recent_tokens":0}}));
    let first = json_lines(&s.run(&["-p", "original task", "--json"]));
    let dir = PathBuf::from(first[0]["path"].as_str().unwrap());
    let edit = "pending edit ".repeat(100);
    fs::write(
        dir.join("transcript.json"),
        json!([{"role":"user","content":edit}]).to_string(),
    )
    .unwrap();
    let out = s
        .cmd()
        .args(["-c", "-p", "continue work", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let requests = worker.join().unwrap();
    assert!(requests[2]["input"].to_string().contains("<summary>"));
    let restored = freehand_core::read_json(&dir.join("transcript.json")).unwrap();
    assert_eq!(restored["items"][0]["content"], edit);
    assert!(restored.to_string().contains("continue work"));
    let events = json_lines(&out);
    assert!(
        events.last().unwrap()["summary"]
            .as_str()
            .unwrap()
            .contains("compacted")
    );
    assert_eq!(events.last().unwrap()["usage"]["model_calls"], 2);
    assert!(!events.iter().any(|event| event["type"] == "retry"));
}

#[test]
fn overflow_after_resuming_an_unvalidated_summary_restores_later_input() {
    let s = Sandbox::new();
    let overflow = (400, json!({"error":{"code":"context_length_exceeded"}}));
    let (url, worker) = server(vec![
        reply("first answer"),
        overflow.clone(),
        reply("checkpoint"),
        overflow,
    ]);
    // End the submission after generating the summary but before using it.
    s.configure(&url, json!({"max_turns":1,"unbounded_connection_retries":false,"compaction":{"keep_recent_tokens":0}}));
    s.run(&["-p", "original task"]);
    let paused = json_lines(&s.run(&["-c", "-p", "continue work", "--json"]));
    assert_eq!(paused.last().unwrap()["status"], "stopped_max_turns");
    let out = s
        .cmd()
        .args(["-c", "-p", "new instruction", "--json"])
        .output()
        .unwrap();
    let requests = worker.join().unwrap();
    assert!(requests[3]["input"].to_string().contains("<summary>"));
    assert_eq!(json_lines(&out).last().unwrap()["status"], "context_full");
    let dir = PathBuf::from(paused[0]["path"].as_str().unwrap());
    let restored = freehand_core::read_json(&dir.join("transcript.json")).unwrap();
    let items = restored["items"].as_array().unwrap();
    let original = full_history(&requests[1]);
    assert_eq!(items.len(), original.len() + 1);
    assert_eq!(&items[..original.len()], original);
    assert_eq!(
        items.last().unwrap()["content"][0]["text"],
        "new instruction"
    );
}

#[test]
fn missing_or_damaged_metadata_recovers_turns_and_preserves_command_logs() {
    for (damaged, prior_output) in [
        (None, 0),
        (Some("[]"), 0),
        (Some(r#"{"turn":12,"#), 0),
        (Some(r#"{"input_tokens":"?","output_tokens":27}"#), 27),
    ] {
        let s = Sandbox::new();
        let (url, worker) = server(vec![
            bash("printf before"),
            reply("finished"),
            bash("printf after"),
            reply("done"),
        ]);
        s.configure(&url, json!({}));
        let first = json_lines(&s.run(&["-p", "original task", "--json"]));
        let dir = PathBuf::from(first[0]["path"].as_str().unwrap());
        let log = dir.join("log/outputs/t001_c1.txt");
        let original = fs::read(&log).unwrap();
        let state = dir.join(".state");
        let meta = state.join("meta.json");
        let backups = || {
            state
                .read_dir()
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("meta.damaged-"))
                .map(|e| fs::read_to_string(e.path()).unwrap())
                .collect::<Vec<_>>()
        };
        if let Some(data) = damaged {
            fs::write(&meta, data).unwrap();
            let listed = s.run(&["sessions"]);
            assert!(
                String::from_utf8_lossy(&listed.stdout).contains("original task"),
                "lost session with {data}"
            );
            assert_eq!(fs::read_to_string(&meta).unwrap(), data);
            assert!(backups().is_empty());
        } else {
            fs::remove_file(&meta).unwrap();
        }
        let events = json_lines(&s.run(&["-c", "-p", "continue work", "--json"]));
        let requests = worker.join().unwrap();
        assert!(requests[2]["input"].to_string().contains("finished"));
        assert_eq!(fs::read(log).unwrap(), original);
        assert!(dir.join("log/outputs/t003_c1.txt").is_file());
        if let Some(data) = damaged {
            assert_eq!(backups(), [data]);
            assert!(
                events.iter().any(|e| e["type"] == "notice"
                    && e["text"].as_str().unwrap().contains("usage totals"))
            );
        }
        let usage = &events.last().unwrap()["usage"];
        assert_eq!(usage["input_tokens"], 123);
        assert_eq!(usage["output_tokens"], prior_output + 11);
    }
}

fn gc_fixture() -> anyhow::Result<(Sandbox, PathBuf, PathBuf)> {
    let sandbox = Sandbox::new();
    let session = sandbox.home.join("sessions/keep");
    let store = session.join(".state/snapshots");
    fs::create_dir_all(&store)?;
    let info = session.join("session.json");
    fs::write(info, r#"{"id":"keep","bookmarked":true}"#)?;
    fs::write(session.join(".state/session.lock"), "")?;
    Ok((sandbox, session, store))
}

#[test]
fn gc_previews_and_retries_cleanup_without_aging_live_undo() -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    use std::{os::unix::fs::symlink, time::SystemTime};
    let (sandbox, session, store) = gc_fixture()?;
    let note = sandbox.project.join("note");
    let transcript = session.join("transcript.json");
    fs::write(&transcript, "conversation")?;
    fs::write(&note, "manual edits")?;
    // Legacy histories may contain more than 100 points. A shared blob is
    // still needed as the before-version of the next point.
    let version = |data: &str| -> anyhow::Result<Value> {
        let digest = format!("{:x}", Sha256::digest(data));
        fs::write(store.join(&digest), data)?;
        Ok(json!({"digest":digest, "mode":420}))
    };
    let old = version("old")?;
    let shared = version("shared")?;
    let latest = version("latest")?;
    let mut turns = vec![
        json!({"root":sandbox.project,"changes":{"note":{"before":old,"after":shared}}}),
        json!({"root":sandbox.project,"changes":{"note":{"before":shared,"after":latest}}}),
    ];
    turns.resize(101, json!({"root":sandbox.project,"changes":{}}));
    let history = store.join("history.json");
    let original = serde_json::to_vec(&turns)?;
    fs::write(&history, &original)?;
    fs::File::open(&history)?.set_modified(SystemTime::UNIX_EPOCH)?;
    let link = store.join("a".repeat(64));
    symlink(&note, &link)?;
    fs::create_dir(store.join("b".repeat(64)))?;
    let hard_link = store.join("c".repeat(64));
    fs::hard_link(&note, &hard_link)?;
    fs::write(store.join("not-a-blob"), "keep")?;

    let preview = sandbox.run(&["gc", "--dry-run", "--days", "0"]);
    let text = String::from_utf8_lossy(&preview.stdout);
    let expected = "keep · Would remove · old checkpoints: 1, unused snapshot blobs: 1 (3 bytes)";
    assert!(text.contains(expected), "{text}");
    assert_eq!(fs::read(&history)?, original);
    assert!(store.join(old["digest"].as_str().unwrap()).exists());
    sandbox.run(&["gc", "--days", "0"]);
    let retained: Vec<Value> = serde_json::from_slice(&fs::read(&history)?)?;
    assert_eq!(retained.len(), 100);
    assert!(!store.join(old["digest"].as_str().unwrap()).exists());
    // Simulate an interrupted sweep: history is already current but a blob remains.
    let orphan = version("unreferenced")?;
    let before = fs::read(&history)?;
    sandbox.run(&["gc"]);
    assert_eq!(fs::read(&history)?, before);
    assert!(!store.join(orphan["digest"].as_str().unwrap()).exists());
    for live in [shared, latest] {
        assert!(store.join(live["digest"].as_str().unwrap()).is_file());
    }
    assert!(link.is_symlink() && store.join("b".repeat(64)).is_dir());
    assert!(hard_link.is_file());
    assert!(store.join("not-a-blob").is_file());
    assert_eq!(fs::read_to_string(note)?, "manual edits");
    assert_eq!(fs::read_to_string(transcript)?, "conversation");
    assert!(fs::read_to_string(session.join("session.json"))?.contains("bookmarked"));
    Ok(())
}

#[test]
fn gc_skips_busy_unreadable_and_linked_stores_without_creating_locks() -> anyhow::Result<()> {
    use std::os::unix::fs::symlink;
    let (sandbox, session, store) = gc_fixture()?;
    let history = store.join("history.json");
    fs::write(&history, "[]")?;
    let blob = store.join("a".repeat(64));
    fs::write(&blob, "pending")?;
    let lock = session.join(".state/session.lock");
    fs::remove_file(&lock)?;
    sandbox.run(&["gc", "--dry-run"]);
    assert!(!lock.exists());
    let guard = fs::File::create(&lock)?;
    guard.lock()?;
    sandbox.run(&["gc"]);
    assert!(blob.exists());
    drop(guard);
    for file in [lock, session.join("session.json")] {
        let link = sandbox.project.join("linked");
        fs::hard_link(file, &link)?;
        sandbox.run(&["gc"]);
        assert!(blob.exists());
        fs::remove_file(link)?;
    }
    fs::remove_file(&history)?;
    sandbox.run(&["gc"]);
    assert!(blob.exists());
    let other = sandbox.project.join("history.json");
    fs::write(&other, "[]")?;
    symlink(&other, &history)?;
    sandbox.run(&["gc"]);
    assert!(blob.exists());
    fs::remove_file(history)?;
    fs::remove_file(blob)?;
    fs::remove_dir(&store)?;
    symlink(&sandbox.project, &store)?;
    let outside = sandbox.project.join("a".repeat(64));
    fs::write(&outside, "not a snapshot")?;
    sandbox.run(&["gc"]);
    assert!(outside.is_file());
    Ok(())
}

#[test]
fn gc_rejects_ambiguous_or_incomplete_history_before_trimming_or_sweeping() -> anyhow::Result<()> {
    let (sandbox, _, store) = gc_fixture()?;
    let history = store.join("history.json");
    let candidate = store.join("a".repeat(64));
    fs::write(&candidate, "pending")?;
    fs::write(store.join("b".repeat(64)), "live")?;
    let check = |original: &str| -> anyhow::Result<()> {
        fs::write(&history, original)?;
        let preview = sandbox.run(&["gc", "--dry-run"]);
        assert!(!String::from_utf8_lossy(&preview.stdout).contains("Would remove"));
        sandbox.run(&["gc"]);
        assert_eq!(fs::read_to_string(&history)?, original);
        assert!(candidate.exists());
        Ok(())
    };
    check("{")?;
    check(r#"[{"root":"/tmp","changes":{},"unknown":true}]"#)?;
    check(r#"[{"root":"/tmp","changes":{"x":{}}}]"#)?;
    check(r#"[{"root":"/tmp","changes":{"x":{"before":{"digest":"bad","mode":420}}}}]"#)?;
    let extra = r#"{"root":"/tmp","changes":{}},"#.repeat(100);
    let turns = |entries: &str| format!(r#"[{extra}{{"root":"/tmp","changes":{{{entries}}}}}]"#);
    let change = |c: &str| json!({"before":{"digest":c.repeat(64),"mode":420}});
    // Deserializing directly into a map would silently discard the first reference.
    check(&turns(&format!(
        r#""x":{},"x":{}"#,
        change("a"),
        change("b")
    )))?;
    check(&turns(&format!(r#""../x":{}"#, change("b"))))?;
    check(&turns(&format!(r#""x":{}"#, change("c"))))?;
    fs::hard_link(&history, sandbox.project.join("linked"))?;
    check(&turns(""))
}

#[test]
fn deletion_requires_an_exclusive_regular_session_lock() {
    use rustix::fs::{CWD, Mode, mkfifoat};
    let s = Sandbox::new();
    let (url, worker) = server(vec![reply("done")]);
    s.configure(&url, json!({}));
    let events = json_lines(&s.run(&["-p", "work", "--json"]));
    worker.join().unwrap();
    let id = events[0]["id"].as_str().unwrap();
    let path = s.home.join("sessions").join(id);
    let lock = path.join(".state/session.lock");
    let refuse = || {
        let out = s.cmd().args(["sessions", "rm", id, "-y"]).output().unwrap();
        assert!(!out.status.success());
        assert!(path.join("transcript.json").is_file());
        assert!(
            s.home
                .join("trace")
                .join(id)
                .join("requests.jsonl")
                .is_file()
        );
    };
    let busy = fs::File::open(&lock).unwrap();
    busy.lock().unwrap();
    refuse();
    drop(busy);
    fs::remove_file(&lock).unwrap();
    let target = s.project.join("must-not-exist");
    std::os::unix::fs::symlink(&target, &lock).unwrap();
    refuse();
    assert!(!target.exists());
    fs::remove_file(&lock).unwrap();
    mkfifoat(CWD, &lock, Mode::RUSR | Mode::WUSR).unwrap();
    let _reader = fs::File::options()
        .read(true)
        .write(true)
        .open(&lock)
        .unwrap();
    refuse();
}

#[test]
fn rejected_encrypted_item_does_not_discard_the_other_reasoning_or_completed_work() {
    let s = Sandbox::new();
    let with_reasoning = |(status, mut response): (u16, Value), payload: &str| {
        response["output"].as_array_mut().unwrap().insert(
            0,
            json!({"type":"reasoning","encrypted_content":payload,"summary":[]}),
        );
        (status, response)
    };
    let reject = (
        400,
        json!({"error":{"code":"invalid_encrypted_content","param":"input[2].encrypted_content"}}),
    );
    let (url, worker) = server(vec![
        with_reasoning(bash("echo ran >> count; printf result"), "rejected"),
        with_reasoning(reply("previous answer"), "valid"),
        reject,
        reply("repaired"),
        reply("next"),
    ]);
    s.configure(&url, json!({}));
    let first = json_lines(&s.run(&["-p", "goal", "--json"]));
    s.run(&["-c", "-p", "follow up"]);
    s.run(&["-c", "-p", "check the result"]);
    let requests = worker.join().unwrap();
    let mut expected = requests[2]["input"].as_array().unwrap().clone();
    assert_eq!(expected.remove(2)["encrypted_content"], "rejected");
    assert!(expected.iter().any(|i| i["encrypted_content"] == "valid"));
    assert!(expected.iter().any(|i| i["type"] == "function_call_output"));
    assert_eq!(requests[3]["input"], json!(expected));
    assert!(requests[3].get("previous_response_id").is_none());
    assert!(!requests[4]["input"].to_string().contains("rejected"));
    assert_eq!(
        fs::read_to_string(s.project.join("count")).unwrap(),
        "ran\n"
    );
    let dir = PathBuf::from(first[0]["path"].as_str().unwrap());
    assert!(
        dir.join("log/outputs")
            .read_dir()
            .unwrap()
            .flatten()
            .filter_map(|e| freehand_core::read_json(&e.path()).ok())
            .any(|archive| archive["items"][1]["encrypted_content"] == "rejected")
    );
}

#[test]
fn repeated_input_rejection_stops_after_one_repair() {
    let s = Sandbox::new();
    let mut response = reply("first");
    response.1["output"].as_array_mut().unwrap().extend(
        ["first", "second"]
            .map(|payload| json!({"type":"reasoning", "encrypted_content":payload, "summary":[]})),
    );
    let reject = (
        400,
        json!({"error":{"code":"invalid_encrypted_content","param":"input[3].encrypted_content"}}),
    );
    let (url, worker) = server(vec![
        response,
        reject.clone(),
        reject,
        reply("next submission"),
    ]);
    s.configure(&url, json!({}));
    s.run(&["-p", "initial"]);
    let failed = s.cmd().args(["-c", "-p", "validate"]).output().unwrap();
    assert!(String::from_utf8_lossy(&failed.stderr).contains("invalid_encrypted_content"));
    assert!(!failed.status.success());
    s.run(&["-c", "-p", "manual follow-up"]);
    let requests = worker.join().unwrap();
    assert_eq!(full_history(&requests[2])[2]["encrypted_content"], "second");
    assert_eq!(full_history(&requests[3])[2]["encrypted_content"], "second");
    assert!(
        requests[3]["input"]
            .to_string()
            .contains("manual follow-up")
    );
}

fn kill_at_marker(s: &Sandbox) -> Output {
    let mut child = s
        .cmd()
        .args(["-p", "original task", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !s.project.join("ready").exists() {
        if Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            panic!("did not reach crash point: {:?}", child.wait_with_output());
        }
        thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn hard_kill_mid_batch_preserves_results_and_bounds_uncertainty() {
    let s = Sandbox::new();
    let mut batch = bash(
        r#"echo first >> counter; printf 'receipt'; printf '%s' '{"items":[{"role":"user","content":"shortened"}]}' > "$FREEHAND_SESSION/transcript.json""#,
    );
    let output = batch.1["output"].as_array_mut().unwrap();
    for (id, command) in [
        ("busy", "echo busy >> counter; touch ready; sleep 4"),
        ("later", "echo later >> counter"),
    ] {
        let mut call = bash(command).1["output"][0].take();
        call["call_id"] = json!(id);
        output.push(call);
    }
    let (url, worker) = server(vec![
        batch,
        (
            400,
            json!({"error":{"code":"invalid_request_error","param":"input[1]","message":"Invalid input item"}}),
        ),
        reply("resumed"),
        reply("again"),
    ]);
    s.configure(&url, json!({}));
    let killed = kill_at_marker(&s);
    let events = json_lines(&killed);
    let id = events[0]["id"].as_str().unwrap();
    let done = json_lines(&s.run(&["-c", "-p", "verify first", "--json"]));
    s.run(&["-c", "-p", "continue"]);
    let requests = worker.join().unwrap();
    assert_eq!(full_history(&requests[1])[0]["content"], "shortened");
    for req in &requests[1..] {
        let items = req["input"].as_array().unwrap();
        let ids = |kind: &str| {
            items
                .iter()
                .filter(|i| i["type"] == kind)
                .map(|i| i["call_id"].as_str().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("function_call"), ["call-1", "busy", "later"]);
        assert_eq!(ids("function_call_output"), ["call-1", "busy", "later"]);
        let outputs: Vec<_> = items.iter().filter_map(|i| i["output"].as_str()).collect();
        assert!(outputs[0].starts_with("receipt\n[exit 0,"));
        assert!(outputs[1].contains("unknown") && outputs[1].contains("verify"));
        assert!(outputs[2].contains("not run"));
        assert!(req["input"].to_string().contains("verify first"));
    }
    assert!(requests[2]["input"].to_string().contains("original task"));
    assert_eq!(done.last().unwrap()["usage"]["tool_calls"], 2);
    let export = s.run(&["sessions", "export", id]);
    let history = String::from_utf8(export.stdout).unwrap();
    assert_eq!(history.matches("receipt\n[exit").count(), 1);
    assert!(history.contains("unknown"));
    assert_eq!(
        fs::read_to_string(s.project.join("counter")).unwrap(),
        "first\nbusy\n"
    );
}

#[test]
fn hard_kill_in_post_hook_keeps_the_completed_result() {
    let s = Sandbox::new();
    let (url, worker) = server(vec![bash("echo ok; exec sh -c 'exit 7'"), reply("resumed")]);
    s.configure(&url, json!({"hooks":{"post_bash":"touch ready; sleep 4"}}));
    kill_at_marker(&s);
    s.run(&["-c", "-p", "go on"]);
    let req = worker.join().unwrap();
    assert!(req[1]["input"].as_array().unwrap().iter().any(|i| {
        i["call_id"] == "call-1"
            && i["output"]
                .as_str()
                .is_some_and(|s| s.starts_with("ok\n[exit 7,"))
    }));
}

#[test]
fn hard_kill_stops_the_active_shell_group() {
    use rustix::{
        event::{PollFd, PollFlags, poll},
        process::{Pid, PidfdFlags, pidfd_open},
    };
    let s = Sandbox::new();
    let (url, worker) = server(vec![bash(
        "trap '' TERM; sleep 5 & echo $! > pid; touch ready; wait",
    )]);
    s.configure(&url, json!({}));
    kill_at_marker(&s);
    worker.join().unwrap();
    let pid = fs::read_to_string(s.project.join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    match pidfd_open(Pid::from_raw(pid).unwrap(), PidfdFlags::empty()) {
        Ok(fd) => {
            let mut fds = [PollFd::new(&fd, PollFlags::IN)];
            assert_eq!(
                poll(&mut fds, Some(&Duration::from_secs(2).try_into().unwrap())).unwrap(),
                1,
                "nested sleep outlived Freehand"
            );
        }
        Err(e) => assert_eq!(e, rustix::io::Errno::SRCH),
    }
}

#[test]
fn interrupt_long_running_bash_then_resume() {
    let sandbox = Sandbox::new();
    let (url, worker) = server(vec![
        bash("echo started > marker; sleep 10"),
        reply("resumed"),
    ]);
    sandbox.configure(&url, json!({}));
    let mut child = sandbox
        .cmd()
        .args(["-p", "long task", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let now = Instant::now();
    while !sandbox.project.join("marker").exists() {
        assert!(now.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(10));
    }
    let busy = sandbox
        .cmd()
        .args(["-c", "-p", "concurrent"])
        .output()
        .unwrap();
    assert_eq!(busy.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&busy.stderr).contains("Session busy"));
    assert!(
        Command::new("kill")
            .arg("-INT")
            .arg(child.id().to_string())
            .status()
            .unwrap()
            .success()
    );
    let stop = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if stop.elapsed() > Duration::from_secs(4) {
            child.kill().unwrap();
            panic!("Bash ignored interrupt");
        }
        thread::sleep(Duration::from_millis(10));
    }
    let result = child.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(130));
    assert_eq!(json_lines(&result).last().unwrap()["status"], "interrupted");
    assert_eq!(sandbox.run(&["-c", "-p", "go on"]).stdout, b"resumed\n");
    let requests = worker.join().unwrap();
    assert!(
        requests[1]["input"]
            .to_string()
            .contains("command cancelled")
    );
}

#[test]
fn compaction_uses_a_tool_free_request_and_archives_history() {
    let sandbox = Sandbox::new();
    let (url, worker) = server(vec![
        reply("first answer"),
        reply("concise checkpoint"),
        reply("continued"),
    ]);
    sandbox.configure(
        &url,
        json!({"compaction":{"enabled":true,"threshold_tokens":1,"keep_recent_tokens":0}}),
    );
    sandbox.run(&["-p", "remember this"]);
    let events = json_lines(&sandbox.run(&["-c", "-p", "keep going", "--json"]));
    let requests = worker.join().unwrap();
    assert!(
        requests
            .iter()
            .all(|r| r.get("previous_response_id").is_none())
    );
    assert_eq!(requests[1]["tools"], json!([]));
    assert!(!requests[1]["instructions"].as_str().unwrap().is_empty());
    assert_ne!(requests[1]["input"][0], requests[0]["input"][0]);
    assert_eq!(requests[2]["input"][0], requests[0]["input"][0]);
    assert!(requests[1]["input"].to_string().contains("remember this"));
    assert!(requests[2]["input"].to_string().contains("<summary>"));
    assert!(requests[2]["input"].to_string().contains("keep going"));
    let archived = events.iter().find(|e| e["type"] == "compaction").unwrap();
    let archive = fs::read_to_string(archived["archive"].as_str().unwrap()).unwrap();
    assert!(archive.contains("first answer"));
    assert_eq!(events.last().unwrap()["usage"]["model_calls"], 3);

    // A fork must own its pre-summary rewind points, not reference the source.
    let home = freehand_core::Home(sandbox.home.clone());
    let id = events[0]["id"].as_str().unwrap();
    let session = freehand_core::Session::open(&home, id).unwrap();
    let mut fork = session.fork().unwrap();
    home.trash(id).unwrap();
    fork.rewind(2, true, None).unwrap();
    let reopened = freehand_core::Session::open(&home, &fork.id).unwrap();
    let restored = json!(reopened.items).to_string();
    assert!(restored.contains("first answer") && !restored.contains("<summary>"));
    assert!(!reopened.export(false).contains("keep going"));
    assert_eq!(
        reopened.meter.model_calls, 3,
        "rewind must not refund usage"
    );
}

#[test]
fn model_can_attach_a_local_image_then_remove_the_original() {
    let sandbox = Sandbox::new();
    let png = sandbox::png();
    fs::write(sandbox.project.join("local.png"), &png).unwrap();
    fs::write(sandbox.project.join("partial.png"), &png[..png.len() - 12]).unwrap();
    let mut damaged = png;
    damaged[48] ^= 1;
    fs::write(sandbox.project.join("damaged.png"), damaged).unwrap();
    let (url, worker) = server(vec![
        bash("printf discarded-output"),
        bash(
            r#"echo '[{"role":"user","content":[{"type":"input_image","image_url":"local.png"},{"type":"input_image","image_url":"partial.png"},{"type":"input_image","image_url":"damaged.png"}]}]' > "$FREEHAND_SESSION/transcript.json""#,
        ),
        bash(r#"rm local.png; echo replaced > "$FREEHAND_SESSION"/image-blobs/*"#),
        (0, json!([])),
        reply("inspected"),
    ]);
    sandbox.configure(&url, json!({"stream_max_retries": 1}));
    let events = json_lines(&sandbox.run(&["-p", "inspect local.png", "--json"]));
    let requests = worker.join().unwrap();
    // Prune after a successful delta. Start a new chain, then resume deltas
    // from that response. Reconnecting must not bring back pruned results.
    assert_eq!(requests[1]["previous_response_id"], "resp_1");
    assert!(
        requests[1]["input"]
            .to_string()
            .contains("discarded-output")
    );
    assert!(requests[2].get("previous_response_id").is_none());
    for frame in &requests[2..] {
        assert!(!frame["input"].to_string().contains("discarded-output"));
    }
    let content = &full_history(&requests[2])[0]["content"];
    let url = &content[0]["image_url"];
    assert!(url.as_str().unwrap().starts_with("data:image/png;base64,"));
    for i in [1, 2] {
        let part = &content[i];
        assert_eq!(part["type"], "input_text");
        assert!(part["text"].as_str().unwrap().contains("image not sent"));
    }
    assert_eq!(requests[3]["previous_response_id"], "resp_3");
    // An existing prefix needs no local file. A new socket must check the blob again.
    assert!(!requests[3]["input"].to_string().contains("data:image/png"));
    assert!(requests[4].get("previous_response_id").is_none());
    assert!(
        full_history(&requests[4])[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("image not sent")
    );
    let session = PathBuf::from(events[0]["path"].as_str().unwrap());
    let transcript = fs::read_to_string(session.join("transcript.json")).unwrap();
    assert_eq!(session.join("image-blobs").read_dir().unwrap().count(), 1);
    assert!(transcript.contains("freehand-image:"));
    assert!(!transcript.contains("data:image/png"));
}

#[test]
fn keys_and_gateway_flags_cannot_bypass_chatgpt_login() {
    let s = Sandbox::new();
    let out = s
        .cmd()
        .env("OPENAI_API_KEY", "unused")
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("freehand login"));
    for argv in [
        ["--api-base", "http://localhost"],
        ["--provider", "anthropic"],
        ["--api-key-env", "MY_KEY"],
        ["login", "openai"],
        ["logout", "anthropic"],
    ] {
        let out = s.cmd().args(argv).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
    }
    assert!(!s.home.join("auth.json").exists());
}

#[test]
fn tool_results_only_cross_the_wire_once_and_trace_matches() {
    let s = Sandbox::new();
    let (url, worker) = server(vec![
        bash("printf result-one"),
        bash("printf result-two"),
        reply("done"),
    ]);
    s.configure(&url, json!({}));
    let events = json_lines(&s.run(&["-p", "first task", "--json"]));
    let requests = worker.join().unwrap();
    let id = events[0]["id"].as_str().unwrap();
    let full = s.run(&["trace", id, "--request", "1"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&full.stdout).unwrap(),
        requests[0]
    );
    let saved = freehand_core::read_json(&s.home.join("sessions").join(id).join("transcript.json"))
        .unwrap();
    assert!(
        !saved["items"]
            .as_array()
            .unwrap()
            .contains(&requests[0]["input"][0])
    );
    for (i, expected) in [(1, "result-one"), (2, "result-two")] {
        assert_eq!(requests[i]["previous_response_id"], format!("resp_{i}"));
        let items = requests[i]["input"].as_array().unwrap();
        let outputs: Vec<_> = items
            .iter()
            .filter(|v| v["type"] == "function_call_output")
            .map(|v| v["output"].as_str().unwrap().lines().next().unwrap())
            .collect();
        assert_eq!(outputs, [expected]);
        assert!(!requests[i]["input"].to_string().contains("first task"));
        let recorded = s.run(&["trace", id, "--request", &(i + 1).to_string()]);
        assert_eq!(
            serde_json::from_slice::<Value>(&recorded.stdout).unwrap(),
            requests[i]
        );
    }
}

#[test]
fn lost_socket_or_evicted_id_resends_context_without_reexecuting_bash() {
    for failure in [
        (0, json!([])),
        (
            0,
            json!([
                {"type":"response.output_text.delta", "delta":"discard this"},
                {"type":"response.output_item.done", "output_index":0,
                 "item":bash("echo unfinished >> counter").1["output"][0]}
            ]),
        ),
        (400, json!({"error":{"code":"previous_response_not_found"}})),
    ] {
        let s = Sandbox::new();
        let partial = failure
            .1
            .as_array()
            .is_some_and(|events| !events.is_empty());
        let (url, worker) = server(vec![
            bash("echo run >> counter; printf tool-result"),
            failure,
            bash("printf after-recovery"),
            reply("done"),
        ]);
        s.configure(&url, json!({"stream_max_retries":1}));
        let output = s
            .cmd()
            .args(["-p", "first task", "--json"])
            .output()
            .unwrap();
        let events = json_lines(&output);
        assert_eq!(events.last().unwrap()["summary"], "done");
        assert!(output.status.success());
        assert_eq!(events.last().unwrap()["usage"]["tool_calls"], 2);
        if partial {
            let i = events
                .iter()
                .position(|e| e["delta"] == "discard this")
                .unwrap();
            assert_eq!(events[i + 1]["type"], "reconnect");
            assert_eq!(events[i + 1]["attempt"], 1);
            assert_eq!(events[i + 2]["type"], "reconnected");
            let path = s.home.join("trace").join(events[0]["id"].as_str().unwrap());
            let log = fs::read_to_string(path.join("requests.jsonl")).unwrap();
            let replies: Vec<_> = log
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|row| row["kind"] == "response")
                .collect();
            let interrupted = &replies[1];
            assert!(
                interrupted["error_type"]
                    .as_str()
                    .unwrap()
                    .contains("socket closed")
            );
            assert!(interrupted["first_event_ms"].is_number());
            assert!(interrupted["last_event_ms"].is_number());
            assert!(interrupted["connect_ms"].is_null());
            assert!(replies[2]["connect_ms"].is_number());
            assert!(!log.contains("fixture-access"));
        }
        let requests = worker.join().unwrap();
        assert_eq!(requests[1]["previous_response_id"], "resp_1");
        assert!(requests[2].get("previous_response_id").is_none());
        let prefix = &requests[0]["input"][0];
        assert_eq!(prefix["role"], "developer");
        for (i, frame) in requests.iter().enumerate() {
            assert_eq!(frame["instructions"], "");
            let copies = frame["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|v| *v == prefix)
                .count();
            assert_eq!(copies, usize::from(i == 0 || i == 2));
        }
        assert!(requests[2]["input"].to_string().contains("first task"));
        assert!(requests[2]["input"].to_string().contains("tool-result"));
        assert!(!requests[2]["input"].to_string().contains("discard this"));
        assert_eq!(requests[3]["previous_response_id"], "resp_3");
        let tail = requests[3]["input"].to_string();
        assert!(tail.contains("after-recovery") && !tail.contains("first task"));
        assert_eq!(
            fs::read_to_string(s.project.join("counter")).unwrap(),
            "run\n"
        );
    }
}

#[tokio::test]
async fn interrupt_while_offline_does_not_commit_the_failed_stream() {
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        time::timeout,
    };
    let s = Sandbox::new();
    // The fixture goes offline after sending a partial answer.
    let (url, worker) = server(vec![(
        0,
        json!([{"type":"response.output_text.delta", "delta":"abandoned"}]),
    )]);
    s.configure(&url, json!({"stream_max_retries":1}));
    let mut child = tokio::process::Command::from(s.cmd())
        .args(["-p", "work", "--json"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut session = PathBuf::new();
    timeout(Duration::from_secs(4), async {
        loop {
            let line = lines
                .next_line()
                .await
                .unwrap()
                .expect("stopped before offline wait");
            let event: Value = serde_json::from_str(&line).unwrap();
            if event["type"] == "session" {
                session = event["path"].as_str().unwrap().into();
            }
            if event["type"] == "reconnect" && event["attempt"] == 2 {
                assert!(event["wait_ms"].as_u64().unwrap() > 0);
                break;
            }
        }
    })
    .await
    .unwrap();
    worker.join().unwrap();
    assert!(
        Command::new("kill")
            .arg("-INT")
            .arg(child.id().unwrap().to_string())
            .status()
            .unwrap()
            .success()
    );
    let status = timeout(Duration::from_secs(2), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.code(), Some(130));
    let transcript = fs::read_to_string(session.join("transcript.json")).unwrap();
    assert!(transcript.contains("work") && !transcript.contains("abandoned"));
}

#[tokio::test]
async fn offline_wait_respects_opt_out_and_budget() {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap(); // Reserved, not listening.
    let url = format!("http://{}", socket.local_addr().unwrap());
    for (options, expired) in [
        (json!({"unbounded_connection_retries":false}), false),
        (json!({"retry_budget_s":1}), false),
        (
            json!({"request_max_retries":1, "unbounded_connection_retries":false}),
            true,
        ),
    ] {
        let s = Sandbox::new();
        s.configure(&url, options);
        if expired {
            let path = s.home.join("auth.json");
            let mut auth = freehand_core::read_json(&path).unwrap();
            auth["accounts"]["fixture"]["expires_at"] = json!(0);
            fs::write(path, auth.to_string()).unwrap();
        }
        let mut command = tokio::process::Command::from(s.cmd());
        command.args(["-p", "work", "--json"]).kill_on_drop(true);
        let out = tokio::time::timeout(Duration::from_secs(2), command.output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let events = json_lines(&out);
        let waits = events.iter().filter(|e| e["type"] == "reconnect").count();
        assert_eq!(waits, usize::from(expired));
        let expected = if expired {
            "token endpoint"
        } else {
            let trace = s.run(&["trace", events[0]["id"].as_str().unwrap()]);
            let summary = String::from_utf8(trace.stdout).unwrap();
            assert!(summary.contains("WebSocket unavailable") && summary.contains("ms"));
            "WebSocket unavailable"
        };
        assert!(
            events.last().unwrap()["summary"]
                .as_str()
                .unwrap()
                .contains(expected)
        );
    }
}

#[test]
fn invalid_image_repair_is_selective_durable_and_restarts_the_chain() {
    let s = Sandbox::new();
    let (url, worker) = server(vec![
        bash(
            r#"echo '[{"role":"user","content":[{"type":"input_text","text":"keep the caption"},{"type":"input_image","image_url":"https://example.org/a.png"},{"type":"input_image","image_url":"https://example.org/b.png"}]}]' > "$FREEHAND_SESSION/transcript.json"; printf preserved"#,
        ),
        (
            0,
            json!([{"type":"response.failed","response":{"error":{"code":"invalid_image_format","param":"input[1].content[2].image_url","message":"Invalid image"}}}]),
        ),
        bash("printf checked"),
        reply("fixed"),
        (
            0,
            json!([{"type":"response.failed","response":{"error":{"code":"server_error","message":"Could not process image"}}}]),
        ),
        (422, json!({"error":{"message":"Invalid image data"}})),
        reply("resumed"),
    ]);
    s.configure(&url, json!({}));
    let events = json_lines(&s.run(&["-p", "inspect", "--json"]));
    let failed = s.cmd().args(["-c", "-p", "transient"]).output().unwrap();
    assert!(!failed.status.success());
    s.run(&["-c", "-p", "try again"]);
    let req = worker.join().unwrap();
    let original = full_history(&req[1]);
    let repaired = full_history(&req[2]);
    assert_eq!(original[0]["content"][2]["type"], "input_image");
    let parts = &repaired[0]["content"];
    assert_eq!(parts[0]["text"], "keep the caption");
    assert_eq!(parts[1]["image_url"], "https://example.org/a.png");
    assert_eq!(parts[2]["type"], "input_text");
    assert!(parts[2]["text"].as_str().unwrap().contains("rejected"));
    assert_eq!(&repaired[1..3], &original[1..3]);
    assert_eq!(req[3]["previous_response_id"], "resp_3");
    for frame in &req[4..6] {
        assert_eq!(full_history(frame)[0]["content"], *parts);
    }
    assert_eq!(full_history(&req[6])[0]["content"][1]["type"], "input_text");
    assert!(req[6]["input"].to_string().contains("try again"));
    s.run(&["trace", events[0]["id"].as_str().unwrap(), "--verify"]);
}

#[test]
fn successful_transformations_remove_only_old_reasoning_on_resume() {
    let s = Sandbox::new();
    let mut first = reply("before");
    let mut second = reply("after");
    for (id, payload) in [("keep", "unrelated"), ("old", "stale"), ("old", "fresh")] {
        let response = if payload == "fresh" {
            &mut second
        } else {
            &mut first
        };
        response.1["output"].as_array_mut().unwrap().insert(
            0,
            json!({"type":"reasoning","id":id,"encrypted_content":payload,"summary":[]}),
        );
    }
    second.1["input_transformations"] = json!([
        {"type":"reasoning","id":"old","action":"removed"},
        {"type":"reasoning","id":"keep","action":"changed"},
        {"type":"message","id":"keep","action":"removed"}
    ]);
    let (url, worker) = server(vec![first, second, reply("done")]);
    s.configure(&url, json!({}));
    s.run(&["-p", "one"]);
    s.run(&["-c", "-p", "two"]);
    s.run(&["-c", "-p", "three"]);
    let requests = worker.join().unwrap();
    let payloads: Vec<_> = requests[2]["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["encrypted_content"].as_str())
        .collect();
    assert_eq!(payloads, ["unrelated", "fresh"]);
}

#[test]
fn image_append_preserves_the_reasoning_and_tool_prefix() {
    let s = Sandbox::new();
    let mut inspect = bash(
        r#"file="$FREEHAND_SESSION/transcript.json"; data=$(<"$file"); printf '%s,%s]}' "${data%]*}" '{"role":"user","content":[{"type":"input_text","text":"view"},{"type":"input_image","image_url":"https://example.org/chart.png"}]}' > "$file""#,
    );
    inspect.1["output"].as_array_mut().unwrap().insert(
        0,
        json!({"type":"reasoning","id":"r","encrypted_content":"prefix","summary":[]}),
    );
    let (url, worker) = server(vec![inspect, reply("ok")]);
    s.configure(&url, json!({}));
    s.run(&["-p", "inspect"]);
    let requests = worker.join().unwrap();
    // Continuation starts at the tool result. A replay must keep the original prefix.
    let tail = if requests[1].get("previous_response_id").is_some() {
        requests[1]["input"].as_array().unwrap().as_slice()
    } else {
        let input = full_history(&requests[1]);
        assert_eq!(input[1]["encrypted_content"], "prefix");
        assert_eq!(input[2]["type"], "function_call");
        &input[3..]
    };
    assert_eq!(tail[0]["type"], "function_call_output");
    assert_eq!(tail[1]["content"][1]["type"], "input_image");
}

#[test]
fn bookmark_listing_and_message_search_are_scoped_to_the_exact_directory() {
    let s = Sandbox::new();
    let nested = s.project.join("nested");
    fs::create_dir(&nested).unwrap();
    for (id, cwd, note) in [
        ("local", &s.project, Some("Pick up here")),
        ("legacy", &s.project, None),
        ("other", &nested, Some("Another project")),
    ] {
        let path = s.home.join("sessions").join(id);
        fs::create_dir_all(&path).unwrap();
        let mut data = json!({"cwd": cwd, "title": id});
        if let Some(note) = note {
            data["bookmarked"] = json!(true);
            data["bookmark_note"] = json!(note);
        }
        fs::write(path.join("session.json"), data.to_string()).unwrap();
        let history = [
            json!({"type":"tool", "command":"ls", "description":"list", "result":"tool only"}),
            json!({"type":"user", "text":"use [v2]"}),
            json!({"type":"assistant", "text":"reply about [v2]"}),
        ];
        fs::write(
            path.join("messages.jsonl"),
            history.map(|r| r.to_string()).join("\n"),
        )
        .unwrap();
    }
    let run = |args: &[&str]| String::from_utf8(s.run(args).stdout).unwrap();
    let local = run(&["sessions", "--bookmarked"]);
    assert!(local.contains("★ local") && local.contains("Pick up here"));
    assert!(!local.contains("other") && !local.contains("legacy"));
    let global = run(&["sessions", "--bookmarked", "--all"]);
    assert!(global.contains("local") && global.contains("Another project"));
    assert!(!global.contains("legacy"));
    let hits = run(&["search", "[V2]"]);
    assert!(hits.contains("local") && hits.contains("legacy") && !hits.contains("other"));
    assert_eq!(hits.matches("use [v2]").count(), 2);
    assert!(!hits.contains("reply"));
    for query in ["tool only", "Pick up here"] {
        assert!(run(&["search", query]).contains("No matching messages"));
    }
    let nested_hits = s
        .cmd()
        .current_dir(nested)
        .args(["search", "reply"])
        .output()
        .unwrap();
    assert!(nested_hits.status.success());
    let nested_hits = String::from_utf8(nested_hits.stdout).unwrap();
    assert!(nested_hits.contains("other") && !nested_hits.contains("local"));
}

#[test]
fn search_recovers_missing_logs_but_never_replaces_a_present_log() {
    let s = Sandbox::new();
    let (url, worker) = server(vec![reply("Saved answer")]);
    s.configure(&url, json!({}));
    s.run(&["-p", "Original request"]);
    worker.join().unwrap();
    let path = fs::read_dir(s.home.join("sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let log = path.join("messages.jsonl");
    let transcript = path.join("transcript.json");
    let good = path.join(".state/transcript.last_good.json");
    let search = |query: &str| String::from_utf8(s.run(&["search", query]).stdout).unwrap();
    fs::remove_file(&log).unwrap();
    assert!(search("saved ANSWER").contains("Saved answer"));
    fs::copy(&transcript, &good).unwrap();
    let edit = r#"[{"role":"user","content":"unvalidated edit"}]"#;
    fs::write(&transcript, edit).unwrap();
    assert!(search("original request").contains("Original request"));
    assert!(search("unvalidated").contains("No matching messages"));
    assert!(!log.exists());
    assert_eq!(fs::read_to_string(&transcript).unwrap(), edit);

    fs::write(&log, "").unwrap();
    assert!(search("original request").contains("No matching messages"));
    let text = format!("{} match here", "İ".repeat(40));
    let line = json!({"type":"assistant", "text":text}).to_string();
    fs::write(&log, &line).unwrap();
    assert!(search("MATCH").contains("match here"));
    for tail in ["{", "{}", r#"{"type":"user"}"#] {
        fs::write(&log, format!("{line}\n{tail}\n")).unwrap();
        assert!(search("match here").contains("No matching messages"));
    }
}

#[test]
fn sessions_use_last_input_for_order_and_display_but_stats_use_update_time() {
    let s = Sandbox::new();
    let now = std::time::SystemTime::now();
    let hour = Duration::from_secs(3600);
    // Status updates put the oldest question first by metadata time. The
    // middle chat predates per-prompt timestamps and only has a log time.
    for (id, asked, updated) in [("old", 72, 0), ("legacy", 48, 1), ("new", 24, 2)] {
        let path = s.home.join("sessions").join(id);
        fs::create_dir_all(path.join(".state")).unwrap();
        let info = json!({"cwd":s.project,"title":"Report", "bookmarked":true});
        fs::write(path.join("session.json"), info.to_string()).unwrap();
        let msg = path.join("messages.jsonl");
        fs::write(&msg, "{\"type\":\"user\",\"text\":\"report\"}\n").unwrap();
        let stamp = now - hour * asked;
        let mut point = json!({"history":0, "items":0, "context":0});
        if id == "legacy" {
            fs::File::open(&msg).unwrap().set_modified(stamp).unwrap();
        } else {
            point["asked"] = json!(
                stamp
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs_f64()
            );
        }
        let meta = path.join(".state/meta.json");
        fs::write(
            &meta,
            json!({"turn":1, "model_calls":1, "rewind":[point]}).to_string(),
        )
        .unwrap();
        fs::File::open(meta)
            .unwrap()
            .set_modified(now - hour * updated)
            .unwrap();
    }
    let run = |args: &[&str]| String::from_utf8(s.run(args).stdout).unwrap();
    for args in [
        &["sessions"][..],
        &["sessions", "--bookmarked"],
        &["search", "report"],
    ] {
        let out = run(args);
        assert!(
            out.starts_with("new  ") && out.find("legacy").unwrap() < out.find("old").unwrap(),
            "{out}"
        );
        if args[0] == "sessions" {
            let date = chrono::DateTime::<chrono::Local>::from(now - hour * 24);
            assert!(
                out.starts_with(&format!("new  {}", date.format("%Y-%m-%d %H:%M"))),
                "{out}"
            );
        }
    }
    let stats = run(&["stats", "--days", "0.5"]);
    assert!(stats.contains("3 calls"), "{stats}");
}
