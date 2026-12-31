//! Linux execution of Freehand's one tool and per-turn file checkpoints.
#![feature(process_setsid)]

mod environment;
mod snapshots;

pub use snapshots::{
    Checkpoint, RestorePreview, SnapshotCleanup, Snapshots, Turn as SnapshotSegment,
    collect_snapshots,
};

use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::{
        fs::FileExt,
        process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::ExitStatus,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;
use thiserror::Error;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

pub struct Shell<'a> {
    pub workdir: &'a Path,
    pub session: &'a Path,
    pub timeout_s: u64,
    pub max_chars: usize,
    pub policy: Option<&'a Value>,
}

#[derive(Debug)]
pub struct BashArgs {
    pub command: String,
    timeout_s: Option<u64>,
}

impl BashArgs {
    pub fn parse(value: &Value) -> Result<Self, String> {
        if !value.is_object() {
            return Err("bash: arguments must be a JSON object; nothing was run".into());
        }
        let command = value["command"].as_str().ok_or_else(|| {
            let args: String = value.to_string().chars().take(500).collect();
            format!(
                "bash: missing or invalid argument(s) command; nothing was run. Received: {args}"
            )
        })?;
        let timeout_s = match &value["timeout_s"] {
            Value::Null => None,
            t => {
                let secs = match t {
                    Value::String(s) if s.trim().bytes().all(|b| b.is_ascii_digit()) => {
                        s.trim().parse().ok()
                    }
                    _ => t.as_f64(),
                }
                .ok_or("bash: timeout_s must be a number of seconds; nothing was run")?
                .trunc();
                if !(1.0..=86400.0).contains(&secs) {
                    return Err(invalid_timeout(secs));
                }
                Some(secs as u64)
            }
        };
        Ok(Self {
            command: command.into(),
            timeout_s,
        })
    }
}

fn invalid_timeout(value: impl std::fmt::Display) -> String {
    format!(
        "bash: timeout_s must be between 1 and 86400 seconds, got {value}; the command was not run"
    )
}

#[derive(Debug)]
pub struct Outcome {
    pub result: String,
    pub exit_code: i32,
    pub killed: bool,
    pub duration: Duration,
}

#[derive(Debug, Error)]
pub enum ShellError {
    #[error("command cancelled")]
    Cancelled,
    #[error("{0}")]
    Invalid(String),
    #[error("bash: the tool call failed ({0})")]
    Io(#[from] io::Error),
}

// Kill children if the future itself is dropped. After wait(), id() is None,
// so a successful command can leave a background job running.
struct Job(Child);

impl Job {
    fn spawn(cmd: &mut Command) -> io::Result<Self> {
        cmd.as_std_mut().setsid(true);
        Ok(Self(cmd.kill_on_drop(true).spawn()?))
    }

    fn stop(&self) {
        if let Some(id) = self.0.id().and_then(|id| Pid::from_raw(id as i32)) {
            let _ = kill_process_group(id, Signal::KILL);
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop();
    }
}

// The reader belongs to the new process group. Even SIGKILL closes the only
// writer in Freehand; `kill 0` cannot race with reuse of a saved numeric PID.
// Start the reader from a short-lived subshell so the program we exec does
// not inherit it as a child and deadlock on wait(2).
const GUARD: &str = r#"
exec 3<&0
(
    ( read -r finished <&3 || kill -KILL 0 ) >/dev/null 2>&1 &
)
exec 3<&-
exec "$@" <"$0"
"#;

pub struct ShellJob {
    pub command: Command,
    finished: io::PipeWriter,
}

impl ShellJob {
    pub fn new(shell: &Path, input: &Path) -> io::Result<Self> {
        let (reader, finished) = io::pipe()?;
        let mut command = Command::new(shell);
        command.as_std_mut().arg0("sh");
        command
            .args(["-c", GUARD])
            .arg(input)
            .arg(shell)
            .stdin(reader);
        Ok(Self { command, finished })
    }

