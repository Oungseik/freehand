pub(crate) mod rewind;
mod search;
mod tools;
pub use search::SearchCache;
pub(crate) use tools::Journal;

use crate::{
    Config, Home, Meter, config::ConversationPreferences, context::Project, directory, encode,
    lock, read_json, save, write,
};
use anyhow::{Context, Result, ensure};
use chrono::Local;
use freehand_shell::{SnapshotCleanup, Snapshots};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct Summary {
    pub id: String,
    pub cwd: PathBuf,
    pub title: String,
    /// None for an unmarked session, an empty string for a bookmark without a note.
    pub bookmark: Option<String>,
    /// Last user prompt, or the best available conversation time for legacy chats.
    pub activity: f64,
    /// Last metadata update, used by usage statistics.
    pub updated: f64,
    pub meter: Meter,
}

impl Summary {
    // A shared shell command can create a conversation before the first model turn.
    pub fn can_resume(&self) -> bool {
        self.meter.turn > 0 || self.title != "(untitled)" || self.bookmark.is_some()
    }
}

fn no_images(count: &usize) -> bool {
    *count == 0
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    Questions {
        description: String,
        result: String,
    },
    User {
        text: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        literal: bool,
        #[serde(default, skip_serializing_if = "no_images")]
        images: usize,
    },
    Assistant {
        text: String,
    },
    Tool {
        command: String,
        description: String,
        result: String,
    },
}

// The original may itself contain an unvalidated edit. Keep the two rollback
// points independent, and remember where later queued prompts begin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PendingCompaction {
    archive: String,
    compacted_len: usize,
}

#[derive(Clone)]
pub struct Session {
    pub home: Home,
    pub id: String,
    pub path: PathBuf,
    pub config: Config,
    pub meter: Meter,
    pub items: Vec<Value>,
    // Only populated while validating an edit; persisted in transcript.last_good.json.
    edit_backup: Option<Vec<Value>>,
    pub history: Vec<Record>,
    pub interactive: bool,
    pub(crate) preferences: ConversationPreferences,
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

// A repeated save may skip a write only if the private file is still intact.
// Hooks and tools can remove or replace either copy between saves.
pub(crate) fn matches_file(path: &Path, data: &[u8]) -> bool {
    let Ok(meta) = path.symlink_metadata() else {
        return false;
    };
    if !meta.is_file()
        || meta.len() != data.len() as u64
        || meta.nlink() != 1
        || meta.mode() & 0o7777 != 0o600
    {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut buf = [0; 16 * 1024];
    data.chunks(buf.len()).all(|chunk| {
        let part = &mut buf[..chunk.len()];
        file.read_exact(part).is_ok() && part == chunk
    })
}

#[derive(Serialize)]
struct Transcript<'a> {
    items: &'a [Value],
}

fn parse_items(bytes: &[u8]) -> Result<Vec<Value>> {
    let mut json: Value = serde_json::from_slice(bytes)?;
    let items = if json.is_array() {
        json
    } else {
        json.get_mut("items")
            .context("Expected transcript items")?
            .take()
    };
    let items = match items {
        Value::Array(items) => items,
        other => serde_json::from_value(other).context("Expected a list of transcript items")?,
    };
    ensure!(
        items.iter().all(Value::is_object),
        "Each transcript item must be an object"
    );
    Ok(items)
}

struct TranscriptSnapshot {
    items: Vec<Value>,
    sha: String,
    restored: bool,
}

// Unvalidated edits must not replace the last known good context, including
// when reconstructing a legacy chat for a read-only search.
fn transcript_snapshot(
    path: &Path,
    expected: &str,
    read: impl Fn(&Path) -> std::io::Result<Vec<u8>>,
) -> Result<Option<TranscriptSnapshot>> {
    let transcript = path.join("transcript.json");
    let active = transcript
        .try_exists()?
        .then(|| read(&transcript))
        .transpose()?;
    let sha = active.as_deref().map(digest);
    if sha.as_deref() != Some(expected) {
        let good = path.join(".state/transcript.last_good.json");
        if good.try_exists()? {
            let bytes = read(&good)?;
            return Ok(Some(TranscriptSnapshot {
                items: parse_items(&bytes)?,
                sha: digest(&bytes),
                restored: true,
            }));
        }
    }
    let Some((bytes, sha)) = active.zip(sha) else {
        return Ok(None);
    };
    Ok(Some(TranscriptSnapshot {
        items: parse_items(&bytes)?,
        sha,
        restored: false,
    }))
}

// Read-only lookups must neither discard sessions with broken metadata nor
// modify their files. Preserve the original bytes before a locked writer
// replaces them. An I/O failure is not evidence of malformed counters.
fn read_meta(state: &Path, preserve: bool) -> Result<(Meter, bool)> {
    let bytes = match fs::read(state.join("meta.json")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Meter::default(), true)),
        Err(e) => return Err(e.into()),
    };
    let data = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(Value::is_object);
    if let Some(data) = &data
        && let Ok(meter) = Meter::deserialize(data)
    {
        return Ok((meter, data.get("turn").is_none()));
    }
    if preserve {
        write(
            &state.join(format!("meta.damaged-{}.json", digest(&bytes))),
            &bytes,
        )?;
    }
    // A malformed counter need not erase a valid pending rewrite or usage
    // checkpoint. Keep independently readable fields in an otherwise valid object.
    let mut data = data.unwrap_or_else(|| json!({}));
    data.as_object_mut()
        .unwrap()
        .retain(|key, value| Meter::deserialize(json!({(key):value})).is_ok());
    Ok((serde_json::from_value(data)?, true))
}

