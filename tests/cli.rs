//! Exercise the actual binary. All endpoints and user files are local to each test.
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output, Stdio},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tempfile::TempDir;

struct Sandbox {
    dir: TempDir,
    project: PathBuf,
    home: PathBuf,
}
impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let home = dir.path().join("home");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&home).unwrap();
        Self { dir, project, home }
    }
    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand"));
        cmd.env_clear()
            .env("HOME", self.dir.path())
            .env("FREEHAND_HOME", &self.home)
            .env("PATH", env::var_os("PATH").unwrap())
            .current_dir(&self.project);
        cmd
    }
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
        options["api_base"] = json!(base);
        options["model"] = json!("test-model");
        options["request_max_retries"] = json!(0);
        options["stream_max_retries"] = json!(0);
        fs::write(self.home.join("config.json"), options.to_string()).unwrap();
    }
}

fn server(replies: Vec<(u16, Value)>) -> (String, JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let worker = thread::spawn(move || {
        let mut requests = vec![];
        for (status, body) in replies {
            let start = Instant::now();
            let (mut stream, _) = loop {
                if let Ok(pair) = listener.accept() {
                    break pair;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "no request for {body}"
                );
                thread::sleep(Duration::from_millis(5));
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
            }
            assert!(headers.starts_with("POST /v1/responses "));
            assert!(!headers.to_lowercase().contains("authorization:"));
            let len: usize = headers
                .to_lowercase()
                .lines()
                .find_map(|s| s.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            let mut data = vec![0; len];
            reader.read_exact(&mut data).unwrap();
            requests.push(serde_json::from_slice(&data).unwrap());
            let data = body.to_string();
            write!(stream,"HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",data.len()).unwrap();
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
    assert_eq!(done["usage"]["model_calls"], 2);
    assert_eq!(done["usage"]["cached_tokens"], 33);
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
    assert_eq!(req[0]["tools"][0]["name"], "bash");
    assert!(
        req[0]["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("project instructions")
    );
    assert_eq!(req[1]["input"][0]["content"], "edited");
    assert_eq!(req[1]["input"][1]["call_id"], "call-1");
    assert!(
        req[1]["input"][2]["output"]
            .as_str()
            .unwrap()
            .starts_with("alpha\n[exit 0,")
    );
    assert!(req[1]["input"].to_string().contains("[harness] turn 1"));
    assert!(req[2]["input"].to_string().contains("next request"));
    assert!(!req[3]["input"].to_string().contains("local-canary"));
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
fn failing_http_is_not_an_answer() {
    let sandbox = Sandbox::new();
    let (url, worker) = server(vec![(401, json!({"error":{"message":"no access"}}))]);
    sandbox.configure(&url, json!({}));
    let output = sandbox.cmd().args(["-p", "hello"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("401"));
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
            r#"echo '[{"role":"user","content":"edited bad message"}]' > "$FREEHAND_SESSION/transcript.json""#,
        ),
        (
            422,
            json!({"error":{"message":"input[0].content: invalid type"}}),
        ),
        reply("recovered"),
    ]);
    sandbox.configure(&url, json!({}));
    let output = sandbox.run(&["-p", "original message", "--json"]);
    let events = json_lines(&output);
    assert_eq!(events.last().unwrap()["summary"], "recovered");
    let req = worker.join().unwrap();
    assert!(req[1]["input"].to_string().contains("edited bad message"));
    assert!(!req[2]["input"].to_string().contains("edited bad message"));
    assert!(req[2]["input"].to_string().contains("original message"));
    let id = events[0]["id"].as_str().unwrap();
    sandbox.run(&["trace", id, "--verify"]);
    let recorded = sandbox.run(&["trace", id, "--request", "2"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&recorded.stdout).unwrap(),
        req[1]
    );
    sandbox.run(&["sessions", "rm", id, "-y"]);
    assert!(!sandbox.home.join("sessions").join(id).exists());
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
    assert_eq!(requests[1]["tools"], json!([]));
    assert!(requests[1]["input"].to_string().contains("remember this"));
    assert!(requests[2]["input"].to_string().contains("<summary>"));
    assert!(requests[2]["input"].to_string().contains("keep going"));
    let archived = events.iter().find(|e| e["type"] == "compaction").unwrap();
    let archive = fs::read_to_string(archived["archive"].as_str().unwrap()).unwrap();
    assert!(archive.contains("first answer"));
    assert_eq!(events.last().unwrap()["usage"]["model_calls"], 3);
}

#[test]
fn model_can_attach_a_local_image_then_remove_the_original() {
    let sandbox = Sandbox::new();
    let (url, worker) = server(vec![
        bash(
            r#"printf '\211PNG\r\n\032\n' > local.png; echo '[{"role":"user","content":[{"type":"input_image","image_url":"local.png"}]}]' > "$FREEHAND_SESSION/transcript.json""#,
        ),
        bash("rm local.png"),
        reply("inspected"),
    ]);
    sandbox.configure(&url, json!({}));
    let events = json_lines(&sandbox.run(&["-p", "inspect local.png", "--json"]));
    let requests = worker.join().unwrap();
    let url = &requests[1]["input"][0]["content"][0]["image_url"];
    assert!(url.as_str().unwrap().starts_with("data:image/png;base64,"));
    assert_eq!(url, &requests[2]["input"][0]["content"][0]["image_url"]);
    let session = PathBuf::from(events[0]["path"].as_str().unwrap());
    let transcript = fs::read_to_string(session.join("transcript.json")).unwrap();
    assert!(transcript.contains("freehand-image:"));
    assert!(!transcript.contains("data:image/png"));
}

#[test]
fn saving_a_key_preserves_an_existing_custom_endpoint_and_hides_the_value() {
    let sandbox = Sandbox::new();
    let settings = json!({"api_base":"http://localhost:9999/v1","model":"mine"});
    let config = sandbox.home.join("config.json");
    fs::write(&config, settings.to_string()).unwrap();
    let mut child = sandbox
        .cmd()
        .args(["login", "openai"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let fake = "test-only-canary";
    child
        .stdin
        .take()
        .unwrap()
        .write_all(fake.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stdout).contains(fake));
    assert!(!String::from_utf8_lossy(&out.stderr).contains(fake));
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(config).unwrap()).unwrap(),
        settings
    );
    let status = sandbox.run(&["status"]);
    assert!(!String::from_utf8_lossy(&status.stdout).contains(fake));
    assert_eq!(
        fs::metadata(sandbox.home.join("auth.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    sandbox.run(&["logout", "openai"]);
    assert!(
        !sandbox
            .cmd()
            .arg("status")
            .output()
            .unwrap()
            .status
            .success()
    );
}