    /// Timeout and cancellation kill the group. A completed job can leave
    /// background work running, so release its guard before closing the pipe.
    pub async fn run(
        mut self,
        limit: Duration,
        cancel: &CancellationToken,
    ) -> Result<(ExitStatus, bool), ShellError> {
        if cancel.is_cancelled() {
            return Err(ShellError::Cancelled);
        }
        let mut job = Job::spawn(&mut self.command)?;
        tokio::select! {
            status = job.0.wait() => {
                let status = status?;
                let _ = self.finished.write_all(b"done\n");
                return Ok((status, false));
            },
            _ = cancel.cancelled() => (),
            _ = tokio::time::sleep(limit) => (),
        }
        job.stop();
        let status = job.0.wait().await?;
        if cancel.is_cancelled() {
            return Err(ShellError::Cancelled);
        }
        Ok((status, true))
    }
}

impl Shell<'_> {
    pub fn out_path(&self, turn: u64, call: usize) -> PathBuf {
        self.session
            .join("log/outputs")
            .join(format!("t{turn:03}_c{call}.txt"))
    }

    pub async fn run(
        &self,
        args: &BashArgs,
        output: &Path,
        cancel: &CancellationToken,
    ) -> Result<Outcome, ShellError> {
        if cancel.is_cancelled() {
            return Err(ShellError::Cancelled);
        }
        let timeout = args.timeout_s.unwrap_or(self.timeout_s);
        if !(1..=86400).contains(&timeout) {
            return Err(ShellError::Invalid(invalid_timeout(timeout)));
        }
        let shell = which::which("bash")
            .or_else(|_| which::which("sh"))
            .map_err(|e| ShellError::Invalid(format!("bash: {e}")))?;
        let env = environment::filter(std::env::vars_os(), self.policy)?;
        fs::create_dir_all(self.workdir)?;
        let parent = output
            .parent()
            .ok_or_else(|| io::Error::other("invalid output path"))?;
        fs::create_dir_all(parent)?;
        let mut file = NamedTempFile::new_in(parent)?
            .persist_noclobber(output)
            .map_err(|e| e.error)?;
        writeln!(file, "$ {}", args.command)?;

        // A shared file preserves stdout/stderr ordering and lets a detached
        // job inherit the descriptors without holding a captured pipe open.
        let mut job = ShellJob::new(&shell, Path::new("/dev/null"))?;
        let start = Instant::now();
        job.command
            .arg("-lc")
            .arg(&args.command)
            .current_dir(self.workdir)
            .env_clear()
            .envs(env)
            .env("FREEHAND_SESSION", self.session)
            .stdout(file.try_clone()?)
            .stderr(file.try_clone()?);
        let (status, killed) = job.run(Duration::from_secs(timeout), cancel).await?;
        if cancel.is_cancelled() {
            return Err(ShellError::Cancelled);
        }
        let duration = start.elapsed();
        let exit_code = status
            .code()
            .unwrap_or_else(|| -status.signal().unwrap_or(1));
        let body = read_output(&file, output, &args.command, self.max_chars)?;
        let mut result = String::new();
        if !body.trim().is_empty() {
            result.push_str(body.trim_end_matches('\n'));
            result.push('\n');
        }
        if killed {
            result.push_str(&format!("[killed after {timeout}s timeout]"));
        } else {
            result.push_str(&format!(
                "[exit {exit_code}, {:.1}s]",
                duration.as_secs_f64()
            ));
        }
        Ok(Outcome {
            result,
            exit_code,
            duration,
            killed,
        })
    }
}

fn read_output(file: &File, path: &Path, command: &str, max_chars: usize) -> io::Result<String> {
    const HALF: usize = 2_000_000;
    let size = file.metadata()?.len();
    let raw = if size <= (2 * HALF) as u64 {
        let mut bytes = vec![0; size as usize];
        file.read_exact_at(&mut bytes, 0)?;
        bytes
    } else {
        let mut bytes = vec![0; HALF];
        file.read_exact_at(&mut bytes, 0)?;
        let omitted = size - (2 * HALF) as u64;
        write!(
            bytes,
            "\n…[{omitted} bytes omitted here; full output: {}]…\n",
            path.display()
        )?;
        let start = bytes.len();
        bytes.resize(start + HALF, 0);
        file.read_exact_at(&mut bytes[start..], size - HALF as u64)?;
        bytes
    };
    let decoded = String::from_utf8_lossy(&raw);
    let body = decoded
        .strip_prefix(&format!("$ {command}\n"))
        .unwrap_or(&decoded);
    let count = body.chars().count();
    if max_chars == 0 || count <= max_chars {
        return Ok(body.into());
    }
    let left = max_chars / 2;
    let head: String = body.chars().take(left).collect();
    let tail: String = body.chars().skip(count - (max_chars - left)).collect();
    Ok(format!(
        "{head}\n…[{} chars truncated; full output: {}]…\n{tail}",
        count - max_chars,
        path.display()
    ))
}
