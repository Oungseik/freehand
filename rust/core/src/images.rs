use crate::{Config, Session, directory, persist};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::Read,
    os::unix::fs::MetadataExt,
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
}

// Roll back only blobs created by this unpublished draft. Keep the descriptor
// until publication so a replacement at the same name is never our cleanup target.
#[derive(Default)]
pub(crate) struct DraftImages(Vec<(PathBuf, File)>);

impl DraftImages {
    pub(crate) fn store(&mut self, session: &Session, image: &Attachment) -> Result<String> {
        image_url(session, &image.0, None, Some(self))
    }

    pub(crate) fn commit(&mut self) {
        self.0.clear();
    }
}

impl Drop for DraftImages {
    fn drop(&mut self) {
        for (path, file) in &self.0 {
            if let Ok(saved) = file.metadata()
                && let Ok(current) = path.symlink_metadata()
                && saved.dev() == current.dev()
                && saved.ino() == current.ino()
            {
                let _ = fs::remove_file(path);
            }
        }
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

// Check framing before snapshotting or replaying bytes. Never decompress pixels.
fn mime(bytes: &[u8]) -> Result<&'static str> {
    let (kind, complete) = match bytes {
        [137, 80, 78, 71, 13, 10, 26, 10, rest @ ..] => ("image/png", complete_png(rest)),
        [255, 216, 255, ..] => {
            let end = bytes
                .windows(2)
                .position(|m| m == [0xff, 0xda])
                .and_then(|scan| bytes.get(scan + 8..));
            (
                "image/jpeg",
                end.is_some_and(|b| b.windows(2).any(|m| m == [0xff, 0xd9])),
            )
        }
        data if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") => {
            let frame = data.get(13..).and_then(|d| {
                d.iter()
                    .position(|b| *b == 0x2c)
                    .and_then(|i| d.get(i + 11..))
            });
            (
                "image/gif",
                frame.is_some_and(|d| d.windows(2).any(|m| m == b"\0;")),
            )
        }
        data if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") => {
            let size = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
            (
                "image/webp",
                size > 12
                    && size <= data.len() - 8
                    && matches!(&data[12..16], b"VP8 " | b"VP8L" | b"VP8X")
                    && u32::from_le_bytes(data[16..20].try_into().unwrap()) as usize <= size - 12,
            )
        }
        _ => bail!("Unsupported image format"),
    };
    ensure!(complete, "Incomplete or damaged image");
    Ok(kind)
}

fn complete_png(mut data: &[u8]) -> bool {
    if !data.starts_with(b"\0\0\0\rIHDR") {
        return false;
    }
    let mut pixels = false;
    while data.len() >= 12 {
        let len = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
        if len > data.len() - 12
            || crc32(&data[4..8 + len]).to_be_bytes() != data[8 + len..12 + len]
        {
            return false;
        }
        match &data[4..8] {
            b"IDAT" if len > 0 => pixels = true,
            b"IEND" => return pixels && len == 0,
            _ => (),
        }
        data = &data[12 + len..];
    }
    false
}

// PNG's IEEE CRC-32 covers the chunk type and payload, not the length.
fn crc32(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < table.len() {
            let mut c = i as u32;
            let mut bit = 0;
            while bit < 8 {
                c = (c >> 1) ^ if c & 1 != 0 { 0xedb88320 } else { 0 };
                bit += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    !bytes
        .iter()
        .fold(!0u32, |c, b| (c >> 8) ^ TABLE[(c as u8 ^ b) as usize])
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
    image_url(s, &data, expand.then_some(url), None).map(Some)
}

// Store new bytes as a private, content-addressed snapshot. Only expand an
// existing snapshot for the wire after checking it still matches its reference.
fn image_url(
    s: &Session,
    data: &[u8],
    existing: Option<&str>,
    draft: Option<&mut DraftImages>,
) -> Result<String> {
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
    if !crate::session::matches_file(&path, data) {
        let new = path
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        let file = persist(&path, data)?;
        if new && let Some(draft) = draft {
            draft.0.push((path, file));
        }
    }
    Ok(reference)
}

pub(crate) type RetryImages = HashMap<String, String>;

// Pin each verified image until the replay finishes. Building a request after
// a slow connection or token refresh must not read a different file.
pub(crate) fn retry_images(s: &Session) -> Result<RetryImages> {
    let mut images = RetryImages::new();
    for part in s
        .items
        .iter()
        .filter(|item| item["role"] == "user")
        .filter_map(|item| item["content"].as_array())
        .flatten()
    {
        if part["type"] == "input_image"
            && let Some(url) = image_ref(part)
            && !images.contains_key(url)
            && let Some(data) = snapshot(s, url, true)
                .context("Saved image missing or damaged. Restore it before retrying.")?
        {
            images.insert(url.to_owned(), data);
        }
    }
    Ok(images)
}

fn image_ref(part: &Value) -> Option<&str> {
    part["image_url"].as_str().or_else(|| part["path"].as_str())
}

pub fn convert(s: &Session, items: &mut [Value], expand: bool) -> bool {
    convert_with(items, |url| snapshot(s, url, expand))
}

pub(crate) fn expand_retry(images: &RetryImages, items: &mut [Value]) -> bool {
    convert_with(items, |url| Ok(images.get(url).cloned()))
}

fn convert_with(items: &mut [Value], resolve: impl Fn(&str) -> Result<Option<String>>) -> bool {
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
        let Some(url) = image_ref(part) else {
            continue;
        };
        match resolve(url) {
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

#[test]
fn clipboard_requires_complete_jpeg_gif_and_webp_containers() {
    // Small black pixels, encoded independently with ImageMagick.
    for encoded in [
        "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAMCAgICAgMCAgIDAwMDBAYEBAQEBAgGBgUGCQgKCgkICQkKDA8MCgsOCwkJDRENDg8QEBEQCgwSExIQEw8QEBD/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAACf/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AKp//2Q==",
        "R0lGODlhAQABAPAAAAAAAAAAACH5BAAAAAAALAAAAAABAAEAAAICRAEAOw==",
        "UklGRiQAAABXRUJQVlA4IBgAAAAwAQCdASoBAAEAAgA0JaQAA3AA/vv9UAA=",
    ] {
        let bytes = STANDARD.decode(encoded).unwrap();
        for end in 0..bytes.len() {
            assert!(
                Attachment::new(bytes[..end].to_vec()).is_err(),
                "accepted {end} of {} bytes",
                bytes.len()
            );
        }
        Attachment::new(bytes).unwrap();
    }
}
