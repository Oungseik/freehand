//! End-to-end checks with a real terminal and a loopback ChatGPT issuer.
#![cfg(target_os = "linux")]
#![feature(process_setsid)]

#[path = "smoke/issuer.rs"]
mod issuer;
#[path = "smoke/responses.rs"]
mod responses;
#[path = "support/sandbox.rs"]
mod sandbox;
#[path = "smoke/terminal.rs"]
mod terminal;

use anyhow::Result;
use freehand_core::read_json;
use issuer::{Issuer, assert_no_secrets};
use responses::Responses;
use sandbox::{Sandbox, full_history};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};
use tokio::{
    process::{Child, Command},
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(10);

fn command(sandbox: &Sandbox) -> Command {
    let mut cmd = Command::from(sandbox.cmd());
    cmd.kill_on_drop(true);
    cmd
}

#[tokio::test]
async fn terminal_trust_skills_and_editor() -> Result<()> {
    for (answer, trust, description) in [
        ("y", "trusted", "Project review"),
        ("n", "untrusted", "Personal review"),
    ] {
        let sandbox = Sandbox::new();
        fs::write(sandbox.project.join("AGENTS.md"), "Offline terminal test\n")?;
        for (base, label) in [
            (sandbox.dir.path(), "Personal review"),
            (sandbox.project.as_path(), "Project review"),
        ] {
            let skill = base.join(".agents/skills/review-sample");
            fs::create_dir_all(&skill)?;
            fs::write(
                skill.join("SKILL.md"),
                format!("---\nname: review-sample\ndescription: {label}\n---\n"),
            )?;
        }

        // Leave the editor running while we inspect the terminal handed to it.
        let mut cmd = command(&sandbox);
        cmd.env(
            "EDITOR",
            r#"bash -c '
            IFS= read -r -d "" draft < "$1"
            [[ "$draft" == "first
second" ]] || exit 1
            echo editing-draft
            IFS= read -r replacement
            printf %s "$replacement" > "$1"
        ' editor"#,
        );
        let mut tty = terminal::Terminal::start(cmd, 90, 26)?;
        tty.expect(&["Trust this folder?", "No sandbox"])?;
        tty.send(answer)?;
        tty.expect(&["Ask anything"])?;
        tty.resize(38, 12)?;
        tty.expect(&["Freehand", "Ask anything"])?;
        tty.send("\x1b[200~first\nsecond\x1b[201~\x07")?;
        tty.expect_editor()?;
        tty.send("editor-ready\n")?;
        tty.expect(&["editor-ready"])?;
        tty.send("\x03")?;
        tty.expect(&["Ask anything"])?;
        tty.resize(90, 70)?;
        tty.expect(&["Freehand", "/ commands"])?;
        tty.send("/")?;
        tty.expect(&["Commands"])?;
        tty.send("help\r")?;
        tty.expect(&["/quit"])?;
        tty.send("/skills\r")?;
        tty.expect(&[description])?;
        tty.quit().await?;

        let config = read_json(&sandbox.home.join("config.json"))?;
        assert_eq!(config["projects"][sandbox.project.to_str().unwrap()], trust);
    }
    Ok(())
}

#[tokio::test]
async fn terminal_exits_when_the_pty_closes() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut tty = terminal::Terminal::start(command(&sandbox), 80, 24)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    tty.send("!printf '%s%s' hello world\r")?;
    tty.expect(&["helloworld", "Ask anything"])?;
    tty.hang_up().await
}

#[tokio::test]
async fn terminal_scrolls_with_pages_and_wheel() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut tty = terminal::Terminal::start(command(&sandbox), 80, 24)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    tty.send("!!printf 'row-%02d\\n' {1..40}\r")?;
    tty.expect(&["row-40", "Ask anything"])?;
    tty.send("\x1b[5~")?; // Page Up
    tty.expect(&["row-10", "Jump to latest"])?;
    tty.send("\x1b[6~")?; // Page Down
    tty.expect(&["row-40"])?;

    // SGR mouse reports for wheel up and down over the conversation.
    tty.send("draft\x1b[<64;20;5M")?;
    tty.expect(&["row-22", "Jump to latest", "draft"])?;
    tty.send("\x1b[<65;20;5M")?;
    tty.expect(&["row-40", "draft"])?;
    tty.send("\x03")?;
    tty.expect(&["Ask anything"])?;
    tty.quit().await
}

async fn finish(child: Child, success: bool) -> Result<(String, String)> {
    let output = timeout(WAIT, child.wait_with_output()).await??;
    assert_no_secrets(&output.stdout);
    assert_no_secrets(&output.stderr);
    let err = String::from_utf8(output.stderr)?;
    assert_eq!(output.status.success(), success, "{err}");
    Ok((String::from_utf8(output.stdout)?, err))
}

#[tokio::test]
async fn rejects_invalid_id_tokens() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    for fault in ["nonce", "iss", "aud", "exp", "signature"] {
        issuer.login(&sandbox, true, Some(fault)).await?;
        assert!(
            !sandbox.home.join("auth.json").exists(),
            "saved identity with invalid {fault}"
        );
    }
    Ok(())
}

fn check_files(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            check_files(&entry.path())?;
        } else if kind.is_file() {
            assert_no_secrets(&fs::read(entry.path())?);
        }
    }
    Ok(())
}

async fn interactive(sandbox: &Sandbox, issuer: &Issuer) -> Result<()> {
    let mut tty = terminal::Terminal::start(issuer.cli(sandbox), 115, 32)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["gpt-6.3-astra", "ChatGPT plan"])?;
    tty.send("/model\r")?;
    issuer.catalog().await?;
    tty.expect(&["ChatGPT fixture"])?;
    tty.send("\r")?;
    tty.expect(&["gpt-6.3-astra"])?;
    tty.send("First user turn\r")?;
    let mut socket = Responses::connect(issuer).await?;
    let first = socket.request().await?;
    assert!(first["input"].to_string().contains("First user turn"));
    socket.answer("Acknowledged").await?;
    tty.expect(&["Acknowledged", "Ask anything"])?;
    tty.send("Next user turn\r")?;
    let next = socket.request().await?;
    let input = next["input"].to_string();
    assert!(input.contains("Next user turn") && !input.contains("First user turn"));
    assert!(input.contains("context 500 / 128,000 tokens"), "{input}");
    socket.answer("Continued").await?;
    tty.expect(&["Continued", "Ask anything"])?;
    tty.quit().await?;

    // A script continuing a terminal session needs only executable arguments.
    let child = issuer
        .cli(sandbox)
        .args(["-c", "-p", "Script follow-up"])
        .spawn()?;
    let mut resumed = Responses::connect(issuer).await?;
    let request = resumed.request().await?;
    assert!(request["input"].to_string().contains("First user turn"));
    assert!(
        !request["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("request_user_input")
    );
    assert_eq!(request["tools"][0]["tools"].as_array().unwrap().len(), 1);
    let bash = &request["tools"][0]["tools"][0];
    assert!(bash["description"].as_str().unwrap().contains("bash -lc"));
    let params = &bash["parameters"];
    assert_eq!(params["required"], serde_json::json!(["command"]));
    assert!(params["properties"].get("description").is_none());
    assert_eq!(params["properties"]["timeout_s"]["type"], "integer");
    resumed.answer("Script reply").await?;
    assert_eq!(finish(child, true).await?.0.trim(), "Script reply");
    Ok(())
}

fn clipboard_terminal(
    sandbox: &Sandbox,
    mut cmd: Command,
    display: &str,
    program: &str,
) -> Result<terminal::Terminal> {
    let bin = sandbox.dir.path();
    let helper = bin.join(program);
    fs::write(
        &helper,
        r#"#!/bin/sh
case "$*" in
    --list-types|*TARGETS*) cat "$HOME/types" ;;
    *image/png*) cat "$HOME/clipboard" ;;
    *) exit 1 ;;
esac
"#,
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;
    cmd.env(display, "test").env(
        "PATH",
        format!("{}:{}", bin.display(), std::env::var("PATH")?),
    );
    let mut tty = terminal::Terminal::start(cmd, 90, 24)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    Ok(tty)
}

