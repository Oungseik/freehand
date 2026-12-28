use super::{Home, Record, Summary, item_record, transcript_snapshot};
use anyhow::{Context, Result, ensure};
use rustix::fs::OFlags;
use serde::Deserialize;
use std::{
    fs::File,
    io::{BufRead, BufReader, ErrorKind, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

impl Home {
    /// One result per conversation, in the same order as /resume. Only read
    /// message files after narrowing the list to the exact working directory.
    pub fn search(&self, cwd: &Path, query: &str) -> Result<Vec<(Summary, String)>> {
        let query = query.trim().to_lowercase();
        ensure!(!query.is_empty(), "Enter text to search for: /search TEXT");
        let mut results = Vec::new();
        for session in self.list(Some(cwd))? {
            let path = self.0.join("sessions").join(&session.id);
            // Don't let a damaged or concurrently removed chat hide other results.
            if let Ok(Some(preview)) = first_match(&path, &session.meter.transcript_sha, &query) {
                results.push((session, preview));
            }
        }
        Ok(results)
    }
}

fn regular_file(path: &Path) -> std::io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY).bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

// A flat projection lets serde_json skip command outputs instead of allocating
// and decoding them as strings, even when "type" is the last field.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    User,
    Assistant,
    Questions,
    Tool,
}

#[derive(Deserialize)]
struct Message {
    #[serde(rename = "type")]
    kind: Kind,
    text: Option<String>,
}

fn first_match(path: &Path, sha: &str, query: &str) -> Result<Option<String>> {
    let file = match regular_file(&path.join("messages.jsonl")) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // Recover only absent logs, never empty or damaged ones. Session::open
            // can replay interrupted tools, which a search must not do.
            let snapshot = transcript_snapshot(path, sha, |file| {
                let mut bytes = Vec::new();
                regular_file(file)?.read_to_end(&mut bytes)?;
                Ok(bytes)
            })?;
            let Some(snapshot) = snapshot else {
                return Ok(None);
            };
            return Ok(snapshot.items.iter().filter_map(item_record).find_map(
                |record| match record {
                    Record::User { text, .. } | Record::Assistant { text } => preview(&text, query),
                    _ => None,
                },
            ));
        }
        Err(e) => return Err(e.into()),
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut hit = None;
    // Keep checking the log after a match: a malformed tail prevents resume.
    while reader.read_line(&mut line)? != 0 {
        let msg: Message = serde_json::from_str(&line)?;
        if matches!(msg.kind, Kind::User | Kind::Assistant) {
            let text = msg.text.context("Missing message text")?;
            if hit.is_none() {
                hit = preview(&text, query);
            }
        }
        line.clear();
    }
    Ok(hit)
}

fn preview(text: &str, query: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let offset = lower.find(query)?;
    // A single source character can expand (İ -> i + combining dot). Map each
    // lowercase character back to its source index before picking the window.
    let index = if text.is_ascii() {
        offset
    } else {
        text.chars()
            .enumerate()
            .flat_map(|(i, c)| c.to_lowercase().map(move |_| i))
            .nth(lower[..offset].chars().count())?
    };
    let skip = index.saturating_sub(18);
    let mut result = if skip == 0 {
        String::new()
    } else {
        "…".to_owned()
    };
    let mut chars = text.chars().skip(skip);
    result.extend(
        chars
            .by_ref()
            .take(120)
            .map(|c| if c.is_control() { ' ' } else { c }),
    );
    if chars.next().is_some() {
        result.push('…');
    }
    Some(result)
}
