use freehand_shell::{BashArgs, Shell, ShellError};
use serde_json::json;
use std::{fs, path::Path, time::Duration};
use tempfile::tempdir;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

fn shell<'a>(workdir: &'a Path, session: &'a Path) -> Shell<'a> {
    Shell {
        workdir,
        session,
        timeout_s: 5,
        max_chars: 40000,
        policy: None,
    }
}

fn args(command: &str) -> BashArgs {
    BashArgs::parse(&json!({"command":command})).unwrap()
}

#[test]
fn rejects_invalid_tool_arguments() {
    for arg in [
        json!(null),
        json!({}),
        json!({"command": 3}),
        json!({"command":"echo","timeout_s":"tomorrow"}),
    ] {
        assert!(
            BashArgs::parse(&arg)
                .unwrap_err()
                .contains("nothing was run")
        );
    }
    for t in [json!(-1), json!(0), json!("86401")] {
        assert!(
            BashArgs::parse(&json!({"command":"echo","timeout_s":t}))
                .unwrap_err()
                .contains("1 and 86400")
        );
    }
    for t in [json!(" 10 "), json!(1.5), json!(null)] {
        assert!(BashArgs::parse(&json!({"command":"echo","timeout_s":t})).is_ok());
    }
}

#[tokio::test]
async fn mixes_streams_and_records_status_in_the_model_result() {
    let work = tempdir().unwrap();
    let session = tempdir().unwrap();
    let mut shell = shell(work.path(), session.path());
    let policy = json!({"inherit":"none", "set":{"GREETING":"hello","FREEHAND_SESSION":"wrong"}});
    shell.policy = Some(&policy);
    let log = shell.out_path(2, 3);
    assert!(log.ends_with("log/outputs/t002_c3.txt"));
    let cmd = args(
        r#"read -r x || printf '%s ' "$GREETING"; printf 'world' >&2; printf '!\n%s\n%s\n' "$PWD" "$FREEHAND_SESSION"; exec "$BASH" -c 'exit 7'"#,
    );
    let out = shell
        .run(&cmd, &log, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.exit_code, 7);
    assert!(!out.killed);
    let body = format!(
        "hello world!\n{}\n{}\n",
        work.path().display(),
        session.path().display()
    );
    assert!(
        out.result.starts_with(&format!("{body}[exit 7, ")),
        "{out:?}"
    );
    assert_eq!(
        fs::read_to_string(log).unwrap(),
        format!("$ {}\n{body}", cmd.command)
    );
}

#[tokio::test]
async fn preserves_raw_bytes_and_truncates_by_unicode_scalar() {
    let work = tempdir().unwrap();
    let mut shell = shell(work.path(), work.path());
    shell.max_chars = 5;
    let log = shell.out_path(1, 1);
    let out = shell
        .run(
            &args(r#"printf '🦀a\377bc語xy'"#),
            &log,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(out.result.starts_with(&format!(
        "🦀a\n…[3 chars truncated; full output: {}]…\n語xy\n[exit 0,",
        log.display()
    )));
    assert!(fs::read(log).unwrap().contains(&0xff));
}

#[tokio::test]
async fn launched_program_does_not_inherit_unrelated_children() {
    let work = tempdir().unwrap();
    let shell = shell(work.path(), work.path());
    // Programs that call wait(2) until ECHILD must not wait for Freehand.
    // Use shell builtins so the probe itself creates no child process.
    let cmd = args(r#"read -r children </proc/self/task/$$/children || :; [[ -z "$children" ]]"#);
    let out = shell
        .run(&cmd, &shell.out_path(1, 1), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.exit_code, 0, "{}", out.result);
}

#[tokio::test]
async fn timeout_kills_the_process_group() {
    let work = tempdir().unwrap();
    let shell = shell(work.path(), work.path());
    let cmd = BashArgs::parse(
        &json!({"command":"(sleep 1.3; echo too-late > marker) & wait","timeout_s":1}),
    )
    .unwrap();
    let out = shell
        .run(&cmd, &shell.out_path(1, 1), &CancellationToken::new())
        .await
        .unwrap();
    assert!(out.killed);
    assert_eq!(out.exit_code, -9);
    assert_eq!(out.result, "[killed after 1s timeout]");
    sleep(Duration::from_millis(550)).await;
    assert!(!work.path().join("marker").exists());
}

#[tokio::test]
async fn cancellation_stops_running_and_future_commands() {
    let work = tempdir().unwrap();
    let shell = shell(work.path(), work.path());
    let cancel = CancellationToken::new();
    let cmd = args("(sleep .3; echo too-late > marker) & touch ready; wait");
    let output = shell.out_path(1, 1);
    let (out, _) = tokio::join!(shell.run(&cmd, &output, &cancel), async {
        timeout(Duration::from_secs(3), async {
            while !work.path().join("ready").exists() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
    });
    assert!(matches!(out, Err(ShellError::Cancelled)));
    let out = shell
        .run(&args("touch marker"), &shell.out_path(1, 2), &cancel)
        .await;
    assert!(matches!(out, Err(ShellError::Cancelled)));
    sleep(Duration::from_millis(450)).await;
    assert!(!work.path().join("marker").exists());
}

#[tokio::test]
async fn detached_work_outlives_the_shell() {
    let work = tempdir().unwrap();
    let shell = shell(work.path(), work.path());
    let cmd = args(
        "for ((i=0;i<200;i++)); do if [[ -e go ]]; then echo ran > done; break; fi; sleep .01; done &",
    );
    let out = shell
        .run(&cmd, &shell.out_path(1, 1), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.exit_code, 0);
    fs::write(work.path().join("go"), "").unwrap();
    timeout(Duration::from_secs(3), async {
        while !work.path().join("done").exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