#[tokio::test]
async fn quick_unicode_drag_yanks_only_on_request() -> Result<()> {
    let sandbox = Sandbox::new();
    let bin = sandbox.dir.path();
    let mut tty = clipboard_terminal(&sandbox, command(&sandbox), "WAYLAND_DISPLAY", "wl-copy")?;
    fs::write(bin.join("wl-copy"), "#!/bin/sh\ncat > \"$HOME/yanked\"\n")?;
    tty.send("!!printf 'abc界e\u{301}👩‍💻尾!'\r")?;
    tty.expect(&["[exit 0"])?;
    // SGR mouse coordinates are one-based. The shell output starts after the gutter.
    tty.send("draft\x1b[<0;9;4M\x1b[<0;14;4m")?;
    tty.expect(&["VISUAL", "draft"])?;
    assert!(!bin.join("yanked").exists());
    tty.send("y")?;
    tty.expect(&["Copied to clipboard", "NORMAL"])?;
    assert_eq!(fs::read_to_string(bin.join("yanked"))?, "界e\u{301}👩‍💻尾");
    tty.send("\x0a\x03")?;
    tty.expect(&["Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn output_selection_writes_plain_text_to_the_system_clipboard() -> Result<()> {
    let sandbox = Sandbox::new();
    let bin = sandbox.dir.path();
    let mut tty = clipboard_terminal(&sandbox, command(&sandbox), "WAYLAND_DISPLAY", "wl-copy")?;
    fs::write(bin.join("wl-copy"), "#!/bin/sh\ncat > \"$HOME/yanked\"\n")?;
    tty.send("!!printf 'red green blue\\n'\r")?;
    tty.expect(&["[exit 0", "red green blue"])?;
    tty.send("draft\x1b[Zkwv$")?; // Shift-Tab, previous row, next word, select to end
    tty.expect(&["VISUAL", "draft"])?;
    tty.send("y")?;
    tty.expect(&["NORMAL", "Copied to clipboard"])?;
    assert_eq!(fs::read_to_string(bin.join("yanked"))?, "green blue");
    // Ctrl-J returns even from Visual mode; Ctrl-K must not cut the draft's tail.
    tty.send("v\x0a\x02\x0b")?;
    tty.expect(&["NORMAL", "draft"])?;
    tty.send("\x0a!")?;
    tty.expect(&["draf!t"])?;
    tty.send("\x03")?;
    tty.expect(&["Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn tmux_navigation_leaves_only_at_pane_boundaries() -> Result<()> {
    let sandbox = Sandbox::new();
    let bin = sandbox.dir.path();
    let tmux = bin.join("tmux");
    fs::write(&tmux, "#!/bin/sh\necho \"$*\" >> \"$HOME/moves\"\n")?;
    fs::set_permissions(&tmux, fs::Permissions::from_mode(0o700))?;
    let mut cmd = command(&sandbox);
    cmd.env("TMUX", "/tmp/test,123,0")
        .env("TMUX_PANE", "%42")
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        );
    let mut tty = terminal::Terminal::start(cmd, 90, 24)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    tty.send("\x0b!!echo ready\r")?; // Empty conversation: Ctrl-K goes straight up.
    tty.expect(&["[exit 0", "ready"])?;
    tty.send("draft\x08\x0bV")?; // Left, then focus output locally and select.
    tty.expect(&["VISUAL LINE", "draft"])?;
    tty.send("\x0c\x0b\x0a\x0a!")?; // Right, up, return to draft, down.
    tty.expect(&["draft!"])?;
    assert_eq!(
        fs::read_to_string(bin.join("moves"))?,
        "select-pane -t %42 -U\nselect-pane -t %42 -L\nselect-pane -t %42 -R\nselect-pane -t %42 -U\nselect-pane -t %42 -D\n"
    );
    tty.send("\x03")?;
    tty.expect(&["Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn gx_opens_one_literal_web_url_without_leaving_the_output_pane() -> Result<()> {
    let sandbox = Sandbox::new();
    let bin = sandbox.dir.path();
    let opener = bin.join("xdg-open");
    fs::write(
        &opener,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$HOME/opened\"\n",
    )?;
    fs::set_permissions(&opener, fs::Permissions::from_mode(0o700))?;
    let mut cmd = command(&sandbox);
    cmd.env(
        "PATH",
        format!("{}:{}", bin.display(), std::env::var("PATH")?),
    );
    let mut tty = terminal::Terminal::start(cmd, 90, 24)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    let url = "http://localhost:3000/docs?a=1&b=$HOME#test";
    tty.send(&format!("!!echo 'See {url}.'\r"))?;
    tty.expect(&["[exit 0", url])?;
    tty.send("\x0bkgx")?;
    tty.expect(&["NORMAL", "No link under cursor"])?;
    tty.send("wgx")?;
    tty.expect(&["NORMAL", "Opened link"])?;
    assert_eq!(fs::read_to_string(bin.join("opened"))?, format!("{url}\n"));
    fs::write(&opener, "#!/bin/sh\nexit 1\n")?;
    tty.send("gx")?;
    tty.expect(&["NORMAL", "Could not open link"])?;
    tty.send("i")?;
    tty.quit().await
}

#[tokio::test]
async fn screenshots_reach_the_model_in_paste_order_without_changing_text() -> Result<()> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    issuer.login(&sandbox, true, None).await?;
    let cmd = issuer.cli(&sandbox);
    let mut tty = clipboard_terminal(&sandbox, cmd, "WAYLAND_DISPLAY", "wl-paste")?;
    let png = sandbox::PNG;
    let other = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII=";
    let bin = sandbox.dir.path();
    fs::write(bin.join("types"), "image/png")?;
    let clipboard = bin.join("clipboard");
    fs::write(&clipboard, STANDARD.decode(png)?)?;
    tty.send("\x16\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    let first = socket.request().await?;
    let parts = &full_history(&first)[0]["content"];
    assert_eq!(parts[1]["type"], "input_image");
    assert_eq!(
        parts[1]["image_url"],
        format!("data:image/png;base64,{png}")
    );

    // Move before the text and change the clipboard before pasting a second time.
    tty.send("compa\x16re")?;
    // Input after Ctrl-V is processed only when the draft owns the bytes.
    tty.expect(&["› compare"])?;
    fs::write(&clipboard, STANDARD.decode(other)?)?;
    tty.send("\x01\x1b[200~\x1b[201~\r")?;
    tty.expect(&["Queued for the next model call"])?;
    socket.answer("First answer").await?;
    let next = socket.request().await?;
    let input = next["input"].as_array().unwrap();
    let follow = input.iter().find(|v| v["role"] == "user").unwrap();
    assert_eq!(
        follow["content"],
        serde_json::json!([
            {"type":"input_text","text":"compare"}, parts[1],
            {"type":"input_image","image_url":format!("data:image/png;base64,{other}")}
        ])
    );
    // Interrupt before the next queued prompt can be delivered. Keep a newer draft too.
    tty.send("review this\x16\rnew draft")?;
    tty.expect(&["› new draft", "Queued for the next model call"])?;
    tty.send("\x1b")?;
    tty.expect(&["interrupted by the user", "› new draft", "unsent"])?;
    tty.send("\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    let resumed = socket.request().await?;
    assert!(!resumed["input"].to_string().contains("review this"));
    socket.answer("Second answer").await?;
    tty.expect(&["› review this", "[Image #1]", "Second answer"])?;
    tty.send("\r")?;
    let retried = socket.request().await?;
    let prompt = retried["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["role"] == "user")
        .unwrap();
    assert_eq!(prompt["content"][0]["text"], "review this");
    assert_eq!(prompt["content"][1], follow["content"][2]);
    // An incremental rejection indexes the delta, not the full transcript.
    // The same bytes from an earlier, accepted message must stay in context.
    let index = retried["input"]
        .as_array()
        .unwrap()
        .iter()
        .position(|v| v["role"] == "user")
        .unwrap();
    socket
        .send(serde_json::json!({"type":"error", "status":400, "error":{
            "code":"invalid_image", "param":format!("input[{index}].content[1].image_url")
        }}))
        .await?;
    let mut socket = Responses::connect(&issuer).await?;
    let repaired = socket.request().await?;
    let users: Vec<_> = repaired["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["role"] == "user")
        .collect();
    assert_eq!(users[0]["content"], *parts);
    assert_eq!(users[1], follow);
    assert_eq!(users.last().unwrap()["content"][0], prompt["content"][0]);
    assert_eq!(users.last().unwrap()["content"][1]["type"], "input_text");
    socket.answer("Reviewed").await?;
    tty.expect(&["Reviewed", "Ask anything"])?;
    tty.quit().await?;
    let session = fs::read_dir(sandbox.home.join("sessions"))?
        .next()
        .unwrap()?
        .path();
    let transcript = fs::read_to_string(session.join("transcript.json"))?;
    assert!(transcript.contains("freehand-image:") && !transcript.contains(png));
    assert_eq!(fs::read_dir(session.join("image-blobs"))?.count(), 2);
    Ok(())
}

#[tokio::test]
async fn empty_paste_distinguishes_a_missing_display_from_missing_helpers() -> Result<()> {
    for (display, reason) in [
        ("", "No Wayland or X11 display"),
        ("test", "Install wl-clipboard"),
    ] {
        let sandbox = Sandbox::new();
        let mut cmd = command(&sandbox);
        cmd.env("WAYLAND_DISPLAY", display)
            .env("PATH", sandbox.dir.path());
        let mut tty = terminal::Terminal::start(cmd, 80, 16)?;
        tty.expect(&["Trust this folder?"])?;
        tty.send("n")?;
        tty.expect(&["Ask anything"])?;
        tty.send("\x1b[200~\x1b[201~")?;
        tty.expect(&["No text pasted", reason, "Ask anything"])?;
        tty.quit().await?;
    }
    Ok(())
}

#[tokio::test]
async fn empty_paste_explains_clipboard_failures_and_keeps_attachments() -> Result<()> {
    let sandbox = Sandbox::new();
    let bin = sandbox.dir.path();
    let mut tty = clipboard_terminal(&sandbox, command(&sandbox), "WAYLAND_DISPLAY", "wl-paste")?;
    fs::write(bin.join("types"), "image/png")?;
    fs::write(bin.join("clipboard"), sandbox::png())?;
    tty.send("keep\x1b[200~ \x1b[201~draft\x1b[200~\x1b[201~!")?;
    tty.expect(&["keep draft!", "[Image #1]"])?;
    tty.assert_absent("[Image #2]");
    fs::write(bin.join("types"), "text/plain")?;
    tty.send("\x1b[200~\x1b[201~")?;
    tty.expect(&[
        "No text pasted",
        "No supported image",
        "keep draft!",
        "[Image #1]",
    ])?;
    fs::write(bin.join("types"), [b'x'; 65_537])?;
    tty.send("\x1b[200~\x1b[201~")?;
    tty.expect(&[
        "Clipboard format list is too large",
        "keep draft!",
        "[Image #1]",
    ])?;
    fs::write(bin.join("wl-paste"), "#!/bin/sh\nexit 1\n")?;
    tty.send("\x1b[200~\x1b[201~")?;
    tty.expect(&["wl-paste could not read", "keep draft!", "[Image #1]"])?;
    fs::write(bin.join("wl-paste"), "#!/bin/sh\nexec sleep 20\n")?;
    tty.send("\x1b[200~\x1b[201~?")?;
    tty.expect(&["Clipboard read timed out", "keep draft!?", "[Image #1]"])?;
    tty.assert_absent("[Image #2]");
    tty.send("\x03")?;
    tty.expect(&["Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn x11_clipboard_failures_preserve_the_draft_and_never_save_unsent_images() -> Result<()> {
    let sandbox = Sandbox::new();
    fs::write(
        sandbox.home.join("config.json"),
        r#"{"image_max_bytes":68}"#,
    )?;
    let bin = sandbox.dir.path();
    let mut tty = clipboard_terminal(&sandbox, command(&sandbox), "DISPLAY", "xclip")?;
    fs::write(bin.join("types"), "text/plain")?;
    tty.send("keep draft\x16")?;
    tty.expect(&["No supported image", "keep draft"])?;
    fs::write(bin.join("types"), "text/plain\nimage/png\n")?;
    fs::write(bin.join("clipboard"), [0; 69])?;
    tty.send("\x16")?;
    tty.expect(&["Image is too large", "keep draft"])?;
    fs::write(bin.join("clipboard"), b"\x89PNG\r\n\x1a\n")?;
    tty.send("\x1b[200~\x1b[201~")?;
    tty.expect(&["Incomplete or damaged image", "keep draft"])?;
    fs::write(bin.join("clipboard"), sandbox::png())?;
    tty.send("\x16")?;
    tty.expect(&["keep draft", "[Image #1]"])?;
    tty.send("\x03")?;
    tty.expect(&["Ask anything"])?;
    tty.quit().await?;
    for dir in fs::read_dir(sandbox.home.join("sessions"))? {
        assert!(!dir?.path().join("image-blobs").exists());
    }
    Ok(())
}

#[tokio::test]
async fn fast_toggle_applies_to_requests_new_sessions_and_restarts() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    issuer.login(&sandbox, true, None).await?;
    let mut tty = terminal::Terminal::start(issuer.cli(&sandbox), 90, 24)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    let settings = sandbox.home.join("config.json");
    tty.send("/fast\r")?;
    issuer.catalog().await?;
    tty.expect(&["Fast mode on", "gpt-6.3-astra · Fast"])?;
    assert_eq!(read_json(&settings)?["service_tier"], "priority");
    tty.send("/effort low\r")?;
    tty.expect(&["effort · low", "gpt-6.3-astra · Fast"])?;
    tty.send("/new\r")?;
    tty.expect(&["Give the model a freehand!", "gpt-6.3-astra · Fast"])?;
    tty.send("First question\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    let first = socket.request().await?;
    assert_eq!(first["service_tier"], "priority");
    assert_eq!(first["reasoning"]["effort"], "low");
    socket.answer("First answer").await?;
    tty.expect(&["First answer", "Ask anything"])?;
    tty.quit().await?;

    let mut tty = terminal::Terminal::start(issuer.cli(&sandbox), 90, 24)?;
    tty.expect(&["gpt-6.3-astra · Fast", "Ask anything"])?;
    tty.send("After restart\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    assert_eq!(socket.request().await?["service_tier"], "priority");
    socket.answer("Still fast").await?;
    tty.expect(&["Still fast", "Ask anything"])?;
    tty.send("/fast\r")?;
    tty.expect(&["Fast mode off"])?;
    assert_eq!(read_json(&settings)?["service_tier"], "default");
    tty.send("Back to standard\r")?;
    let request = socket.replay().await?;
    assert_eq!(request["service_tier"], "default");
    assert!(request["input"].to_string().contains("After restart"));
    socket.answer("Standard requested").await?;
    tty.expect(&["Standard requested", "Ask anything"])?;
    tty.quit().await?;

    // The session started on Fast, but the user's latest preference wins.
    let mut cmd = issuer.cli(&sandbox);
    cmd.arg("-c");
    let mut tty = terminal::Terminal::start(cmd, 90, 24)?;
    tty.expect(&["Standard requested"])?;
    tty.send("/status\r")?;
    tty.expect(&["gpt-6.3-astra · Standard"])?;
    tty.quit().await
}

#[tokio::test]
async fn fast_respects_model_overrides_and_rejects_unavailable_tiers() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    issuer.login(&sandbox, true, None).await?;
    let settings = sandbox.home.join("config.json");
    let mut config = read_json(&settings)?;
    config["service_tier"] = "default".into();
    config["model_options"] = serde_json::json!({"gpt-6.3-astra":{"service_tier":"fast"}});
    fs::write(&settings, config.to_string())?;
    let mut tty = terminal::Terminal::start(issuer.cli(&sandbox), 90, 24)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["gpt-6.3-astra · Fast"])?;
    tty.send("/fast off\r")?;
    tty.expect(&["Fast mode off"])?;
    let saved = read_json(&settings)?;
    assert_eq!(
        saved["model_options"]["gpt-6.3-astra"]["service_tier"],
        "default"
    );
    tty.send("/model other-model\r")?;
    tty.expect(&["Unsupported model"])?;
    tty.send("/fast on\r")?;
    issuer.catalog_with_tiers(serde_json::json!([])).await?;
    tty.expect(&["Fast mode is unavailable for gpt-6.3-astra"])?;
    assert_eq!(read_json(&settings)?, saved);
    tty.quit().await
}

#[tokio::test]
async fn rewind_replaces_a_decision_on_the_wire_and_on_resume() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    issuer.login(&sandbox, true, None).await?;
    let mut tty = terminal::Terminal::start(issuer.cli(&sandbox), 90, 24)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    tty.send("Plan storage\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    socket.request().await?;
    socket.answer("Which database?").await?;
    tty.expect(&["Which database?", "Ask anything"])?;
    fs::write(sandbox.project.join("config"), "original")?;
    tty.send("Use Postgres\r")?;
    socket.request().await?;
    socket
        .bash("echo postgres > database; echo updated > config; touch index1 index2 index3")
        .await?;
    socket.request().await?;
    socket.answer("Created database").await?;
    tty.expect(&["Created database", "Ask anything"])?;
    tty.send("Add indexes\r")?;
    socket.request().await?;
    fs::write(
        sandbox.project.join("notes"),
        "manual edit during a text reply",
    )?;
    socket.answer("Indexed").await?;
    tty.expect(&["Indexed", "Ask anything"])?;

    tty.send("/diff\r")?;
    tty.expect(&["No changes"])?;
    let database = sandbox.project.join("database");
    fs::write(&database, "manual change")?;
    tty.send("/rewind\r")?;
    tty.expect(&["Rewind to prompt", "Add indexes"])?;
    tty.send("postgres\r")?;
    tty.expect(&["Conversation only", "Conversation and files", "Files only"])?;
    tty.send("\x1b[B\r")?;
    tty.expect(&["Nothing was restored", "Indexed"])?;
    assert_eq!(fs::read_to_string(&database)?, "manual change");
    fs::write(&database, "postgres\n")?;
    // A broken settings file must not leave the screen showing pre-rewind
    // history after files and messages have already been restored.
    tty.send("/rewind 2\r")?;
    tty.expect(&["Conversation and files"])?;
    tty.send("\x1b[B\r")?;
    tty.expect(&["Rewind conversation and files"])?;
    let config = sandbox.home.join("config.json");
    let before = fs::read(&config)?;
    fs::write(&config, "{")?;
    tty.send("\r")?;
    tty.expect(&["Invalid JSON", "Indexed"])?;
    assert!(database.exists(), "failed rewind deleted the database");
    fs::write(&config, before)?;
    for cancel in [true, false] {
        tty.send("/rewind 2\r")?;
        tty.expect(&["Rewind before #2: Use Postgres", "Preview files"])?;
        tty.send("\x1b[B\r")?;
        tty.expect(&[
            "Rewind #2 · 5 files",
            "← 1/2 →",
            "Restore  \"config\"",
            "Delete",
            "\"database\"",
            "Rewind conversation and files",
        ])?;
        assert_eq!(fs::read_to_string(&database)?, "postgres\n");
        tty.send("\x1b[C")?;
        tty.expect(&["← 2/2 →", "\"index3\"", "Cancel"])?;
        tty.send("\x1b[D")?;
        tty.expect(&["← 1/2 →", "\"database\""])?;
        if cancel {
            tty.resize(48, 5)?;
            tty.expect(&[
                "← 1/3 →",
                "\"database\"",
                "Rewind conversation and files",
                "Cancel",
            ])?;
            tty.resize(90, 24)?;
            tty.expect(&["← 1/2 →", "\"index2\""])?;
            tty.send("\x1b")?;
            tty.expect(&["Indexed", "Ask anything"])?;
        } else {
            tty.send("\r")?;
        }
    }
    tty.expect(&["Which database?", "Use Postgres", "Rewound"])?;
    assert!(!database.exists());
    assert!(sandbox.project.join("notes").exists());
    assert_eq!(fs::read(sandbox.project.join("config"))?, b"original");
    assert!(!sandbox.project.join("index3").exists());
    tty.send("\x15Use SQLite\r")?;
    let input = socket.replay().await?["input"].to_string();
    for keep in ["Plan storage", "Which database?", "Use SQLite"] {
        assert!(input.contains(keep), "{input}");
    }
    for drop in [
        "Postgres",
        "function_call",
        "Created database",
        "Add indexes",
        "Indexed",
    ] {
        assert!(!input.contains(drop), "{input}");
    }
    socket.bash("echo sqlite > database").await?;
    socket.request().await?;
    socket.answer("Ready").await?;
    tty.expect(&["Ready", "Ask anything"])?;
    tty.quit().await?;

    let mut cmd = issuer.cli(&sandbox);
    cmd.arg("-c");
    let mut tty = terminal::Terminal::start(cmd, 48, 16)?;
    tty.expect(&["Which database?", "Use SQLite", "Ready"])?;
    tty.send("\x1b")?;
    tty.expect(&["Esc again to rewind"])?;
    tty.send("\x1b")?;
    tty.expect(&["Rewind to prompt", "Use SQLite"])?;
    tty.send("\r")?;
    tty.expect(&["Conversation only"])?;
    tty.send("\r")?;
    tty.expect(&["Rewound", "Use SQLite"])?;
    assert_eq!(fs::read_to_string(&database)?, "sqlite\n");
    tty.send(" instead\r")?;
    let mut resumed = Responses::connect(&issuer).await?;
    let request = resumed.request().await?;
    let input = request["input"].to_string();
    assert!(
        input.contains("Use SQLite instead") && !input.contains("Ready"),
        "{input}"
    );
    resumed.answer("Confirmed").await?;
    tty.expect(&["Confirmed", "Ask anything"])?;
    tty.send("/rewind 1\r")?;
    tty.expect(&["Rewind before #1", "Files only"])?;
    tty.send("\x1b[B\x1b[B\r")?;
    tty.expect(&[
        "Rewind #1 · 1 file",
        "Delete",
        "\"database\"",
        "Restore files only",
    ])?;
    fs::write(&database, "late edit")?;
    tty.send("\r")?;
    tty.expect(&["Nothing was restored", "Confirmed"])?;
    assert_eq!(fs::read_to_string(&database)?, "late edit");
    fs::write(&database, "sqlite\n")?;
    tty.send("/rewind 1\r")?;
    tty.expect(&["Rewind before #1", "Files only"])?;
    tty.send("\x1b[B\x1b[B\r")?;
    tty.expect(&["Restore files only"])?;
    tty.send("\r")?;
    tty.expect(&["Restored 1 file", "Confirmed"])?;
    assert!(!database.exists());
    tty.send("/rewind 1\r")?;
    tty.expect(&["No file snapshot"])?;
    tty.send("\x1b")?;
    tty.expect(&["Ask anything"])?;
    let history = fs::read_dir(sandbox.home.join("sessions"))?
        .next()
        .unwrap()?
        .path()
        .join(".state/snapshots/history.json");
    fs::write(&history, "broken")?;
    tty.send("/rewind 1\r")?;
    tty.expect(&["Unreadable file history", "Conversation only"])?;
    tty.send("\r")?;
    tty.expect(&["Rewound", "Plan storage"])?;
    tty.send("\x15New task\r")?;
    let fresh = resumed.replay().await?;
    let items = full_history(&fresh);
    assert_eq!(items.len(), 1);
    let text = items[0]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("<context>") && text.ends_with("New task"));
    resumed.answer("All done").await?;
    tty.expect(&["All done", "Ask anything"])?;
    tty.quit().await
}

async fn refresh_and_resume(sandbox: &Sandbox, issuer: &mut Issuer) -> Result<()> {
    let child = issuer
        .cli(sandbox)
        .args(["-p", "Test tool handling"])
        .spawn()?;
    issuer.reject_and_refresh().await?;
    let mut socket = Responses::connect(issuer).await?;
    let first = socket.request().await?;
    assert!(first["input"].to_string().contains("Test tool handling"));
    socket.bash("printf fixture-result").await?;
    let next = socket.request().await?;
    let items = next["input"].as_array().unwrap();
    assert_eq!(items[0]["type"], "function_call_output");
    assert_eq!(items[0]["call_id"], "demo");
    assert!(
        items[0]["output"]
            .as_str()
            .unwrap()
            .contains("fixture-result")
    );
    assert!(!next["input"].to_string().contains("opaque"));
    assert!(
        next["input"]
            .to_string()
            .contains("context 500 / 80,000 tokens")
    );
    assert!(items.iter().all(|i| i.get("id").is_none()));
    socket.answer("Completed").await?;
    let (out, err) = finish(child, true).await?;
    assert_eq!(out.trim(), "Completed");
    assert!(err.contains("ChatGPT plan"));

    let child = issuer
        .cli(sandbox)
        .args(["-c", "-p", "Follow up"])
        .spawn()?;
    let mut resumed = Responses::connect(issuer).await?;
    let request = resumed.request().await?;
    let items = request["input"].as_array().unwrap();
    assert!(items.iter().any(|i| i["encrypted_content"] == "opaque"));
    assert!(items.iter().any(|i| i["phase"] == "final_answer"));
    assert!(
        items
            .iter()
            .any(|i| i["namespace"] == "freehand" && i["call_id"] == "demo")
    );
    assert!(items.iter().all(|i| i.get("id").is_none()));
    resumed.answer("Resumed").await?;
    assert_eq!(finish(child, true).await?.0.trim(), "Resumed");

    // Conversely, a person continuing a script should see Bash descriptions.
    let mut cmd = issuer.cli(sandbox);
    cmd.arg("-c");
    let mut tty = terminal::Terminal::start(cmd, 100, 30)?;
    tty.expect(&["Resumed", "Ask anything"])?;
    tty.send("Terminal follow-up\r")?;
    let mut terminal = Responses::connect(issuer).await?;
    let request = terminal.request().await?;
    let params = &request["tools"][0]["tools"][0]["parameters"];
    assert_eq!(params["properties"]["description"]["type"], "string");
    assert!(
        params["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "description")
    );
    terminal.answer("Terminal reply").await?;
    tty.expect(&["Terminal reply", "Ask anything"])?;
    tty.quit().await?;
    check_files(&sandbox.home.join("trace"))?;
    check_files(&sandbox.home.join("sessions"))
}

#[tokio::test]
async fn chatgpt_plan_login_websocket_and_logout() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let auth = sandbox.home.join("auth.json");
    let host = issuer.login(&sandbox, true, None).await?;
    assert_eq!(fs::metadata(&auth)?.permissions().mode() & 0o777, 0o600);
    let store = read_json(&auth)?;
    assert_eq!(store["active"], "tester");
    assert_eq!(store["accounts"]["tester"]["plan_usage"], true);
    let config = read_json(&sandbox.home.join("config.json"))?;
    assert_eq!(config["auth"], "chatgpt");
    assert_eq!(config["model"], "gpt-6.3-astra");

    let status = issuer.cli(&sandbox).arg("status").spawn()?;
    assert!(finish(status, true).await?.0.contains("Using ChatGPT plan"));
    let models = issuer.cli(&sandbox).arg("models").spawn()?;
    issuer.catalog().await?;
    assert_eq!(finish(models, true).await?.0.trim(), "gpt-6.3-astra");
    let check = issuer.cli(&sandbox).arg("check").spawn()?;
    Responses::connect(&issuer).await?.check().await?;
    assert!(finish(check, true).await?.0.trim().ends_with("OK"));
    timeout(WAIT, interactive(&sandbox, &issuer)).await??;
    // Sync with an explicit limit and no saved model. Selecting the default
    // must not replace the user's limit with the advertised one.
    freehand_core::Home(sandbox.home.clone()).update(|settings| {
        settings["model"] = serde_json::Value::Null;
        settings["context_window"] = serde_json::json!(80000);
        Ok(())
    })?;
    let sync = issuer.cli(&sandbox).args(["models", "--sync"]).spawn()?;
    issuer.catalog().await?;
    finish(sync, true).await?;
    timeout(WAIT, refresh_and_resume(&sandbox, &mut issuer)).await??;

    let logout = issuer.cli(&sandbox).arg("logout").spawn()?;
    issuer.revoke().await?;
    finish(logout, true).await?;
    let status = issuer.cli(&sandbox).arg("status").spawn()?;
    assert!(
        finish(status, false)
            .await?
            .0
            .contains("fallback is disabled")
    );
    for args in [
        &["-c", "-p", "No key fallback"][..],
        &["-p", "No key fallback"][..],
    ] {
        let child = issuer.cli(&sandbox).args(args).spawn()?;
        assert!(finish(child, false).await?.1.contains("freehand login"));
    }
    let account = &read_json(&auth)?["accounts"]["tester"];
    assert_eq!(account["client_id"], issuer::CLIENT);
    for key in ["refresh_token", "access_token", "id_token", "expires_at"] {
        assert!(account.get(key).is_none());
    }
    assert_eq!(issuer.login(&sandbox, false, None).await?, host);
    Ok(())
}

#[tokio::test]
async fn inline_skills_and_external_files_share_a_draft_without_importing_trust() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    issuer.login(&sandbox, true, None).await?;
    for name in ["alpha", "beta", "gamma"] {
        let dir = sandbox.dir.path().join(".agents/skills").join(name);
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndisable-model-invocation: true\n---\n"),
        )?;
    }
    let commands = sandbox.home.join("commands");
    fs::create_dir_all(&commands)?;
    fs::write(commands.join("inspect.md"), "Check $ARGUMENTS using /gamma")?;
    let root = sandbox.dir.path().join("upstream");
    fs::create_dir_all(&root)?;
    fs::write(root.join("agent.py"), "")?;
    fs::write(root.join("AGENTS.md"), "external-instructions")?;
    let mut tty = terminal::Terminal::start(issuer.cli(&sandbox), 100, 28)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("y")?;
    tty.expect(&["Ask anything"])?;
    tty.send("/add-dir ../upstream\r")?;
    tty.expect(&["Added", root.to_str().unwrap()])?;
    tty.quit().await?;
    let mut tty = terminal::Terminal::start(issuer.cli(&sandbox), 100, 28)?;
    tty.expect(&["Ask anything"])?;
    tty.send("/alph\rwith /bet\tand @agen")?;
    tty.expect(&["/alpha with /beta and @agen", "upstream/agent.py"])?;
    tty.send("\tand /alpha, not `/gamma` or /gamma/file or /gamma.rs.\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    let request = socket.request().await?;
    let text = full_history(&request)[0]["content"][0]["text"]
        .as_str()
        .unwrap();
    for name in ["alpha", "beta"] {
        assert_eq!(
            text.matches(&format!("/{name}/SKILL.md")).count(),
            1,
            "{text}"
        );
    }
    assert!(
        !text.contains("/gamma/SKILL.md") && !text.contains("external-instructions"),
        "{text}"
    );
    assert!(
        text.contains(&format!("@{}/agent.py", root.display())),
        "{text}"
    );
    socket.answer("Checked").await?;
    tty.expect(&["Checked", "Ask anything"])?;
    tty.send("Use /alpha and /beta.\r")?;
    let follow_up = socket.request().await?["input"].to_string();
    assert!(
        follow_up.contains("/alpha/SKILL.md") && follow_up.contains("/beta/SKILL.md"),
        "{follow_up}"
    );
    socket.answer("Reviewed").await?;
    tty.expect(&["Reviewed", "Ask anything"])?;
    for (draft, expanded) in [
        ("/review use /alph\t\r", "Review my uncommitted changes"),
        ("/inspect with /alpha\r", "Check with /alpha using /gamma"),
    ] {
        tty.send(draft)?;
        let input = socket.request().await?["input"].to_string();
        assert!(input.contains(expanded), "{input}");
        assert_eq!(input.matches("/alpha/SKILL.md").count(), 1, "{input}");
        assert!(!input.contains("/gamma/SKILL.md"), "{input}");
        socket.answer(expanded).await?;
        tty.expect(&[expanded, "Ask anything"])?;
    }
    tty.send("/remove-dir ../upstream\r")?;
    tty.expect(&["Removed", root.to_str().unwrap()])?;
    tty.quit().await
}

async fn question_session(
    sandbox: &Sandbox,
    issuer: &mut Issuer,
) -> Result<(terminal::Terminal, Responses)> {
    issuer.login(sandbox, true, None).await?;
    let mut tty = terminal::Terminal::start(issuer.cli(sandbox), 80, 21)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    tty.send("Plan storage\r")?;
    Ok((tty, Responses::connect(issuer).await?))
}

fn assert_preferences(request: &Value, questions: bool, progress: bool) {
    assert_eq!(request["instructions"], "");
    if request.get("previous_response_id").is_none() {
        let prompt = request["input"][0]["content"][0]["text"].as_str().unwrap();
        assert_eq!(prompt.contains("request_user_input"), questions);
        assert_eq!(prompt.contains("## Progress updates"), progress);
    } else {
        assert!(!request["input"].to_string().contains("coding agent"));
    }
    let tools = request["tools"][0]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1 + usize::from(questions));
    assert_eq!(tools[0]["name"], "bash");
    assert_eq!(
        tools[0]["parameters"]["required"],
        json!(["command", "description"])
    );
    if questions {
        assert_eq!(tools[1]["name"], "request_user_input");
    }
}

#[tokio::test]
async fn conversation_preferences_change_between_submissions_not_tool_calls() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    assert_preferences(&socket.request().await?, true, true);
    let settings = sandbox.home.join("config.json");
    let original = read_json(&settings)?;
    let saved = fs::read_dir(sandbox.home.join("sessions"))?
        .next()
        .unwrap()?
        .path()
        .join("config.json");
    let before = fs::read(&saved)?;
    let mut changed = original.clone();
    changed["request_user_input"] = json!(false);
    changed["progress_updates"] = json!(false);
    fs::write(sandbox.dir.path().join("next"), changed.to_string())?;
    socket.bash("cp ../next ../home/config.json").await?;
    assert_preferences(&socket.request().await?, true, true);
    assert_eq!(read_json(&settings)?, changed);
    tty.send("Keep going\r")?;
    tty.expect(&["Queued for the next model call"])?;
    socket
        .ask("pending", false, json!([{"title":"Decision?"}]))
        .await?;
    let queued = socket.request().await?;
    assert_preferences(&queued, true, true);
    assert!(queued["input"].to_string().contains("Keep going"));
    socket.answer("First complete").await?;
    tty.expect(&["First complete", "F2", "Ask anything"])?;
    // Disabling new questions must not strand an outstanding answer.
    tty.send("\x1bOQMy choice\r")?;
    let answered = socket.replay().await?;
    assert_preferences(&answered, false, false);
    assert!(answered["input"].to_string().contains("My choice"));
    socket
        .ask("stale", true, json!([{"title":"Unexpected?"}]))
        .await?;
    let next = socket.request().await?;
    assert_eq!(next["input"][0]["call_id"], "stale");
    assert!(
        next["input"][0]["output"]
            .as_str()
            .unwrap()
            .contains("disabled")
    );
    // A quiet stretch would normally trigger a progress reminder after five calls.
    for _ in 0..5 {
        socket.bash("true").await?;
        let request = socket.request().await?;
        assert!(
            !request["input"]
                .to_string()
                .contains("hasn't heard from you")
        );
    }
    socket.answer("Second complete").await?;
    tty.expect(&["Second complete", "Ask anything"])?;
    tty.quit().await?;
    assert_eq!(fs::read(&saved)?, before);

    let mut cmd = issuer.cli(&sandbox);
    cmd.arg("-c");
    let mut tty = terminal::Terminal::start(cmd, 80, 21)?;
    tty.expect(&["Second complete", "Ask anything"])?;
    tty.send("After restart\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    assert_preferences(&socket.request().await?, false, false);
    socket.answer("Resumed").await?;
    tty.expect(&["Resumed", "Ask anything"])?;
    fs::write(&settings, original.to_string())?;
    tty.send("Reset to defaults\r")?;
    assert_preferences(&socket.replay().await?, true, true);
    socket.answer("Defaults restored").await?;
    tty.expect(&["Defaults restored", "Ask anything"])?;
    tty.quit().await?;
    assert_eq!(fs::read(saved)?, before);
    Ok(())
}

#[tokio::test]
async fn invalid_conversation_preferences_leave_no_new_sessions_or_forks() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    socket.request().await?;
    socket.answer("Original chat").await?;
    tty.expect(&["Original chat", "Ask anything"])?;
    let settings = sandbox.home.join("config.json");
    let mut changed = read_json(&settings)?;
    for (cmd, key) in [
        ("/fork", "request_user_input"),
        ("/new", "progress_updates"),
    ] {
        changed[key] = json!("false");
        fs::write(&settings, changed.to_string())?;
        tty.send(&format!("{cmd}\r"))?;
        tty.expect(&[&format!("{key} must be true or false")])?;
        assert_eq!(
            fs::read_dir(sandbox.home.join("sessions"))?.count(),
            1,
            "{cmd}"
        );
        changed[key] = json!(true);
    }
    tty.quit().await
}

#[tokio::test]
async fn invalid_conversation_preferences_keep_last_good_values_and_block_bash() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let settings = sandbox.home.join("config.json");
    fs::create_dir(sandbox.home.join("commands"))?;
    fs::write(sandbox.home.join("commands/check.md"), "Inspect $ARGUMENTS")?;
    let local = sandbox.project.join(".freehand/commands");
    fs::create_dir_all(&local)?;
    fs::write(local.join("check.md"), "Untrusted override")?;
    fs::write(&settings, json!({"request_user_input":false}).to_string())?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    assert_preferences(&socket.request().await?, false, true);
    socket.answer("Questions off").await?;
    tty.expect(&["Questions off", "Ask anything"])?;
    let mut changed = read_json(&settings)?;
    changed["request_user_input"] = json!("true");
    changed["progress_updates"] = json!(false);
    fs::write(&settings, changed.to_string())?;
    tty.send("One bad value\r")?;
    assert_preferences(&socket.replay().await?, false, false);
    socket.answer("Both off").await?;
    tty.expect(&["Both off", "Ask anything"])?;
    fs::write(&settings, "{")?;
    tty.send("/check details\r")?;
    let request = socket.request().await?;
    assert_preferences(&request, false, false);
    let input = request["input"].to_string();
    assert!(input.contains("Inspect details") && !input.contains("Untrusted override"));
    socket.bash("touch forbidden").await?;
    let result = socket.request().await?;
    assert!(result["input"].to_string().contains("blocked by hook"));
    assert!(!sandbox.project.join("forbidden").exists());
    socket.answer("Safe").await?;
    tty.expect(&["Safe", "Ask anything"])?;
    // A repaired file should take effect without a restart.
    changed["request_user_input"] = json!(true);
    fs::write(&settings, changed.to_string())?;
    tty.send("Repaired settings\r")?;
    assert_preferences(&socket.replay().await?, true, false);
    socket.answer("Recovered").await?;
    tty.expect(&["Recovered", "Ask anything"])?;
    tty.quit().await
}

fn question_result(request: &Value) -> Result<Value> {
    Ok(serde_json::from_str(
        request["input"][0]["output"].as_str().unwrap(),
    )?)
}

#[tokio::test]
async fn nonblocking_question_does_not_wait_for_external_editor() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    issuer.login(&sandbox, true, None).await?;
    let mut cmd = issuer.cli(&sandbox);
    cmd.env(
        "EDITOR",
        "bash -c 'echo editing-draft; read -r line' editor",
    );
    let mut tty = terminal::Terminal::start(cmd, 80, 21)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    tty.send("Plan storage\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    socket.request().await?;
    tty.send("\x07")?;
    tty.expect_editor()?;
    socket
        .ask("first", false, json!([{"title":"Folder?"}]))
        .await?;
    let request = socket.request().await?;
    assert_eq!(question_result(&request)?["status"], "pending");
    socket
        .ask("again", false, json!([{"title":"Folder?"}]))
        .await?;
    let duplicate = question_result(&socket.request().await?)?;
    assert_eq!(duplicate["status"], "already_pending");
    socket.answer("Independent work done").await?;
    tty.send("\n")?;
    tty.expect(&["Independent work done", "F2", "Folder?"])?;
    tty.send("\x1bOR")?;
    assert!(
        socket.request().await?["input"]
            .to_string()
            .contains("Skipped.")
    );
    socket.answer("After editor").await?;
    tty.expect(&["After editor", "Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn pending_questions_reuse_the_original_draft_and_deliver_once() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    socket.request().await?;
    socket
        .ask(
            "first",
            false,
            json!([{"title":"Format?"},{"title":"Name?"}]),
        )
        .await?;
    let first = question_result(&socket.request().await?)?;
    let id = &first["request_id"];
    tty.expect(&["F2", "Format?"])?;
    tty.send("\x1bOQCSV\rrep")?;
    tty.expect(&["Name?", "rep", "Answer when ready"])?;
    socket
        .ask("repeat", false, json!([{"title":"Which format?"}]))
        .await?;
    let refused = question_result(&socket.request().await?)?;
    assert_eq!(refused["status"], "already_pending");
    assert_eq!(
        refused["pending"],
        json!([{"request_id":id,"questions":["Format?","Name?"]}])
    );
    socket.wait_for("wait", id).await?;
    tty.expect(&["Waiting for you", "Name?", "rep"])?;
    tty.send("ort.csv\r")?;
    tty.expect(&["Review answers", "Waiting for you", "CSV", "report.csv"])?;
    tty.send("\r")?;
    let request = socket.request().await?;
    let result = question_result(&request)?;
    assert_eq!(result["status"], "answered");
    assert_eq!(result["request_id"], *id);
    assert_eq!(
        result["answers"],
        json!([{"question":"Format?","answer":"CSV"},{"question":"Name?","answer":"report.csv"}])
    );
    assert!(!request["input"].to_string().contains("Reply to "));
    socket.wait_for("stale", id).await?;
    let stale = question_result(&socket.request().await?)?;
    assert_eq!(stale["status"], "not_pending");
    assert!(stale.get("answers").is_none());
    socket.answer("Finished").await?;
    tty.expect(&["Finished", "Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn early_question_reply_is_only_a_literal_message() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    socket.request().await?;
    socket
        .ask("early", false, json!([{"title":"Destination?"}]))
        .await?;
    let first = question_result(&socket.request().await?)?;
    let id = &first["request_id"];
    tty.expect(&["F2", "Destination?"])?;
    tty.send("\x1bOQ/output\r")?;
    tty.expect(&["Queued for the next model call"])?;
    socket.wait_for("late", id).await?;
    let request = socket.request().await?;
    let stale = question_result(&request)?;
    assert_eq!(stale["status"], "not_pending");
    assert_eq!(stale["request_id"], *id);
    assert!(stale.get("answers").is_none());
    assert_eq!(request["input"].to_string().matches("/output").count(), 1);
    let reply = request["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["role"] == "user")
        .unwrap();
    assert_eq!(
        reply["content"][0]["text"],
        format!("Reply to {}:\nDestination?\n/output", id.as_str().unwrap())
    );
    socket.answer("Received").await?;
    tty.expect(&["Received", "Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn queued_question_reply_cannot_be_asked_again_before_delivery() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    socket.request().await?;
    let questions = json!([{"title":"Which folder?"}]);
    socket.ask("first", false, questions.clone()).await?;
    let id = question_result(&socket.request().await?)?["request_id"].clone();
    tty.expect(&["F2", "Which folder?"])?;
    tty.send("\x1bOQlocal\r")?;
    tty.expect(&["Queued for the next model call"])?;
    socket.ask("duplicate", false, questions).await?;
    let request = socket.request().await?;
    let result = question_result(&request)?;
    assert_eq!(result["status"], "not_pending");
    assert_eq!(result["request_id"], id);
    assert_eq!(request["input"].to_string().matches("Reply to ").count(), 1);
    socket.answer("Received").await?;
    tty.expect(&["Received", "Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn appended_questions_preserve_focus_and_skip_only_the_waiting_group() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    socket.request().await?;
    socket
        .ask("first", false, json!([{"title":"Name?"}]))
        .await?;
    let first = question_result(&socket.request().await?)?;
    tty.expect(&["F2", "Name?"])?;
    tty.send("\x1bOQpartial")?;
    tty.expect(&["Answer when ready", "partial"])?;
    // Do not silently add the non-overlapping portion of a mixed group.
    socket
        .question_call(
            "mixed",
            json!({"append":true,"questions":[{"title":"Name?"},{"title":"Color?"}]}),
        )
        .await?;
    let mixed = question_result(&socket.request().await?)?;
    assert_eq!(mixed["status"], "already_pending");
    socket
        .question_call(
            "second",
            json!({"append":true,"questions":[{"title":"Color?"}]}),
        )
        .await?;
    let second = question_result(&socket.request().await?)?;
    assert_eq!(second["status"], "pending");
    assert_ne!(first["request_id"], second["request_id"]);
    socket.wait_for("wait", &second["request_id"]).await?;
    tty.send(" draft")?;
    tty.expect(&["Name?", "partial draft"])?;
    tty.send("\x1b")?;
    tty.expect(&["Waiting · Color?"])?;
    tty.send("\x1bOR")?;
    let skipped = question_result(&socket.request().await?)?;
    assert_eq!(
        skipped,
        json!({"status":"skipped", "request_id":second["request_id"]})
    );
    tty.expect(&["Skipped · Color?", "F2", "Name?"])?;
    socket.wait_for("finish", &first["request_id"]).await?;
    tty.expect(&["Waiting · Name?"])?;
    tty.send("\x1bOQ\r")?;
    let result = question_result(&socket.request().await?)?;
    assert_eq!(result["answers"][0]["answer"], "partial draft");
    socket.answer("Both done").await?;
    tty.expect(&["Both done", "Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn cancelling_a_wait_keeps_the_prior_turns_question_and_draft() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    socket.request().await?;
    socket
        .ask("first", false, json!([{"title":"Where?"}]))
        .await?;
    let first = question_result(&socket.request().await?)?;
    socket.answer("Next steps").await?;
    tty.expect(&["Next steps", "F2", "Where?"])?;
    tty.send("\x1bOQlocal\x1b")?;
    tty.expect(&["Ask anything", "Where?"])?;
    tty.send("Continue\r")?;
    socket.request().await?;
    socket.wait_for("wait", &first["request_id"]).await?;
    tty.expect(&["Waiting · Where?"])?;
    tty.send("\x1b")?;
    tty.expect(&["interrupted by the user", "F2", "Where?"])?;
    tty.send("\x1bOQ")?;
    tty.expect(&["Answer when ready", "local"])?;
    tty.send("ly\r")?;
    let request = socket.request().await?;
    let input = request["input"].to_string();
    assert_eq!(input.matches("locally").count(), 1);
    assert!(input.contains(&format!(
        "Reply to {}:",
        first["request_id"].as_str().unwrap()
    )));
    socket.answer("Got it").await?;
    tty.expect(&["Got it", "Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn questions_return_once_without_displacing_a_draft() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    let request = socket.request().await?;
    let tool = &request["tools"][0]["tools"][1];
    assert_eq!(tool["name"], "request_user_input");
    assert_eq!(tool["strict"], false);
    let params = &tool["parameters"];
    assert!(params.get("required").is_none());
    assert_eq!(params["properties"]["request_id"]["type"], "string");
    assert_eq!(params["properties"]["append"]["type"], "boolean");
    tty.send("Unsent draft")?;
    let questions = json!([{"title":"Storage?","options":["Local","Cloud"]},{"title":"Name?"}]);
    socket.ask("blocking", true, questions.clone()).await?;
    tty.expect(&["F2", "Storage?", "Unsent draft"])?;
    tty.send("\x1bOQ\x1b[B\r")?;
    tty.expect(&["Name?"])?;
    tty.send("Not\x1b")?;
    tty.expect(&["Unsent draft", "Name?"])?;
    tty.send("\x1bOQes\r")?;
    tty.expect(&["Review answers", "Cloud", "Notes", "Enter send"])?;
    tty.send("1")?;
    tty.expect(&["Storage?", "1. Local", "2. Cloud"])?;
    tty.send("1\t")?;
    tty.expect(&["Review answers", "Local", "Notes"])?;
    tty.send("\r")?;
    let answers = socket.request().await?;
    let receipt = question_result(&answers)?;
    assert_eq!(receipt["answers"][0]["answer"], "Local");
    assert_eq!(receipt["answers"][1]["answer"], "Notes");
    socket.ask("later", false, questions.clone()).await?;
    let pending = socket.request().await?;
    let receipt = question_result(&pending)?;
    assert_eq!(receipt["status"], "pending");
    socket.answer("Independent work complete").await?;
    tty.expect(&["Independent work complete", "F2", "Unsent draft"])?;
    tty.send("\x1bOR")?;
    let skipped = socket.request().await?;
    let replies: Vec<_> = skipped["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["role"] == "user")
        .collect();
    assert_eq!(replies.len(), 1);
    let text = replies[0]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains(receipt["request_id"].as_str().unwrap()) && text.contains("Skipped"));
    socket.answer("Finished").await?;
    tty.expect(&["Finished", "Unsent draft"])?;
    tty.send("\x15")?;
    tty.expect(&["Ask anything"])?;

    tty.send("Start again\r")?;
    socket.request().await?;
    socket.ask("interrupt", true, questions).await?;
    tty.expect(&["F2", "Waiting"])?;
    tty.send("\x1b")?;
    tty.expect(&["interrupted by the user", "Ask anything"])?;
    tty.send("Continue after cancellation\r")?;
    let resumed = socket.request().await?;
    let result = resumed["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["call_id"] == "interrupt")
        .unwrap();
    assert!(result["output"].as_str().unwrap().contains("cancelled"));
    socket.answer("Recovered").await?;
    tty.expect(&["Recovered", "Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn blocking_questions_keep_manual_edits_out_of_undo() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    let notes = sandbox.project.join("notes");
    socket.request().await?;
    socket
        .ask("read", true, json!([{"title":"Which file?"}]))
        .await?;
    tty.expect(&["Waiting", "Which file?"])?;
    fs::write(&notes, "my notes")?;
    tty.send("\x1bOQnotes\r")?;
    socket.request().await?;
    socket.bash("cat notes").await?;
    assert!(
        socket.request().await?["input"]
            .to_string()
            .contains("my notes")
    );
    socket.answer("Read only").await?;
    tty.expect(&["Read only", "Ask anything"])?;
    tty.send("/undo\r")?;
    tty.expect(&["Restored"])?;
    assert_eq!(fs::read_to_string(&notes)?, "my notes");

    // Bash on both sides of a wait belongs to one undo, not the manual edit in between.
    tty.send("Prepare copies\r")?;
    socket.request().await?;
    socket.bash("cp notes first").await?;
    socket.request().await?;
    socket
        .ask("copy", false, json!([{"title":"Ready?"}]))
        .await?;
    let pending = question_result(&socket.request().await?)?;
    socket.wait_for("wait", &pending["request_id"]).await?;
    tty.expect(&["Waiting", "Ready?"])?;
    fs::write(&notes, "new notes")?;
    tty.send("\x1bOQyes\r")?;
    socket.request().await?;
    socket.bash("cp notes second").await?;
    socket.request().await?;
    socket.answer("Copies ready").await?;
    tty.expect(&["Copies ready", "Ask anything"])?;
    assert_eq!(
        fs::read_to_string(sandbox.project.join("first"))?,
        "my notes"
    );
    assert_eq!(
        fs::read_to_string(sandbox.project.join("second"))?,
        "new notes"
    );
    tty.send("/undo\r")?;
    tty.expect(&["Restored 2 files"])?;
    assert_eq!(fs::read_to_string(&notes)?, "new notes");
    assert!(!sandbox.project.join("first").exists() && !sandbox.project.join("second").exists());

    // Even if the final version matches Bash's output, a manual change to
    // that same file interrupts the chain. Don't restore over it or go back further.
    tty.send("Append a footer\r")?;
    socket.request().await?;
    socket.bash("printf ' first' >> notes").await?;
    socket.request().await?;
    socket
        .ask("footer", true, json!([{"title":"Continue?"}]))
        .await?;
    tty.expect(&["Waiting", "Continue?"])?;
    fs::write(&notes, "manual correction")?;
    tty.send("\x1bOQyes\r")?;
    socket.request().await?;
    socket.bash("printf ' last' >> notes").await?;
    socket.request().await?;
    socket.answer("Footer added").await?;
    tty.expect(&["Footer added", "Ask anything"])?;
    tty.send("/undo\r")?;
    tty.expect(&["Missing file snapshot"])?;
    assert_eq!(fs::read_to_string(notes)?, "manual correction last");
    tty.quit().await
}

#[tokio::test]
async fn interrupted_question_reply_stays_literal_on_retry_and_recall() -> Result<()> {
    let sandbox = Sandbox::new();
    let skill = sandbox.dir.path().join(".agents/skills/alpha");
    fs::create_dir_all(&skill)?;
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: alpha\ndisable-model-invocation: true\n---\n",
    )?;
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    socket.request().await?;
    socket
        .ask("permission", false, json!([{"title":"Can I use /alpha?"}]))
        .await?;
    let id = question_result(&socket.request().await?)?["request_id"].clone();
    tty.expect(&["F2", "Can I use /alpha?"])?;
    tty.send("\x1bOQno\r")?;
    tty.expect(&["Queued for the next model call"])?;
    tty.send("\x1b")?;
    tty.expect(&[
        "interrupted by the user",
        "Reply not sent",
        "Ask anything",
        "F2",
    ])?;
    tty.send("\x1bOQ")?;
    tty.expect(&["Can I use /alpha?", "› no"])?;
    tty.send(" thanks\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    for (keys, response) in [
        ("", "Retried"),
        ("\x1b[A\r", "Recalled"),
        ("\x12reply\r\r", "Found"),
    ] {
        tty.send(keys)?;
        let request = socket.request().await?;
        let user = request["input"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|v| v["role"] == "user")
            .unwrap();
        let text = user["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            text,
            format!(
                "Reply to {}:\nCan I use /alpha?\nno thanks",
                id.as_str().unwrap()
            )
        );
        socket.answer(response).await?;
        tty.expect(&[response, "Ask anything"])?;
    }
    tty.quit().await
}

#[tokio::test]
async fn interrupted_question_review_can_be_edited_and_promoted_without_sending_twice() -> Result<()>
{
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    socket.request().await?;
    socket
        .ask(
            "export",
            false,
            json!([
                {"title":"Format?", "options":["CSV", "JSON"]}, {"title":"Rows?"}
            ]),
        )
        .await?;
    let id = question_result(&socket.request().await?)?["request_id"].clone();
    tty.expect(&["F2", "Format?"])?;
    tty.send("Continue later\x1bOQ2123\r")?;
    tty.expect(&["Review answers", "JSON", "123"])?;
    tty.send("\r")?;
    tty.expect(&["Queued for the next model call", "Continue later"])?;
    tty.send("\x1b")?;
    tty.expect(&["Reply not sent", "F2", "Continue later"])?;
    tty.send("\x1bOQ")?;
    tty.expect(&["Review answers", "JSON", "123"])?;
    tty.send("1")?;
    tty.expect(&["Format?", "2. JSON ✓"])?;
    tty.send("1\t\x1b")?;
    tty.expect(&["Continue later", "F2", "Review answers"])?;
    tty.send("\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    let request = socket.request().await?;
    assert!(!request["input"].to_string().contains("Reply to "));
    socket.wait_for("wait", &id).await?;
    tty.expect(&["Waiting · Review answers"])?;
    tty.send("\x1bOQ\r")?;
    let result = question_result(&socket.request().await?)?;
    assert_eq!(result["request_id"], id);
    assert_eq!(
        result["answers"],
        json!([
            {"question":"Format?","answer":"CSV"}, {"question":"Rows?","answer":"123"}
        ])
    );
    socket.answer("Export complete").await?;
    tty.expect(&["Export complete", "Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn rejected_question_submission_reopens_but_a_recorded_reply_does_not() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    socket.request().await?;
    socket
        .ask("query", false, json!([{"title":"Which folder?"}]))
        .await?;
    socket.request().await?;
    socket.answer("Ready for folder").await?;
    tty.expect(&["Ready for folder", "F2", "Ask anything"])?;
    let path = fs::read_dir(sandbox.home.join("sessions"))?
        .next()
        .unwrap()?
        .path();
    let lock = fs::File::open(path.join(".state/session.lock"))?;
    lock.lock()?;
    tty.send("keep draft\x1bOQlocal\r")?;
    tty.expect(&["Session busy", "Reply not sent", "keep draft", "F2"])?;
    drop(lock);
    tty.send("\x1bOQ")?;
    tty.expect(&["Which folder?", "› local"])?;
    tty.send("\r")?;
    let request = socket.request().await?;
    assert_eq!(request["input"].to_string().matches("Reply to ").count(), 1);
    tty.send("\x1b")?;
    tty.expect(&["interrupted by the user", "keep draft"])?;
    tty.send("\x1bOQ!")?;
    tty.expect(&["› keep draft!"])?;
    tty.send("\x15")?;
    tty.quit().await
}

#[tokio::test]
async fn failed_transcript_save_keeps_the_question_editable() -> Result<()> {
    // Root bypasses the directory permissions used to inject the failure.
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    socket.request().await?;
    socket
        .ask(
            "where",
            false,
            json!([{"title":"Location?", "options":["local", "cloud"]}]),
        )
        .await?;
    socket.request().await?;
    socket.answer("Waiting for location").await?;
    tty.expect(&["Waiting for location", "F2", "Ask anything"])?;
    let path = fs::read_dir(sandbox.home.join("sessions"))?
        .next()
        .unwrap()?
        .path();
    let transcript = path.join("transcript.json");
    let history = path.join("messages.jsonl");
    let before = (fs::read(&transcript)?, fs::read(&history)?);
    // Appending to the existing message log still works. Replacing the transcript fails.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o500))?;
    tty.send("draft\x1bOQlocal\r")?;
    let failed = tty.expect(&["Permission denied", "draft", "Reply not sent", "F2"]);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    failed?;
    assert_eq!(before.0, fs::read(&transcript)?);
    assert!(
        before.1 == fs::read(&history)?,
        "unsaved reply appeared in history"
    );
    tty.send("\x1bOQ2\r")?;
    let request = socket.request().await?;
    let input = request["input"].to_string();
    assert_eq!(input.matches("Reply to ").count(), 1);
    assert!(input.contains("local2"));
    socket.answer("Location accepted").await?;
    tty.expect(&["Location accepted", "draft"])?;
    assert_eq!(
        fs::read_to_string(&history)?.matches("Reply to ").count(),
        1
    );
    tty.send("\x15")?;
    tty.expect(&["Location accepted", "Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn failed_turn_dismisses_its_pending_questions() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    socket.request().await?;
    socket
        .ask("failed", false, json!([{"title":"Still pending?"}]))
        .await?;
    socket.request().await?;
    tty.expect(&["F2", "Still pending?"])?;
    socket.send(json!({"type":"error","status":400,"error":{"code":"invalid_prompt","message":"Plan rejected"}})).await?;
    tty.expect(&["Plan rejected", "Ask anything"])?;
    tty.send("\x1bOQfresh draft")?;
    tty.expect(&["› fresh draft", "Plan rejected"])?;
    tty.send("\x15")?;
    tty.quit().await
}

#[tokio::test]
async fn bookmark_note_survives_rename_and_resumes_the_original_chat() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    issuer.login(&sandbox, true, None).await?;
    let mut tty = terminal::Terminal::start(issuer.cli(&sandbox), 90, 24)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    tty.send("Plan changes\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    socket.request().await?;
    socket.answer("Add a validator").await?;
    tty.expect(&["Add a validator", "Ask anything"])?;
    let path = fs::read_dir(sandbox.home.join("sessions"))?
        .next()
        .unwrap()?
        .path();
    let before = fs::read(path.join("transcript.json"))?;
    tty.send("/bookmark Check edge cases\r")?;
    tty.expect(&["Session bookmarked"])?;
    tty.send("/bookmark\r/rename Input checks\r")?;
    tty.expect(&["Renamed to Input checks"])?;
    tty.quit().await?;
    assert_eq!(before, fs::read(path.join("transcript.json"))?);
    assert!(!fs::read_to_string(path.join("messages.jsonl"))?.contains("edge cases"));

    // A nested directory is a different scope, even under the same project.
    let nested = sandbox.project.join("nested");
    fs::create_dir(&nested)?;
    let mut cmd = issuer.cli(&sandbox);
    cmd.current_dir(nested);
    let mut tty = terminal::Terminal::start(cmd, 90, 24)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    tty.send("/bookmarks\r")?;
    tty.expect(&["No bookmarks here"])?;
    tty.send("/search validator\r")?;
    tty.expect(&["No matching messages in this directory"])?;
    tty.send("/bookmarks --all Input\r")?;
    tty.expect(&["All bookmarks", "★ Input checks", "Check edge cases"])?;
    tty.send("\r")?;
    tty.expect(&["Plan changes", "Add a validator"])?;

    // Resuming restores the original working directory for subsequent pickers.
    tty.send("/new\r")?;
    tty.expect(&["Give the model a freehand!"])?;
    tty.send("/bookmarks validator\r")?;
    tty.expect(&["No matching bookmarks"])?;
    tty.send("/bookmarks EDGE cases\r")?;
    tty.expect(&[
        "Bookmarks",
        "★ Input checks",
        "Check edge cases",
        "Enter resume",
    ])?;
    tty.send("\r")?;
    tty.expect(&["Plan changes", "Add a validator"])?;
    tty.send("/unbookmark\r")?;
    tty.expect(&["Bookmark removed"])?;
    tty.send("/bookmarks\r")?;
    tty.expect(&["No bookmarks here"])?;
    let meta = read_json(&path.join("session.json"))?;
    assert!(meta["bookmarked"].is_null() && meta["bookmark_note"].is_null());
    tty.send("/new\r")?;
    tty.expect(&["Give the model a freehand!"])?;
    tty.send("/search VALIDATOR\r")?;
    tty.expect(&["Search results", "Input checks", "Add a validator"])?;
    tty.send("\r")?;
    tty.expect(&["Plan changes", "Add a validator"])?;
    tty.quit().await
}

#[tokio::test]
async fn repeated_search_pages_long_matches_and_sees_replaced_history() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut tty = terminal::Terminal::start(command(&sandbox), 80, 20)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    let path = sandbox.home.join("sessions/example");
    fs::create_dir(&path)?;
    fs::write(
        path.join("session.json"),
        json!({"cwd":sandbox.project,"title":"Long result"}).to_string(),
    )?;
    let needle = format!("begin-{}-finish", "abcde".repeat(24));
    for version in ["old", "new"] {
        let message = json!({"type":"assistant", "text":format!("{version}: {needle}")});
        fs::write(path.join("temp"), message.to_string())?;
        fs::rename(path.join("temp"), path.join("messages.jsonl"))?;
        tty.send(&format!("/search {needle}\r"))?;
        tty.expect(&[
            "Search results",
            "Long result",
            &format!("{version}: begin"),
            "→",
        ])?;
        tty.send("\x1b[C")?;
        tty.expect(&["←", "-finish"])?;
        tty.send("\x1b")?;
        tty.expect(&["Give the model a freehand!"])?;
    }
    tty.quit().await
}

#[tokio::test]
async fn missing_bookmarked_project_does_not_replace_the_active_session() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut tty = terminal::Terminal::start(command(&sandbox), 90, 24)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    tty.send("!echo shell-only\r")?;
    tty.expect(&["shell-only", "Ask anything"])?;
    tty.send("/bookmark Saved shell\r")?;
    tty.expect(&["Session bookmarked"])?;
    tty.send("/resume\r")?;
    tty.expect(&["Enter resume", "Saved shell"])?;
    tty.send("\r")?;
    tty.expect(&["I ran this command", "shell-only"])?;
    tty.quit().await?;

    let sessions = sandbox.home.join("sessions");
    let saved = fs::read_dir(&sessions)?.next().unwrap()?.path();
    let original = fs::read(saved.join("session.json"))?;
    let moved = sandbox.dir.path().join("moved");
    fs::rename(&sandbox.project, &moved)?;
    let mut cmd = command(&sandbox);
    cmd.current_dir(&moved);
    let mut tty = terminal::Terminal::start(cmd, 90, 24)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    tty.send("/bookmarks --all\r")?;
    tty.expect(&["All bookmarks", "Saved shell"])?;
    tty.send("\r")?;
    tty.expect(&["Cannot open session"])?;
    tty.send("/rename Still here\r")?;
    tty.expect(&["Renamed to Still here"])?;
    tty.quit().await?;
    assert_eq!(fs::read(saved.join("session.json"))?, original);
    let current = fs::read_dir(sessions)?
        .map(|e| e.unwrap().path())
        .find(|path| path != &saved)
        .unwrap();
    assert_eq!(
        read_json(&current.join("session.json"))?["title"],
        "Still here"
    );
    Ok(())
}

fn only_session(sandbox: &Sandbox) -> Result<std::path::PathBuf> {
    Ok(fs::read_dir(sandbox.home.join("sessions"))?
        .next()
        .unwrap()?
        .path())
}

#[tokio::test]
async fn unsaved_messages_keep_their_images_and_order() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    issuer.login(&sandbox, true, None).await?;
    let mut tty = clipboard_terminal(
        &sandbox,
        issuer.cli(&sandbox),
        "WAYLAND_DISPLAY",
        "wl-paste",
    )?;
    let path = only_session(&sandbox)?;
    let lock = fs::File::open(path.join(".state/session.lock"))?;
    lock.lock()?;
    fs::write(sandbox.dir.path().join("types"), "image/png")?;
    fs::write(sandbox.dir.path().join("clipboard"), sandbox::png())?;
    tty.send("first draft\x16\r")?;
    tty.expect(&[
        "Session busy",
        "› first draft",
        "[Image #1]",
        "Restored unsent",
    ])?;
    drop(lock);
    let blobs = path.join("image-blobs");
    fs::write(&blobs, "not a directory")?;
    tty.send("\r")?;
    tty.expect(&["File exists", "› first draft", "[Image #1]"])?;
    assert!(!path.join("messages.jsonl").exists());
    fs::remove_file(&blobs)?;
    let history = path.join("messages.jsonl");
    let link = path.join("link");
    fs::write(&history, "")?;
    fs::hard_link(&history, &link)?;
    tty.send("\r")?;
    tty.expect(&["Invalid session history", "› first draft", "[Image #1]"])?;
    assert_eq!(fs::read_dir(&blobs)?.count(), 0, "unpublished image leaked");
    assert!(!path.join("task.md").exists());
    assert!(read_json(&path.join("session.json"))?["title"].is_null());
    fs::remove_file(link)?;
    tty.send("\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    let first = socket.request().await?;
    let image = &full_history(&first)[0]["content"][1]["image_url"];
    assert_eq!(*image, format!("data:image/png;base64,{}", sandbox::PNG));

    // The first follow-up commits; the second fails; the third is still in the queue.
    fs::rename(&blobs, path.join("saved"))?;
    fs::write(&blobs, "not a directory")?;
    tty.send("saved follow-up\rsecond draft\x16\rthird draft\rtyping now")?;
    tty.expect(&["Queued", "› typing now"])?;
    socket.answer("First complete").await?;
    tty.expect(&[
        "First complete",
        "saved follow-up",
        "Kept unsent",
        "› typing now",
    ])?;
    let log = fs::read_to_string(path.join("messages.jsonl"))?;
    assert_eq!(log.matches("first draft").count(), 1);
    assert_eq!(log.matches("saved follow-up").count(), 1);
    assert!(!log.contains("second draft") && !log.contains("third draft"));
    let saved = fs::read_to_string(path.join("transcript.json"))?;
    assert_eq!(saved.matches("saved follow-up").count(), 1);
    fs::remove_file(&blobs)?;
    fs::rename(path.join("saved"), blobs)?;
    tty.send("\x1b")?;
    tty.expect(&["Press Esc again to clear"])?;
    tty.send("\x1b")?;
    tty.expect(&["› second draft", "[Image #1]"])?;
    tty.send("\r")?;
    let request = socket.request().await?;
    assert_eq!(
        request["input"].to_string().matches("second draft").count(),
        1
    );
    socket.answer("Second complete").await?;
    tty.expect(&["› third draft", "Second complete", "? shortcuts"])?;
    tty.send("\r")?;
    assert!(
        socket.request().await?["input"]
            .to_string()
            .contains("third draft")
    );
    socket.answer("Third complete").await?;
    tty.expect(&["Third complete", "Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn retry_resumes_only_the_failed_call_after_restart() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    fs::write(
        sandbox.home.join("config.json"),
        json!({
            "request_max_retries":0, "hooks":{
                "on_session_start":"echo start >> ../hooks", "post_turn":"echo end >> ../hooks",
                "pre_bash":"echo pre >> ../hooks", "post_bash":"echo post >> ../hooks"
            }
        })
        .to_string(),
    )?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    socket.request().await?;
    tty.send("include details\r")?;
    tty.expect(&["Queued"])?;
    socket
        .bash("echo once >> counter; echo result-marker")
        .await?;
    let failed = socket.request().await?;
    assert!(failed["input"].to_string().contains("include details"));
    socket
        .send(json!({"type":"response.output_text.delta","delta":"discard me"}))
        .await?;
    socket
        .send(json!({"type":"error","status":503,"error":{"message":"server detail"}}))
        .await?;
    tty.expect(&["server detail", "/retry", "Ask anything"])?;
    tty.quit().await?;
    let path = only_session(&sandbox)?;
    let meta = path.join(".state/meta.json");
    let before = read_json(&meta)?;
    let rewind = &before["rewind"];
    assert_eq!(rewind.as_array().unwrap().len(), 2);
    let mut cmd = issuer.cli(&sandbox);
    cmd.arg("-c");
    let mut tty = terminal::Terminal::start(cmd, 75, 20)?;
    tty.expect(&["Last request", "/retry", "Ask anything"])?;
    tty.assert_absent("server detail");
    tty.assert_absent("discard me");
    tty.send("/retry\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    let restored = socket.request().await?;
    let items = restored["input"].as_array().unwrap();
    assert_eq!(items.iter().filter(|v| v["role"] == "user").count(), 2);
    assert_eq!(
        items
            .iter()
            .filter(|v| v["type"] == "function_call_output")
            .count(),
        1
    );
    assert!(items.ends_with(failed["input"].as_array().unwrap()));
    assert!(!restored["input"].to_string().contains("discard me"));
    socket.answer("Recovered answer").await?;
    tty.expect(&["Recovered answer", "Ask anything"])?;
    tty.send("/retry\r")?;
    tty.expect(&["No failed request to retry"])?;
    assert_eq!(
        fs::read_to_string(sandbox.project.join("counter"))?,
        "once\n"
    );
    assert_eq!(
        fs::read_to_string(sandbox.dir.path().join("hooks"))?,
        "start\npre\npost\nend\n"
    );
    let after = read_json(&meta)?;
    assert_eq!(after["rewind"], *rewind);
    assert_eq!(after["turn"], 3);
    assert_eq!(after["status"], "idle");
    tty.send("/undo\r")?;
    tty.expect(&["Restored 1 file"])?;
    assert!(!sandbox.project.join("counter").exists());
    tty.quit().await
}

#[tokio::test]
async fn retry_rejects_stale_sessions_and_reuses_the_saved_image() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    fs::write(
        sandbox.home.join("config.json"),
        r#"{"request_max_retries":0}"#,
    )?;
    issuer.login(&sandbox, true, None).await?;
    let mut tty = clipboard_terminal(
        &sandbox,
        issuer.cli(&sandbox),
        "WAYLAND_DISPLAY",
        "wl-paste",
    )?;
    fs::write(sandbox.dir.path().join("types"), "image/png")?;
    fs::write(sandbox.dir.path().join("clipboard"), sandbox::png())?;
    tty.send("describe image\x16\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    let request = socket.request().await?;
    socket
        .send(json!({"type":"error","status":429,"error":{"message":"slow down"}}))
        .await?;
    tty.expect(&["slow down", "Use /retry", "Ask anything"])?;
    let path = only_session(&sandbox)?;
    let transcript = path.join("transcript.json");
    let before = fs::read(&transcript)?;
    let lock = fs::File::open(path.join(".state/session.lock"))?;
    lock.lock()?;
    tty.send("/retry\r")?;
    tty.expect(&["Session busy", "Ask anything"])?;
    drop(lock);
    fs::write(&transcript, "[]")?;
    tty.send("/retry\r")?;
    tty.expect(&["Session changed", "Ask anything"])?;
    assert_eq!(fs::read_to_string(&transcript)?, "[]");
    fs::write(&transcript, before)?;
    // Rejecting a different draft before publication must not consume /retry.
    let blobs = path.join("image-blobs");
    fs::rename(&blobs, path.join("saved"))?;
    fs::write(&blobs, "not a directory")?;
    tty.send("different draft\x16\r")?;
    tty.expect(&["Restored unsent", "› different draft", "[Image #1]"])?;
    fs::remove_file(&blobs)?;
    fs::rename(path.join("saved"), &blobs)?;
    tty.send("\x03")?;
    tty.expect(&["Ask anything"])?;
    fs::remove_file(sandbox.dir.path().join("clipboard"))?;
    let blob = fs::read_dir(path.join("image-blobs"))?
        .next()
        .unwrap()?
        .path();
    fs::remove_file(&blob)?;
    tty.send("/retry\r")?;
    tty.expect(&["Saved image missing or damaged", "Ask anything"])?;
    // Valid image framing alone is not enough: require the original content.
    let mut changed = sandbox::png();
    changed.push(0);
    fs::write(&blob, changed)?;
    tty.send("/retry\r")?;
    tty.expect(&["Image snapshot changed", "Ask anything"])?;
    fs::write(&blob, sandbox::png())?;
    // A second terminal still displays the same failed request after the first advances.
    let mut cmd = issuer.cli(&sandbox);
    cmd.arg("-c");
    let mut stale = terminal::Terminal::start(cmd, 83, 19)?;
    stale.expect(&["Last request failed", "Ask anything"])?;
    tty.send("/retry\r")?;
    tty.expect(&["Esc stop"])?;
    // Wait for the engine to process input while the handshake is still pending.
    tty.send("later draft\r")?;
    tty.expect(&["Queued for the next model call"])?;
    fs::remove_file(&blob)?;
    let mut socket = Responses::connect(&issuer).await?;
    assert_eq!(socket.request().await?["input"], request["input"]);
    socket.send(json!({"type":"error","status":429,"error":{"code":"insufficient_quota","message":"out of credits"}})).await?;
    tty.expect(&["out of credits", "› later draft"])?;
    tty.send("\x03")?;
    tty.expect(&["Ask anything"])?;
    tty.send("/retry\r")?;
    tty.expect(&["No failed request to retry"])?;
    stale.send("/retry\r")?;
    stale.expect(&["Session changed", "Ask anything"])?;
    assert_eq!(read_json(&path.join(".state/meta.json"))?["turn"], 2);
    assert_eq!(
        fs::read_to_string(path.join("messages.jsonl"))?
            .lines()
            .count(),
        1
    );
    stale.quit().await?;
    tty.quit().await
}

#[tokio::test]
async fn rejected_commands_return_to_the_editor() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    issuer.login(&sandbox, true, None).await?;
    fs::create_dir(sandbox.home.join("commands"))?;
    fs::write(sandbox.home.join("commands/check.md"), "Check $ARGUMENTS")?;
    let mut tty = terminal::Terminal::start(issuer.cli(&sandbox), 90, 25)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("y")?;
    tty.expect(&["Ask anything"])?;
    tty.send("/retry extra\r")?;
    tty.expect(&["Use /retry without text or images", "› /retry extra"])?;
    tty.send("\x03")?;
    tty.expect(&["Ask anything"])?;
    fs::rename(&sandbox.project, sandbox.dir.path().join("moved"))?;
    tty.send("/check before\r")?;
    tty.expect(&["No such file", "› /check before"])?;
    tty.send("\x03")?;
    tty.expect(&["Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn unpublished_draft_does_not_adopt_another_terminals_retry() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    fs::write(
        sandbox.home.join("config.json"),
        r#"{"request_max_retries":0}"#,
    )?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    socket.request().await?;
    let unavailable = json!({"type":"error","status":503,"error":{"message":"unavailable"}});
    socket.send(unavailable.clone()).await?;
    tty.expect(&["Use /retry", "Ask anything"])?;
    let mut cmd = issuer.cli(&sandbox);
    cmd.arg("-c");
    let mut second = terminal::Terminal::start(cmd, 80, 22)?;
    second.expect(&["Last request failed", "Ask anything"])?;
    second.send("other terminal\r")?;
    let mut socket = Responses::connect(&issuer).await?;
    socket.request().await?;
    socket.send(unavailable).await?;
    second.expect(&["unavailable", "Ask anything"])?;
    second.quit().await?;

    let path = only_session(&sandbox)?;
    let link = path.join("link");
    fs::hard_link(path.join("messages.jsonl"), &link)?;
    tty.send("unpublished\r")?;
    tty.expect(&["Invalid session history", "› unpublished"])?;
    tty.assert_absent("other terminal");
    fs::remove_file(link)?;
    tty.send("\x03")?;
    tty.expect(&["Ask anything"])?;
    tty.send("/retry\r")?;
    tty.expect(&["No failed request to retry", "Ask anything"])?;
    assert_eq!(read_json(&path.join(".state/meta.json"))?["turn"], 2);
    tty.quit().await
}

#[tokio::test]
async fn retry_isolated_from_followups_even_across_auth_refresh() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    fs::write(
        sandbox.home.join("config.json"),
        r#"{"request_max_retries":0}"#,
    )?;
    let (mut tty, mut socket) = question_session(&sandbox, &mut issuer).await?;
    let failed = socket.request().await?;
    socket
        .send(json!({"type":"error","status":503,"error":{"message":"unavailable"}}))
        .await?;
    tty.expect(&["Use /retry", "Ask anything"])?;
    tty.send("/retry\r")?;
    tty.expect(&["Esc stop"])?;
    tty.send("later message\r")?;
    tty.expect(&["Queued for the next model call"])?;
    issuer.reject_and_refresh().await?;
    let mut socket = Responses::connect(&issuer).await?;
    assert_eq!(socket.request().await?["input"], failed["input"]);
    socket.answer("Recovered").await?;
    assert!(
        socket.request().await?["input"]
            .to_string()
            .contains("later message")
    );
    socket.answer("Follow-up complete").await?;
    tty.expect(&["Follow-up complete", "Ask anything"])?;
    tty.quit().await
}

#[tokio::test]
async fn task_preview_failure_does_not_strand_a_published_request() -> Result<()> {
    let sandbox = Sandbox::new();
    let mut issuer = Issuer::new().await?;
    issuer.login(&sandbox, true, None).await?;
    let mut tty = terminal::Terminal::start(issuer.cli(&sandbox), 80, 21)?;
    tty.expect(&["Trust this folder?"])?;
    tty.send("n")?;
    tty.expect(&["Ask anything"])?;
    let path = only_session(&sandbox)?;
    fs::create_dir(path.join("task.md"))?;
    tty.send("save once\r")?;
    tty.expect(&["Could not save session details", "Esc stop"])?;
    let mut socket = Responses::connect(&issuer).await?;
    assert_eq!(
        socket.request().await?["input"]
            .to_string()
            .matches("save once")
            .count(),
        1
    );
    socket.answer("Saved once").await?;
    tty.expect(&["Saved once", "Ask anything"])?;
    tty.assert_absent("Restored unsent");
    assert_eq!(
        fs::read_to_string(path.join("messages.jsonl"))?
            .matches("save once")
            .count(),
        1
    );
    tty.quit().await
}
