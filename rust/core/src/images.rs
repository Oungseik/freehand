use crate::{Config, Session, directory, write};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Read,
    path::PathBuf,
};

/// In-memory image. Never include clipboard contents in debug output.
#[derive(PartialEq, Eq)]
pub struct Attachment(Vec<u8>);

impl std::fmt::Debug for Attachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Attachment({} bytes)", self.0.len())
    }
}

impl Attachment {
    pub fn new(bytes: Vec<u8>) -> Result<Self> {
        mime(&bytes)?;
        Ok(Self(bytes))
    }

    pub(crate) fn store(&self, session: &Session) -> Result<String> {
        image_url(session, &self.0, None)
    }
}

impl Config {
    pub fn image_limit(&self) -> u64 {
        self.option("image_max_bytes")
            .as_u64()
            .filter(|n| *n > 0)
            .unwrap_or(4_000_000)
            .min(20_000_000)
    }
}

fn mime(bytes: &[u8]) -> Result<&'static str> {
    match bytes {
        [137, 80, 78, 71, 13, 10, 26, 10, ..] => Ok("image/png"),
        [255, 216, 255, ..] => Ok("image/jpeg"),
        data if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") => Ok("image/gif"),
        data if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") => Ok("image/webp"),
        _ => bail!("Unsupported image format"),
    }
}

fn snapshot(s: &Session, url: &str, expand: bool) -> Result<Option<String>> {
    let root = s.path.join("image-blobs");
    let path = if let Some(hash) = url.strip_prefix("freehand-image:") {
        if !expand {
            return Ok(None);
        }
        ensure!(
            hash.len() == 64
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
                && !root.is_symlink()
                && !root.join(hash).is_symlink(),
            "Invalid image snapshot"
        );
        root.join(hash)
    } else {
        if expand
            || url.starts_with("data:")
            || url.starts_with("http:")
            || url.starts_with("https:")
        {
            return Ok(None);
        }
        let path = if url.starts_with("file:") {
            reqwest::Url::parse(url)?
                .to_file_path()
                .ok()
                .context("Invalid file URL")?
        } else {
            PathBuf::from(url)
        };
        let cwd = s.config.workdir.canonicalize()?;
        let path = cwd.join(path).canonicalize()?;
        ensure!(
            path.starts_with(cwd)
                || path.starts_with("/tmp")
                || path.starts_with(std::env::temp_dir())
                || path.starts_with(s.path.join("images")),
            "Image outside working, attachment or temporary directories"
        );
        path
    };
    ensure!(path.is_file(), "Image is not a regular file");
    let limit = s.config.image_limit();
    let mut data = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut data)?;
    image_url(s, &data, expand.then_some(url)).map(Some)
}

// Store new bytes as a private, content-addressed snapshot. Only expand an
// existing snapshot for the wire after checking it still matches its reference.
fn image_url(s: &Session, data: &[u8], existing: Option<&str>) -> Result<String> {
    ensure!(
        data.len() as u64 <= s.config.image_limit(),
        "Image is too large"
    );
    let kind = mime(data)?;
    let id = format!("{:x}", Sha256::digest(data));
    let reference = format!("freehand-image:{id}");
    if let Some(url) = existing {
        ensure!(url == reference, "Image snapshot changed");
        return Ok(format!("data:{kind};base64,{}", STANDARD.encode(data)));
    }
    let root = s.path.join("image-blobs");
    directory(&root)?;
    let path = root.join(id);
    if !path.exists() {
        write(&path, data)?;
    }
    Ok(reference)
}

pub fn convert(s: &Session, items: &mut [Value], expand: bool) -> bool {
    let parts = items
        .iter_mut()
        .filter(|item| item["role"] == "user")
        .filter_map(|item| item.get_mut("content")?.as_array_mut())
        .flatten();
    let mut complete = true;
    for part in parts {
        if part["type"] != "input_image" {
            continue;
        }
        let Some(url) = part["image_url"].as_str().or_else(|| part["path"].as_str()) else {
            continue;
        };
        match snapshot(s, url, expand) {
            Ok(None) => (),
            Err(e) => {
                complete = false;
                *part = json!({"type":"input_text","text":format!("[harness] image not sent: {e}")})
            }
            Ok(Some(url)) => {
                part["image_url"] = json!(url);
                if let Some(obj) = part.as_object_mut() {
                    obj.remove("path");
                }
            }
        }
    }
    complete
}

pub fn copy_blobs(src: &Session, dest: &Session) -> Result<()> {
    let path = src.path.join("image-blobs");
    if !path.is_dir() || path.is_symlink() {
        return Ok(());
    }
    let target = dest.path.join("image-blobs");
    directory(&target)?;
    for item in fs::read_dir(path)? {
        let item = item?;
        if item.file_type()?.is_file() {
            fs::copy(item.path(), target.join(item.file_name()))?;
        }
    }
    Ok(())
}
