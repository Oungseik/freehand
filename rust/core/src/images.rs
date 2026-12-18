use crate::{Session, directory, write};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Read,
    path::PathBuf,
};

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
    let limit = s
        .config
        .option("image_max_bytes")
        .as_u64()
        .filter(|n| *n > 0)
        .unwrap_or(4_000_000)
        .min(20_000_000);
    let mut data = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= limit, "Image is too large");
    let kind = mime(&data)?;
    let id = format!("{:x}", Sha256::digest(&data));
    if expand {
        ensure!(
            url == format!("freehand-image:{id}"),
            "Image snapshot changed"
        );
        Ok(Some(format!(
            "data:{kind};base64,{}",
            STANDARD.encode(data)
        )))
    } else {
        directory(&root)?;
        if !root.join(&id).exists() {
            write(&root.join(&id), &data)?;
        }
        Ok(Some(format!("freehand-image:{id}")))
    }
}

fn parts(s: &Session, blocks: &mut [Value], expand: bool) {
    for part in blocks {
        if part["type"] != "input_image" {
            continue;
        }
        let Some(url) = part["image_url"].as_str().or_else(|| part["path"].as_str()) else {
            continue;
        };
        match snapshot(s, url, expand) {
            Ok(None) => (),
            Err(e) => {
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
}

pub fn convert(s: &Session, items: &mut [Value], expand: bool) {
    for item in items {
        if item["role"] == "user"
            && let Some(blocks) = item["content"].as_array_mut()
        {
            parts(s, blocks, expand);
        }
    }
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
