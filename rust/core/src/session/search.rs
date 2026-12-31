use super::{Home, Record, Summary, item_record, transcript_snapshot};
use anyhow::{Context, Result, ensure};
use rustix::fs::OFlags;
use serde::Deserialize;
use std::{
    collections::HashMap,
    fs::{File, Metadata},
    io::{BufRead, BufReader, ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use unicode_segmentation::GraphemeCursor;

/// Owned by one terminal. Keep only message text, never command output, and
/// rebuild in activity order so deleted or out-of-scope sessions drop out.
#[derive(Default)]
pub struct SearchCache {
    logs: HashMap<PathBuf, Log>,
}

struct Log {
    meta: Metadata,
    texts: Box<[Box<str>]>,
    bytes: usize,
}

impl Home {
    /// One-shot CLI searches stream through the same reader without retaining text.
    pub fn search(&self, cwd: &Path, query: &str) -> Result<Vec<(Summary, String)>> {
        SearchCache::default().run(self, cwd, query, 0)
    }
}

impl SearchCache {
    pub fn search(
        &mut self,
        home: &Home,
        cwd: &Path,
        query: &str,
    ) -> Result<Vec<(Summary, String)>> {
        self.run(home, cwd, query, 16 * 1024 * 1024)
    }

    fn run(
        &mut self,
        home: &Home,
        cwd: &Path,
        query: &str,
        mut budget: usize,
    ) -> Result<Vec<(Summary, String)>> {
        let query = query.trim().to_lowercase();
        ensure!(!query.is_empty(), "Enter text to search for: /search TEXT");
        let mut results = Vec::new();
        let mut next = HashMap::new();
        // Always narrow to the current directory and refresh titles and ordering
        // before reading logs. A broken chat must not hide other results.
        for session in home.list(Some(cwd))? {
            let path = home.0.join("sessions").join(&session.id);
            let old = self.logs.remove(&path);
            let Ok((hit, log)) =
                first_match(&path, &session.meter.transcript_sha, &query, old, budget)
            else {
                continue;
            };
            if let Some(log) = log.filter(|l| l.bytes <= budget) {
                budget -= log.bytes;
                next.insert(path, log);
            }
            if let Some(preview) = hit {
                results.push((session, preview));
            }
        }
        self.logs = next;
        Ok(results)
    }
}

// Include identity and change time: atomic replacements and same-length edits
// can preserve both size and mtime.
fn unchanged(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

fn regular_file(path: &Path) -> std::io::Result<(File, Metadata)> {
    let file = File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY).bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok((file, meta))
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

fn first_match(
    path: &Path,
    sha: &str,
    query: &str,
    old: Option<Log>,
    budget: usize,
) -> Result<(Option<String>, Option<Log>)> {
    let history = path.join("messages.jsonl");
    let (file, meta) = match regular_file(&history) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // Never cache recovery: the active transcript or its last-good
            // copy may change independently while the log is absent.
            let snapshot = transcript_snapshot(path, sha, |file| {
                let mut bytes = Vec::new();
                regular_file(file)?.0.read_to_end(&mut bytes)?;
                Ok(bytes)
            })?;
            let hit = snapshot.and_then(|snapshot| {
                snapshot
                    .items
                    .iter()
                    .filter_map(item_record)
                    .find_map(|record| match record {
                        Record::User { text, .. } | Record::Assistant { text } => {
                            preview(&text, query)
                        }
                        _ => None,
                    })
            });
            return Ok((hit, None));
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(log) = old.filter(|l| unchanged(&l.meta, &meta)) {
        let hit = log.texts.iter().find_map(|text| preview(text, query));
        return Ok((hit, Some(log)));
    }
    let mut bytes = size_of::<Log>() + path.as_os_str().len();
    let mut texts = (bytes <= budget).then(Vec::new);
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
            // An oversized log still participates in this search, just not
            // in the cache. Never keep a partial projection.
            if let Some(saved) = &mut texts {
                bytes += size_of::<Box<str>>() + text.len();
                if bytes > budget {
                    texts = None;
                } else {
                    saved.push(text.into_boxed_str());
                }
            }
        }
        line.clear();
    }
    ensure!(
        unchanged(&meta, &history.symlink_metadata()?),
        "History changed during search"
    );
    Ok((
        hit,
        texts.map(|texts| Log {
            meta,
            texts: texts.into_boxed_slice(),
            bytes,
        }),
    ))
}

fn preview(text: &str, query: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let offset = lower.find(query)?;
    // Map lowercase characters back to source bytes (İ expands to i + a dot).
    let at = lower[..offset].chars().count();
    let skip = at.saturating_sub(18);
    let count = 120.max(at - skip + query.chars().count());
    let (start, end) = if text.is_ascii() {
        (skip, (skip + count).min(text.len()))
    } else {
        let mut window = text
            .char_indices()
            .flat_map(|(i, c)| c.to_lowercase().map(move |_| (i, i + c.len_utf8())))
            .skip(skip)
            .take(count);
        let first = window.next()?;
        let last = window.last().unwrap_or(first);
        // Start inside each edge glyph and step outwards. Avoid segmenting
        // the entire message just to find the two nearest boundaries.
        let start = GraphemeCursor::new(first.1, text.len(), true)
            .prev_boundary(text, 0)
            .ok()??;
        let end = GraphemeCursor::new(last.0, text.len(), true)
            .next_boundary(text, 0)
            .ok()??;
        (start, end)
    };
    let mut result = String::with_capacity(end - start + 6);
    if start > 0 {
        result.push('…');
    }
    result.extend(
        text[start..end]
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c }),
    );
    if end < text.len() {
        result.push('…');
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::{fs, io::Write, os::unix::fs::symlink};

    #[test]
    fn cache_rechecks_replaced_damaged_and_out_of_scope_logs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = Home(dir.path().into());
        let path = dir.path().join("sessions/chat");
        fs::create_dir_all(&path)?;
        fs::write(
            path.join("session.json"),
            r#"{"title":"test","cwd":"/project"}"#,
        )?;
        let cwd = Path::new("/project");
        let log = path.join("messages.jsonl");
        let body = |text: &str| format!(r#"{{"type":"user","text":"{text}"}}"#);
        fs::write(&log, body("alpha"))?;
        let mut cache = SearchCache::default();
        assert_eq!(cache.search(&home, cwd, "alpha")?.len(), 1);
        assert_eq!(cache.logs.len(), 1);
        let replacement = path.join("replacement");
        fs::write(&replacement, body("bravo"))?;
        File::open(&replacement)?.set_modified(log.metadata()?.modified()?)?;
        fs::rename(&replacement, &log)?;
        assert!(cache.search(&home, cwd, "alpha")?.is_empty());
        assert_eq!(cache.search(&home, cwd, "bravo")?.len(), 1);
        File::options().append(true).open(&log)?.write_all(b"\n{")?;
        assert!(cache.search(&home, cwd, "bravo")?.is_empty());
        assert!(cache.logs.is_empty());
        fs::write(&log, body("fixed"))?;
        assert_eq!(cache.search(&home, cwd, "fixed")?.len(), 1);
        fs::rename(&log, &replacement)?;
        symlink(&replacement, &log)?;
        assert!(cache.search(&home, cwd, "fixed")?.is_empty());
        fs::remove_file(&log)?;
        fs::write(
            path.join("transcript.json"),
            r#"[{"role":"user","content":"legacy"}]"#,
        )?;
        assert_eq!(cache.search(&home, cwd, "legacy")?.len(), 1);
        assert!(cache.logs.is_empty());
        fs::rename(&replacement, &log)?;
        assert_eq!(cache.search(&home, cwd, "fixed")?.len(), 1);
        assert!(cache.search(&home, &cwd.join("sub"), "fixed")?.is_empty());
        assert!(cache.logs.is_empty());
        Ok(())
    }

    #[test]
    fn limited_cache_skips_whole_logs_without_losing_late_hits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = Home(dir.path().into());
        let cwd = Path::new("/project");
        for id in ["one", "two", "large"] {
            let path = home.0.join("sessions").join(id);
            fs::create_dir_all(&path)?;
            fs::write(
                path.join("session.json"),
                r#"{"title":"test","cwd":"/project"}"#,
            )?;
            let mut log = File::create(path.join("messages.jsonl"))?;
            let text = "x".repeat(if id == "large" { 8192 } else { 3000 });
            writeln!(log, r#"{{"type":"user","text":"{text}"}}"#)?;
            writeln!(
                log,
                r#"{{"type":"tool","result":"{}"}}"#,
                "private".repeat(1024)
            )?;
            writeln!(log, r#"{{"type":"assistant","text":"tail"}}"#)?;
        }
        // Enough space for either small conversation, not both.
        let mut cache = SearchCache::default();
        assert!(cache.run(&home, cwd, "private", 4096)?.is_empty());
        assert_eq!(cache.logs.len(), 1);
        assert_eq!(cache.run(&home, cwd, "TAIL", 4096)?.len(), 3);
        assert_eq!(cache.logs.len(), 1);
        Ok(())
    }

    #[test]
    fn preview_edges_never_split_graphemes() {
        for glyph in ["e\u{301}", "✈️", "👩🏽‍💻", "🇲🇲"] {
            let text = format!("head{glyph}{}find", "a".repeat(17));
            let left = preview(&text, "find").unwrap();
            assert!(left.contains(glyph), "{left:?}");
            let text = format!("find{}{glyph}tail", "b".repeat(115));
            let right = preview(&text, "find").unwrap();
            assert!(right.ends_with(&format!("{glyph}…")), "{right:?}");
        }
    }

    #[test]
    fn preview_keeps_the_whole_match_after_expanding_lowercase() {
        for needle in ["Abc123".repeat(34), "İx".repeat(70)] {
            let text = format!("{}\n{needle}{}", "İ".repeat(60), "x".repeat(150));
            let hit = preview(&text, &needle.to_lowercase()).unwrap();
            assert!(
                hit.starts_with('…') && hit.ends_with('…') && hit.contains(&needle),
                "{hit}"
            );
            assert!(!hit.contains('\n'));
        }
    }
}
