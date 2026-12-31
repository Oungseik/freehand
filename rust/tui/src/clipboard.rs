//! Write plain text and read only explicitly requested image formats.
use anyhow::{Context, Result, bail, ensure};
use std::{env, io::ErrorKind, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

// Bound both the list of advertised types and the image itself. Dropping the
// future on timeout or session change also stops a blocked clipboard helper.
async fn read(program: &str, args: &[&str], what: &str, limit: u64) -> Result<Option<Vec<u8>>> {
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        other => other.with_context(|| format!("Could not start {program}"))?,
    };
    let mut data = Vec::new();
    let stdout = child.stdout.take().context("No clipboard output")?;
    stdout.take(limit + 1).read_to_end(&mut data).await?;
    if data.len() as u64 > limit {
        bail!("{what} is too large (limit: {limit} bytes)");
    }
    let status = child.wait().await?;
    ensure!(status.success(), "{program} could not read the clipboard");
    ensure!(!data.is_empty(), "No image on the clipboard");
    Ok(Some(data))
}

async fn image(limit: u64) -> Result<Vec<u8>> {
    let wayland = ("WAYLAND_DISPLAY", "wl-paste", &["--list-types"][..]);
    let targets = ["-selection", "clipboard", "-t", "TARGETS", "-o"];
    let x11 = ("DISPLAY", "xclip", &targets[..]);
    let mut has_display = false;
    for (display, program, list) in [wayland, x11] {
        if env::var_os(display).is_none_or(|name| name.is_empty()) {
            continue;
        }
        has_display = true;
        let Some(types) = read(program, list, "Clipboard format list", 65536).await? else {
            continue;
        };
        let types = String::from_utf8_lossy(&types);
        let kind = ["image/png", "image/jpeg", "image/webp", "image/gif"]
            .into_iter()
            .find(|mime| types.split_ascii_whitespace().any(|t| t == *mime))
            .context("No supported image on the clipboard")?;
        let args: &[&str] = if program == "wl-paste" {
            &["--no-newline", "--type", kind]
        } else {
            &["-selection", "clipboard", "-t", kind, "-o"]
        };
        return read(program, args, "Image", limit)
            .await?
            .context("Clipboard unavailable");
    }
    ensure!(
        has_display,
        "Clipboard unavailable. No Wayland or X11 display."
    );
    bail!("Clipboard unavailable. Install wl-clipboard (Wayland) or xclip (X11).")
}

pub(super) async fn paste(limit: u64) -> Result<Vec<u8>> {
    timeout(Duration::from_secs(2), image(limit))
        .await
        .context("Clipboard read timed out")?
}

/// Copy a reply or a selection without blocking the terminal event loop.
pub async fn copy_text(data: &str) -> Result<()> {
    timeout(Duration::from_secs(2), write(data))
        .await
        .context("Clipboard write timed out")?
}

async fn write(data: &str) -> Result<()> {
    for (program, args) in [
        ("wl-copy", vec![]),
        ("xclip", vec!["-selection", "clipboard"]),
    ] {
        let Ok(mut child) = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        else {
            continue;
        };
        // A helper for another display may exit before reading even one byte.
        let written = child
            .stdin
            .take()
            .context("No clipboard input")?
            .write_all(data.as_bytes())
            .await;
        if child.wait().await?.success() && written.is_ok() {
            return Ok(());
        }
    }
    bail!("Clipboard unavailable. Install wl-clipboard or xclip.")
}
