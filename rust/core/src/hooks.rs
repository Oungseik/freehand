use crate::Session;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    io::{Read, Seek, Write},
    time::Duration,
};
use tokio::{process::Command, time::timeout};

/// Commands come exclusively from the user's settings. Fail closed for a broken pre-hook.
pub async fn invoke(session: &Session, event: &str, mut body: Value) -> Result<()> {
    let settings = session.home.settings()?;
    let specs = &settings["hooks"][event];
    let list = specs
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(specs));
    body["session"] = json!(session.id);
    body["cwd"] = json!(session.config.workdir);
    body["event"] = json!(event);
    for spec in list {
        let Some(cmd) = spec
            .as_str()
            .or_else(|| spec["command"].as_str())
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let secs = spec["timeout_s"].as_f64().unwrap_or(15.).clamp(1., 120.);
        let mut stdin = tempfile::tempfile()?;
        writeln!(stdin, "{body}")?;
        stdin.rewind()?;
        let mut stdout = tempfile::tempfile()?;
        let mut stderr = tempfile::tempfile()?;
        let mut hook = Command::new("sh");
        hook.args(["-c", cmd])
            .current_dir(&session.config.workdir)
            .stdin(stdin)
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?)
            .kill_on_drop(true);
        let status = timeout(Duration::from_secs_f64(secs), hook.status())
            .await
            .context("hook timed out")??;
        if !status.success() && event == "pre_bash" {
            for file in [&mut stderr, &mut stdout] {
                file.rewind()?;
                let mut data = Vec::new();
                file.take(65536).read_to_end(&mut data)?;
                let reason = String::from_utf8_lossy(&data);
                if !reason.trim().is_empty() {
                    bail!("{}", reason.trim().chars().take(1000).collect::<String>());
                }
            }
            bail!("hook exited with {status}");
        }
    }
    Ok(())
}
