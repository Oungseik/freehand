//! The agent owns its session. Front ends consume the same typed events.
pub mod auth;
mod compaction;
pub mod config;
pub mod context;
pub mod engine;
mod hooks;
mod images;
mod meter;
pub mod questions;
pub mod session;
pub mod trace;

pub use config::{Config, Home, Overrides};
pub use engine::{Event, Prompt, Run, Status};
pub use freehand_shell::RestorePreview;
pub use images::Attachment;
pub use meter::Meter;
pub use session::{Record, Session, Summary};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
};

fn directory(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "Expected a directory at {}",
        path.display()
    );
    Ok(())
}

pub fn read_json(path: &Path) -> Result<Value> {
    serde_json::from_slice(
        &fs::read(path).with_context(|| format!("Cannot read {}", path.display()))?,
    )
    .with_context(|| format!("Invalid JSON in {}", path.display()))
}

fn settings(path: &Path) -> Result<Value> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(json!({})),
        Err(e) => return Err(e).with_context(|| format!("Cannot read {}", path.display())),
    };
    let data: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("Invalid JSON in {}", path.display()))?;
    ensure!(
        data.is_object(),
        "{} must contain a JSON object",
        path.display()
    );
    Ok(data)
}

fn lock(path: &Path) -> Result<File> {
    open_lock(path, true)
}

fn open_lock(path: &Path, create: bool) -> Result<File> {
    use rustix::fs::OFlags;
    // Check the opened descriptor, not a path that can change before open.
    // A substituted FIFO must not hang the CLI before the type check.
    let file = File::options()
        .create(create)
        .append(true)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY).bits() as i32)
        .open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "Expected a regular lock file at {}",
        path.display()
    );
    file.try_lock()
        .with_context(|| format!("Another process holds {}", path.display()))?;
    Ok(file)
}

fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    persist(path, bytes).map(drop)
}

fn persist(path: &Path, bytes: &[u8]) -> Result<File> {
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().context("Missing parent directory")?)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    Ok(tmp.persist(path)?)
}

fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut data = serde_json::to_vec_pretty(value)?;
    data.push(b'\n');
    Ok(data)
}

fn save(path: &Path, value: &impl Serialize) -> Result<()> {
    write(path, &encode(value)?)
}

pub fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}