fn get_meter(home: &Home, id: &str, path: &Path, preserve: bool) -> Result<(Meter, bool)> {
    let (mut meter, recover) = read_meta(&path.join(".state"), preserve)?;
    if recover {
        // A shell can create its output before the next metadata write. The
        // request trace also covers turns without a command or a final reply.
        let mut turn = crate::trace::last_turn(home, id)?;
        let outputs = path.join("log/outputs");
        if outputs.try_exists()? {
            for entry in fs::read_dir(outputs)? {
                let name = entry?.file_name();
                if let Some((n, call)) = name
                    .to_str()
                    .and_then(|s| s.strip_prefix('t'))
                    .and_then(|s| s.strip_suffix(".txt"))
                    .and_then(|s| s.split_once("_c"))
                    && call.parse::<usize>().is_ok()
                    && let Ok(n) = n.parse::<u64>()
                {
                    turn = turn.max(n);
                }
            }
        }
        meter.turn = meter.turn.max(turn);
    }
    Ok((meter, recover))
}

// Before per-prompt timestamps, the log time is the best approximation
// available without reading message bodies. Ignore links and empty logs.
fn conversation_time(path: &Path) -> Option<f64> {
    ["messages.jsonl", "transcript.json"]
        .into_iter()
        .find_map(|name| {
            let meta = path.join(name).symlink_metadata().ok()?;
            if !meta.is_file() || meta.len() == 0 {
                return None;
            }
            let age = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
            Some(age.as_secs_f64())
        })
}

impl Home {
    pub fn list(&self, cwd: Option<&Path>) -> Result<Vec<Summary>> {
        self.summaries(cwd, "", None)
    }

    pub fn bookmarks(&self, cwd: Option<&Path>, query: &str) -> Result<Vec<Summary>> {
        self.summaries(cwd, "", Some(&query.to_lowercase()))
    }

    fn summaries(
        &self,
        cwd: Option<&Path>,
        prefix: &str,
        bookmark_query: Option<&str>,
    ) -> Result<Vec<Summary>> {
        let mut rows = vec![];
        for dir in fs::read_dir(self.0.join("sessions"))? {
            let entry = dir?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(id) = name.to_str() else {
                continue;
            };
            if !id.starts_with(prefix) || !valid_id(id) {
                continue;
            }
            let path = entry.path();
            let info = path.join("session.json");
            let Ok(data) = read_json(&info) else {
                continue;
            };
            let Some(folder) = data["cwd"].as_str().map(PathBuf::from) else {
                continue;
            };
            if cwd.is_some_and(|c| c != folder) {
                continue;
            }
            let title = data["title"].as_str().unwrap_or("(untitled)");
            let bookmark = (data["bookmarked"] == true)
                .then(|| data["bookmark_note"].as_str().unwrap_or_default());
            // Filter on session.json before opening usage metadata or recovery logs.
            if let Some(query) = bookmark_query {
                let Some(note) = bookmark else { continue };
                if !query.is_empty()
                    && !title.to_lowercase().contains(query)
                    && !note.to_lowercase().contains(query)
                {
                    continue;
                }
            }
            let modified = fs::metadata(path.join(".state/meta.json"))
                .or_else(|_| info.metadata())?
                .modified()?;
            let updated = modified
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64();
            let Ok((meter, _)) = get_meter(self, id, &path, false) else {
                continue;
            };
            if meter.turn == 0 && !path.join("transcript.json").exists() && data["title"].is_null()
            {
                continue;
            }
            let activity = meter
                .rewind
                .last()
                .and_then(|p| p.asked)
                .or_else(|| conversation_time(&path))
                .unwrap_or(updated);
            rows.push(Summary {
                id: id.to_owned(),
                cwd: folder,
                title: title.to_owned(),
                bookmark: bookmark.map(str::to_owned),
                activity,
                updated,
                meter,
            });
            // A nonempty prefix is only used for unique lookups.
            if !prefix.is_empty() && rows.len() == 2 {
                break;
            }
        }
        if prefix.is_empty() {
            rows.sort_by(|a, b| {
                b.activity
                    .total_cmp(&a.activity)
                    .then_with(|| b.id.cmp(&a.id))
            });
        }
        Ok(rows)
    }

    pub fn find(&self, prefix: &str) -> Result<Option<Summary>> {
        if !valid_id(prefix) {
            return Ok(None);
        }
        let mut choices = self.summaries(None, prefix, None)?;
        Ok(if choices.len() == 1 {
            choices.pop()
        } else {
            None
        })
    }

    pub fn trash(&self, id: &str) -> Result<PathBuf> {
        let path = self.session_path(id)?;
        let _guard = session_lock(&path)?;
        let trash = self.0.join("trash");
        directory(&trash)?;
        let dest = trash.join(format!("{id}-{}", Uuid::new_v4().simple()));
        fs::rename(path, &dest)?;
        write(&dest.join(".trashed"), b"")?;
        let traces = self.0.join("trace");
        if traces.is_dir() && !traces.is_symlink() && traces.join(id).is_dir() {
            fs::rename(traces.join(id), dest.join(".call-trace"))?;
        }
        Ok(dest)
    }

    /// Do not open a Session for maintenance: recovery may rewrite user data.
    /// Even the lock must already exist, so a preview never initializes state.
    pub fn collect_snapshots(&self, id: &str, dry: bool) -> Result<Option<SnapshotCleanup>> {
        let path = self.session_path(id)?;
        let state = path.join(".state");
        if !state.symlink_metadata()?.is_dir() || !state.join("snapshots").try_exists()? {
            return Ok(None);
        }
        let guard = crate::open_lock(&state.join("session.lock"), false)
            .context("Session busy or missing lock")?;
        ensure!(guard.metadata()?.nlink() == 1, "Linked session lock");
        let info = path.join("session.json");
        let meta = info.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.nlink() == 1 && read_json(&info)?["id"] == id,
            "Invalid session metadata"
        );
        Ok(Some(freehand_shell::collect_snapshots(&path, dry)?))
    }

    fn session_path(&self, id: &str) -> Result<PathBuf> {
        ensure!(valid_id(id), "Invalid session ID");
        let root = self.0.join("sessions");
        let path = root.join(id);
        ensure!(
            root.symlink_metadata()?.is_dir() && path.symlink_metadata()?.is_dir(),
            "Invalid session path"
        );
        Ok(path)
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn session_lock(path: &Path) -> Result<File> {
    directory(&path.join(".state"))?;
    lock(&path.join(".state/session.lock")).context("Session busy")
}

impl Session {
    pub fn create(home: &Home, config: Config, interactive: bool) -> Result<Self> {
        let id = format!(
            "{}-{}",
            Local::now().format("%Y%m%d-%H%M%S"),
            &Uuid::new_v4().simple().to_string()[..6]
        );
        let path = home.0.join("sessions").join(&id);
        fs::create_dir(&path)?;
        directory(&path.join(".state"))?;
        let mut prompt = include_str!("../data/prompt.md").to_string();
        if interactive {
            prompt.push_str(include_str!("../data/interactive.md"));
        }
        write(&path.join("prompt.md"), prompt.as_bytes())?;
        save(&path.join("config.json"), &config)?;
        save(
            &path.join("session.json"),
            &json!({"id":id,"cwd":config.workdir,"project":config.workdir,"created":Local::now().format("%Y-%m-%dT%H:%M:%S%z").to_string(),"interactive":interactive}),
        )?;
        Ok(Self {
            home: home.clone(),
            path,
            id,
            config,
            items: vec![],
            edit_backup: None,
            history: vec![],
            meter: Meter::default(),
            interactive,
            preferences: ConversationPreferences::default(),
        })
    }

    pub fn open(home: &Home, id: &str) -> Result<Self> {
        let path = home.session_path(id)?;
        let mut config: Config = serde_json::from_value(read_json(&path.join("config.json"))?)?;
        config.reload_model(&home.settings()?, None)?;
        let interactive = read_json(&path.join("session.json"))?["interactive"]
            .as_bool()
            .unwrap_or(false);
        let mut s = Self {
            home: home.clone(),
            path,
            id: id.into(),
            config,
            meter: Meter::default(),
            items: vec![],
            edit_backup: None,
            history: vec![],
            interactive,
            preferences: ConversationPreferences::default(),
        };
        if s.tools_pending()? {
            let _guard = s.lock()?;
            s.recover_tools()?;
        }
        s.load_snapshot(false)?;
        Ok(s)
    }

    /// A terminal may open a session originally created with `-p`, and vice versa.
    pub fn enter_terminal(&mut self, preferences: ConversationPreferences) {
        self.preferences = preferences;
        self.interactive = true;
    }

    pub(crate) fn reload(&mut self) -> Result<bool> {
        self.reload_preserving(self.meter.retry_key())
    }

    // A background reload must never offer a retry from another terminal that
    // wasn't shown in this view, even when loading the history itself fails.
    pub(crate) fn reload_preserving(
        &mut self,
        retry: Option<(String, u64, String)>,
    ) -> Result<bool> {
        let result = self.recover_tools().and_then(|()| self.load_snapshot(true));
        if result.is_err() || self.meter.retry_key() != retry {
            self.meter.retryable = false;
        }
        result
    }

    fn load_snapshot(&mut self, preserve: bool) -> Result<bool> {
        let recovered;
        (self.meter, recovered) = get_meter(&self.home, &self.id, &self.path, preserve)?;
        let history = self.path.join("messages.jsonl");
        let good = self.path.join(".state/transcript.last_good.json");
        let snapshot =
            transcript_snapshot(&self.path, &self.meter.transcript_sha, |p| fs::read(p))?;
        if recovered
            || snapshot
                .as_ref()
                .is_none_or(|s| s.restored || s.sha != self.meter.transcript_sha)
        {
            self.meter.retryable = false;
        }
        self.items = match snapshot {
            Some(snapshot) => {
                if snapshot.restored {
                    // The restored prefix is not a pending edit or summary, so a
                    // summary's tail offset doesn't apply to it.
                    self.accept_context();
                }
                self.meter.transcript_sha = snapshot.sha;
                snapshot.items
            }
            None => {
                ensure!(
                    (!history.try_exists()? || history.metadata()?.len() == 0)
                        && self.meter.transcript_sha.is_empty(),
                    "Missing session transcript and recovery copy"
                );
                Vec::new()
            }
        };
        self.edit_backup = if self.meter.transcript_edit_pending {
            Some(parse_items(&fs::read(&good)?)?)
        } else {
            None
        };
        self.history = if history.try_exists()? {
            let mut reader = BufReader::new(File::open(history)?);
            let mut line = String::new();
            let mut records = Vec::new();
            while reader.read_line(&mut line)? != 0 {
                records.push(serde_json::from_str(&line)?);
                line.clear();
            }
            records
        } else {
            self.items.iter().filter_map(item_record).collect()
        };
        self.recover_points();
        Ok(recovered && (!self.items.is_empty() || !self.history.is_empty()))
    }

    pub fn can_retry(&self) -> bool {
        self.meter.status == "error" && self.meter.retryable
    }

    // Caller holds the lock. Don't reload a different terminal's failed request
    // into this view, or adopt an external edit as the input to a retry.
    pub(crate) fn check_retry(&self) -> Result<crate::images::RetryImages> {
        ensure!(self.can_retry(), "No failed request to retry.");
        let (saved, recovered) = read_meta(&self.path.join(".state"), false)?;
        ensure!(
            !recovered
                && saved.retry_key() == self.meter.retry_key()
                && !self.tools_pending()?
                && digest(&fs::read(self.path.join("transcript.json"))?) == saved.transcript_sha,
            "Session changed. Reopen it before retrying."
        );
        crate::images::retry_images(self)
    }

    pub fn lock(&self) -> Result<File> {
        session_lock(&self.path)
    }

    pub fn change_model(&mut self, model: &str) -> Result<()> {
        self.config
            .reload_model(&self.home.settings()?, Some(model))?;
        self.config.validate()
    }

    pub fn set_fast(&mut self, enabled: bool) -> Result<()> {
        let model = &self.config.api.model;
        let tier = json!(if enabled { "priority" } else { "default" });
        self.home.update(|settings| {
            if settings["model_options"][model]
                .get("service_tier")
                .is_some()
            {
                settings["model_options"][model]["service_tier"] = tier.clone();
            } else {
                settings["service_tier"] = tier.clone();
            }
            Ok(())
        })?;
        self.config.api.extra.insert("service_tier".into(), tier);
        Ok(())
    }

    pub fn snapshots(&self) -> Snapshots {
        Snapshots::new(&self.path, &self.config.workdir)
    }

    pub fn persist_config(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.config.validate()?;
        save(&self.path.join("config.json"), &self.config)
    }

    pub fn project(&self) -> Result<Project> {
        Project::load(&self.home, &self.config.workdir)
    }

    // An image-only prompt has no text to use as a session or rewind title.
    pub(crate) fn prompt_title(text: &str) -> &str {
        if text.trim().is_empty() {
            "Image"
        } else {
            text
        }
    }

    fn title(name: &str) -> String {
        name.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(100)
            .collect()
    }

    fn clear_task(&self, original: &str) -> Result<()> {
        let path = self.path.join("session.json");
        let mut data = read_json(&path)?;
        if data["title"] == Self::title(Self::prompt_title(original)) {
            data["title"] = Value::Null;
            save(&path, &data)?;
        }
        match fs::remove_file(self.path.join("task.md")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    pub fn rename(&self, name: &str) -> Result<()> {
        ensure!(!name.trim().is_empty(), "A session name is required");
        let path = self.path.join("session.json");
        let mut data = read_json(&path)?;
        data["title"] = json!(Self::title(name));
        save(&path, &data)
    }

    pub fn set_bookmark(&self, note: Option<&str>) -> Result<()> {
        let _guard = self.lock()?;
        let path = self.path.join("session.json");
        let mut data = read_json(&path)?;
        let fields = data.as_object_mut().context("Invalid session metadata")?;
        if let Some(note) = note {
            ensure!(
                !self.history.is_empty(),
                "Send a message before bookmarking this session."
            );
            fields.insert("bookmarked".into(), json!(true));
            // Repeating /bookmark without a note should not erase an existing one.
            if !note.trim().is_empty() {
                fields.insert(
                    "bookmark_note".into(),
                    json!(note.split_whitespace().collect::<Vec<_>>().join(" ")),
                );
            }
        } else {
            fields.remove("bookmarked");
            fields.remove("bookmark_note");
        }
        save(&path, &data)
    }

    pub fn fork(&self) -> Result<Self> {
        let _guard = self.lock()?;
        let mut source = self.clone();
        source.reload()?;
        source.read_edit()?;
        let mut new = Self::create(&self.home, self.config.clone(), self.interactive)?;
        crate::images::copy_blobs(&source, &new)?;
        write(
            &new.path.join("prompt.md"),
            &fs::read(self.path.join("prompt.md"))?,
        )?;
        source.copy_archives(&new)?;
        new.items = source.items;
        new.meter = Meter {
            session_id: new.meter.session_id,
            ..source.meter
        };
        new.history = source.history;
        new.save_history()?;
        let title = read_json(&self.path.join("session.json"))?;
        new.rename(&format!(
            "{} (fork)",
            title["title"].as_str().unwrap_or("Session")
        ))?;
        Ok(new)
    }

    // Fork and rewind both replace a session's entire visible conversation.
    fn save_history(&mut self) -> Result<()> {
        let mut messages = Vec::new();
        for record in &self.history {
            writeln!(messages, "{}", serde_json::to_string(record)?)?;
        }
        self.meter.status = "idle".into();
        self.accept_context();
        self.meter.finish_summary = None;
        self.meter.retryable = false;
        self.save()?;
        write(&self.path.join("messages.jsonl"), &messages)
    }

    fn append_record(&self, record: &Record) -> Result<(File, u64)> {
        let mut f = File::options()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(self.path.join("messages.jsonl"))?;
        let meta = f.metadata()?;
        ensure!(
            meta.is_file() && meta.nlink() == 1,
            "Invalid session history"
        );
        // Never leave a partial JSON line on disk if an append runs out of space.
        let mut append = |item| -> Result<()> {
            writeln!(f, "{}", serde_json::to_string(item)?)?;
            Ok(())
        };
        let result = if meta.len() == 0 {
            self.history
                .iter()
                .try_for_each(&mut append)
                .and_then(|_| append(record))
        } else {
            append(record)
        };
        if let Err(e) = result {
            f.set_len(meta.len())?;
            return Err(e);
        }
        Ok((f, meta.len()))
    }

    pub(crate) fn record(&mut self, record: Record) -> Result<()> {
        self.append_record(&record)?;
        self.history.push(record);
        Ok(())
    }

    // The session lock covers the append and publication. A failed primary write
    // must not leave a message in history that the controller will offer again.
    pub(crate) fn record_message(
        &mut self,
        record: Record,
        delivered: impl FnOnce(),
    ) -> Result<()> {
        let mut published = false;
        let result = self.append_record(&record).and_then(|(log, offset)| {
            let result = self.save_notifying(|| published = true);
            if !published {
                log.set_len(offset)?;
            }
            result
        });
        if published {
            self.history.push(record);
            delivered();
        } else {
            self.items.pop();
            if let Some(backup) = &mut self.edit_backup {
                backup.pop();
            }
            self.meter.rewind.pop();
        }
        result
    }

    pub(crate) fn save(&mut self) -> Result<()> {
        self.save_notifying(|| {})
    }

    fn save_notifying(&mut self, published: impl FnOnce()) -> Result<()> {
        let data = encode(&Transcript { items: &self.items })?;
        let sha = digest(&data);
        let persist = |name: &str| {
            let path = self.path.join(name);
            if sha == self.meter.transcript_sha && matches_file(&path, &data) {
                return Ok(());
            }
            write(&path, &data)
        };
        persist("transcript.json")?;
        // A later backup or metadata error must not resubmit this input.
        published();
        if let Some(items) = &self.edit_backup {
            save(
                &self.path.join(".state/transcript.last_good.json"),
                &Transcript { items },
            )?;
        } else if self.meter.pending_compaction.is_none() {
            persist(".state/transcript.last_good.json")?;
        }
        self.meter.transcript_sha = sha;
        self.save_meta()
    }

    pub(crate) fn save_meta(&self) -> Result<()> {
        save(&self.path.join(".state/meta.json"), &self.meter)
    }

    // New user input and completed responses are not part of the rewrite.
    // Keep the native items (including images and call IDs), not display records.
    pub(crate) fn append_work(&mut self, items: Vec<Value>) {
        if let Some(backup) = &mut self.edit_backup {
            backup.extend_from_slice(&items);
        }
        self.items.extend(items);
    }

    // Before appending this response: an output can legitimately reuse an input ID.
    pub(crate) fn prune_reasoning(&mut self, removed: &[String]) -> Result<()> {
        if removed.is_empty() {
            return Ok(());
        }
        let keep = |item: &Value| {
            item["type"] != "reasoning"
                || !item["id"]
                    .as_str()
                    .is_some_and(|id| removed.iter().any(|r| r == id))
        };
        if !self.items.iter().all(keep) {
            let old = std::mem::take(&mut self.items);
            let archive = self.archive("transformed", &old);
            self.items = old;
            archive?;
            self.items.retain(keep);
        }
        if let Some(backup) = &mut self.edit_backup {
            backup.retain(keep);
        }
        Ok(())
    }

    pub(crate) fn accept_context(&mut self) {
        self.edit_backup = None;
        self.meter.estimated_context_tokens = None;
        self.meter.transcript_edit_pending = false;
        self.meter.pending_compaction = None;
    }

    pub(crate) fn restore_edit(&mut self) -> Result<()> {
        let items = self
            .edit_backup
            .take()
            .context("Missing transcript backup")?;
        self.replace_items(items)?;
        self.accept_context();
        Ok(())
    }

    pub(crate) fn track_compaction(&mut self, archive: &Path) -> Result<()> {
        self.meter.pending_compaction = Some(PendingCompaction {
            archive: archive
                .file_stem()
                .and_then(|v| v.to_str())
                .context("Invalid archive name")?
                .into(),
            compacted_len: self.items.len(),
        });
        Ok(())
    }

    pub(crate) fn restore_compaction(&mut self) -> Result<()> {
        let pending = self
            .meter
            .pending_compaction
            .as_ref()
            .context("Missing compaction backup")?;
        let mut items = self.archived_items(&pending.archive)?;
        items.extend_from_slice(
            self.items
                .get(pending.compacted_len..)
                .context("Missing compacted prefix")?,
        );
        self.replace_items(items)?;
        self.meter.pending_compaction = None;
        Ok(())
    }

    pub(crate) fn read_edit(&mut self) -> Result<Option<Vec<Value>>> {
        let path = self.path.join("transcript.json");
        if !path.try_exists()? {
            return Ok(None);
        }
        let bytes = fs::read(path)?;
        if digest(&bytes) == self.meter.transcript_sha {
            return Ok(None);
        }
        let replacement = parse_items(&bytes)?;
        let before = self.replace_items(replacement)?;
        if self.edit_backup.is_none() {
            self.edit_backup = Some(before.clone());
        }
        self.meter.pending_compaction = None;
        self.meter.transcript_edits += 1;
        self.meter.transcript_edit_pending = true;
        Ok(Some(before))
    }

    pub fn export(&self, html: bool) -> String {
        let mut md = format!("# Freehand · {}\n\n", self.id);
        for record in &self.history {
            match record {
                Record::User { text, images, .. } => {
                    md += "## You\n\n";
                    if *images != 0 {
                        md += &format!("Images: {images}\n\n");
                    }
                    md += &format!("{text}\n\n");
                }
                Record::Questions {
                    description,
                    result,
                } => md += &format!("{}\n\n", crate::questions::receipt(description, result)),
                Record::Assistant { text } => md += &format!("## Assistant\n\n{text}\n\n"),
                Record::Tool {
                    command, result, ..
                } => md += &format!("\n```console\n$ {command}\n{result}\n```\n\n"),
            }
        }
        if html {
            let text = md
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            format!(
                "<!doctype html><meta charset=utf-8><title>Freehand · {}</title><style>body{{margin:4rem auto;max-width:52rem;padding:0 2rem;font:16px/1.6 system-ui}}pre{{white-space:pre-wrap;overflow-wrap:anywhere}}</style><pre>{text}</pre>",
                self.id
            )
        } else {
            md
        }
    }
}

fn item_record(item: &Value) -> Option<Record> {
    let content = &item["content"];
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(v) => v
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let images = content.as_array().map_or(0, |parts| {
        parts.iter().filter(|p| p["type"] == "input_image").count()
    });
    if (text.is_empty() && images == 0) || text.starts_with("[harness]") {
        return None;
    }
    match item["role"].as_str()? {
        "user" => Some(Record::User {
            images,
            // A recovery from the wire transcript has no original draft metadata.
            // Its text is already expanded and must not be interpreted again.
            literal: true,
            text: text
                .split_once("</context>\n\n")
                .map_or(text.as_str(), |(_, s)| s)
                .into(),
        }),
        "assistant" => Some(Record::Assistant { text }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn empty_session() -> Result<(tempfile::TempDir, Session)> {
        let dir = tempfile::tempdir()?;
        let home = Home(dir.path().into());
        fs::create_dir(home.0.join("sessions"))?;
        let cfg = Config::new(
            dir.path(),
            &serde_json::json!({}),
            &crate::Overrides::default(),
            false,
        )?;
        Ok((dir, Session::create(&home, cfg, true)?))
    }

    #[test]
    fn saved_activity_and_cached_results_follow_prompts_across_rewind() -> Result<()> {
        let (_dir, mut session) = empty_session()?;
        let home = session.home.clone();
        let cwd = session.config.workdir.clone();
        let mut cache = SearchCache::default();
        for text in ["First", "Second"] {
            session.mark_prompt(None);
            let point = session.meter.rewind.last_mut().unwrap();
            assert!(point.asked.is_some());
            if text == "First" {
                point.asked = Some(1000.);
            }
            session.append_work(vec![freehand_openai::user(text)]);
            session.record_message(
                Record::User {
                    text: text.into(),
                    literal: false,
                    images: 0,
                },
                || {},
            )?;
            let hits = cache.search(&home, &cwd, "second")?;
            assert_eq!(hits.len(), usize::from(text == "Second"));
        }
        let activity = home.list(Some(&cwd))?[0].activity;
        assert!(activity > 1000.);
        session.record(Record::Assistant {
            text: "Completed".into(),
        })?;
        session.meter.status = "idle".into();
        session.save_meta()?;
        assert_eq!(
            cache.search(&home, &cwd, "completed")?[0].0.activity,
            activity
        );
        session.rename("Revised")?;
        assert_eq!(cache.search(&home, &cwd, "first")?[0].0.title, "Revised");
        session.rewind(2, true, None)?;
        assert!(cache.search(&home, &cwd, "second")?.is_empty());
        assert_eq!(cache.search(&home, &cwd, "first")?[0].0.activity, 1000.);
        home.trash(&session.id)?;
        assert!(cache.search(&home, &cwd, "first")?.is_empty());
        Ok(())
    }

    #[test]
    fn damaged_optional_activity_does_not_erase_rewind_boundaries() -> Result<()> {
        let (_dir, mut session) = empty_session()?;
        session.mark_prompt(Some("saved".into()));
        let mut data = serde_json::to_value(&session.meter)?;
        data["rewind"][0]["asked"] = json!("bad clock");
        let state = session.path.join(".state");
        save(&state.join("meta.json"), &data)?;
        let (meter, _) = read_meta(&state, false)?;
        assert_eq!(meter.rewind.len(), 1);
        assert!(meter.rewind[0].asked.is_none());
        Ok(())
    }

    #[test]
    fn rejected_draft_only_removes_its_own_new_blobs() -> Result<()> {
        use crate::{Attachment, images::DraftImages};
        use base64::{Engine, engine::general_purpose::STANDARD};
        let (_dir, session) = empty_session()?;
        let root = session.path.join("image-blobs");
        let image = Attachment::new(
            STANDARD.decode("R0lGODlhAQABAPAAAAAAAAAAACH5BAAAAAAALAAAAAABAAEAAAICRAEAOw==")?,
        )?;
        let mut first = DraftImages::default();
        let url = first.store(&session, &image)?;
        let path = root.join(url.strip_prefix("freehand-image:").unwrap());
        first.commit();
        drop(first);
        let saved = fs::read(&path)?;
        // A rejected follow-up reuses the first prompt's still-needed attachment.
        assert_eq!(DraftImages::default().store(&session, &image)?, url);
        assert_eq!(fs::read(&path)?, saved);
        fs::remove_file(&path)?;
        let mut draft = DraftImages::default();
        draft.store(&session, &image)?;
        draft.store(&session, &image)?;
        drop(draft);
        assert!(!path.exists());
        let mut draft = DraftImages::default();
        draft.store(&session, &image)?;
        write(&path, b"replacement")?;
        drop(draft);
        assert_eq!(fs::read(path)?, b"replacement");
        Ok(())
    }

    #[test]
    fn first_failed_transcript_write_leaves_a_reusable_session() -> Result<()> {
        let (_dir, mut session) = empty_session()?;
        let transcript = session.path.join("transcript.json");
        fs::create_dir(&transcript)?;
        session.mark_prompt(None);
        session.append_work(vec![freehand_openai::user("draft")]);
        let draft = Record::User {
            text: "draft".into(),
            literal: false,
            images: 0,
        };
        assert!(
            session
                .record_message(draft.clone(), || panic!("not saved"))
                .is_err()
        );
        fs::remove_dir(transcript)?;
        session.reload()?;
        assert!(session.history.is_empty() && session.items.is_empty());
        session.mark_prompt(None);
        session.append_work(vec![freehand_openai::user("draft")]);
        session.record_message(draft.clone(), || {})?;
        session.reload()?;
        assert_eq!(session.history, [draft]);
        assert_eq!(session.items.len(), 1);
        assert_eq!(session.meter.rewind.len(), 1);
        Ok(())
    }

    #[test]
    fn only_primary_publication_commits_a_queued_reply() -> Result<()> {
        let (_dir, mut session) = empty_session()?;
        let log = session.path.join("messages.jsonl");
        let transcript = session.path.join("transcript.json");
        let meta = session.path.join(".state/meta.json");
        session.record(Record::Assistant {
            text: "Ready".into(),
        })?;
        let before = fs::read(&log)?;
        let mut delivered = 0;
        // A directory in place of a file breaks rename even for privileged test users.
        for (target, expected) in [(&transcript, 0), (&meta, 1)] {
            if target.exists() {
                fs::remove_file(target)?;
            }
            fs::create_dir(target)?;
            session.mark_prompt(None);
            session.append_work(vec![freehand_openai::user("answer")]);
            let record = Record::User {
                text: "answer".into(),
                literal: true,
                images: 0,
            };
            assert!(session.record_message(record, || delivered += 1).is_err());
            assert_eq!(delivered, expected);
            assert_eq!(session.items.len(), expected);
            assert_eq!(session.meter.rewind.len(), expected);
            assert_eq!(session.history.len(), 1 + expected);
            if expected == 0 {
                assert_eq!(before, fs::read(&log)?);
            }
            fs::remove_dir(target)?;
        }
        assert_eq!(fs::read_to_string(log)?.matches("answer").count(), 1);
        assert_eq!(fs::read_to_string(transcript)?.matches("answer").count(), 1);
        Ok(())
    }

    #[test]
    fn edited_transcript_accepts_both_shapes() {
        assert_eq!(
            parse_items(br#"{"items":[{}]}"#).unwrap(),
            parse_items(b"[{}]").unwrap()
        );
        for bad in ["[null]", "true", "42", "null", "{}"] {
            assert!(parse_items(bad.as_bytes()).is_err());
        }
        assert!(!valid_id("../root"));
    }
}
