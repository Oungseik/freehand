//! File-only undo. Never consult or mutate the project's Git index.
//! Store only changes made during active portions of a turn.
mod history;

use anyhow::{Context, Result, bail, ensure};
pub use history::{SnapshotCleanup, collect_snapshots};
use history::{Store, append, digest_name, history, regular, save_and_collect};
use ignore::WalkBuilder;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, mkdirat, openat, statat, unlinkat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use similar::TextDiff;
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, Permissions},
    io::{ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

const MAX_FILE: u64 = 1024 * 1024;
const MAX_TREE: usize = 64 * 1024 * 1024;
const MAX_TURN: u64 = 100 * 1024 * 1024;
const MIN_FREE: u64 = 512 * 1024 * 1024;
const MAX_DIFF: usize = 400_000;

#[derive(Clone)]
pub struct Snapshots {
    workdir: PathBuf,
    session: PathBuf,
}

pub struct Checkpoint {
    root: PathBuf,
    before: Tree,
}

#[derive(Default)]
struct Tree {
    files: BTreeMap<PathBuf, Contents>,
    excluded: HashSet<PathBuf>,
}

#[derive(Default, PartialEq)]
struct Contents {
    data: Vec<u8>,
    mode: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Version {
    digest: String,
    mode: u32,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    before: Option<Version>,
    after: Option<Version>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    #[serde(skip)]
    captured_bytes: u64,
    #[serde(default)]
    unavailable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    root: PathBuf,
    #[serde(deserialize_with = "history::read_changes")]
    changes: BTreeMap<PathBuf, Change>,
}

impl Contents {
    fn version(&self) -> Version {
        Version {
            digest: format!("{:x}", Sha256::digest(&self.data)),
            mode: self.mode,
        }
    }

    // Reuse the buffer when a scan does not need to keep this file.
    fn read_from(&mut self, file: File) -> Result<bool> {
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > MAX_FILE || meta.nlink() != 1 {
            return Ok(false);
        }
        self.data.clear();
        self.data.reserve(meta.len() as usize);
        file.take(MAX_FILE + 1).read_to_end(&mut self.data)?;
        self.mode = meta.mode() & 0o777;
        Ok(self.data.len() as u64 <= MAX_FILE)
    }

    fn save(&self, store: &Path) -> Result<Version> {
        let version = self.version();
        let path = store.join(&version.digest);
        // A previous interrupted write or damaged file must not silently
        // turn a new, otherwise valid checkpoint into an unusable one.
        match read_blob(&path) {
            Ok(data) => ensure!(data == self.data, "Damaged undo snapshot"),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let mut temp = NamedTempFile::new_in(store)?;
                temp.write_all(&self.data)?;
                temp.as_file().sync_data()?;
                temp.persist_noclobber(path)?;
            }
            Err(e) => return Err(e.into()),
        }
        Ok(version)
    }
}

fn read_blob(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    regular(path)?.take(MAX_FILE + 1).read_to_end(&mut data)?;
    Ok(data)
}

impl Version {
    fn validate(&self) -> Result<()> {
        ensure!(
            digest_name(&self.digest) && self.mode <= 0o777,
            "Invalid snapshot file metadata"
        );
        Ok(())
    }

    fn load(&self, store: &Path) -> Result<Vec<u8>> {
        self.validate()?;
        let data = read_blob(&store.join(&self.digest))?;
        ensure!(
            data.len() as u64 <= MAX_FILE && format!("{:x}", Sha256::digest(&data)) == self.digest,
            "Damaged undo snapshot"
        );
        Ok(data)
    }
}

// WalkBuilder's incremental matcher shares the walk's Git ignore rules, but
// not its custom entry filter. Use the same exclusions for individual paths.
fn walk(root: &Path) -> WalkBuilder {
    let mut walk = WalkBuilder::new(root);
    walk.hidden(false)
        .ignore(false)
        .require_git(false)
        .current_dir(root);
    walk
}

fn private_dir(root: &Path, session: &Path) -> Result<PathBuf> {
    let session = session.canonicalize()?;
    if let Some(sessions) = session.parent()
        && sessions.ends_with("sessions")
        && let Some(home) = sessions.parent()
        && home.starts_with(root)
        && home != root
    {
        return Ok(home.to_owned());
    }
    Ok(session)
}

fn allowed(path: &Path, dir: bool) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if name == ".git"
        || name.rsplit_once('.').is_some_and(|(_, ext)| {
            ["part", "crdownload", "download"]
                .iter()
                .any(|suffix| ext.eq_ignore_ascii_case(suffix))
        })
    {
        return false;
    }
    if dir {
        !matches!(
            name,
            "target"
                | "node_modules"
                | ".venv"
                | "venv"
                | "__pycache__"
                | ".mypy_cache"
                | ".pytest_cache"
                | ".ruff_cache"
                | ".tox"
        )
    } else {
        path.extension().is_none_or(|ext| ext != "pyc")
    }
}

impl Tree {
    fn omitted(&self, path: &Path) -> bool {
        path.ancestors().any(|p| self.excluded.contains(p))
    }

    fn scan(
        root: &Path,
        session: &Path,
        cancel: &CancellationToken,
        mut keep: impl FnMut(&Path, &Contents) -> bool,
    ) -> Result<Self> {
        let mut tree = Self::default();
        let mut size = 0;
        let private = private_dir(root, session)?;
        let walk = walk(root)
            .filter_entry(move |e| {
                let dir = e.file_type().is_some_and(|kind| kind.is_dir());
                e.depth() == 0
                    || (e.path() != private
                        && allowed(e.path(), dir)
                        && (!dir || e.path().join(".git").symlink_metadata().is_err()))
            })
            .build();
        let mut contents = Contents::default();
        for entry in walk {
            ensure!(!cancel.is_cancelled(), "Snapshot cancelled");
            let entry = entry?;
            let rel = entry.path().strip_prefix(root)?;
            let kind = entry.file_type().context("Unknown snapshot file type")?;
            if kind.is_dir() {
                // Track excluded names without reading their contents. A file
                // unignored during this turn must never be considered newly created.
                tree.excluded.remove(rel);
                for child in entry.path().read_dir()? {
                    ensure!(!cancel.is_cancelled(), "Snapshot cancelled");
                    tree.excluded.insert(rel.join(child?.file_name()));
                }
            } else if kind.is_file() {
                let fd = rustix::fs::open(
                    entry.path(),
                    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                    Mode::empty(),
                )?;
                if contents.read_from(fd.into())? {
                    size += contents.data.len();
                    ensure!(
                        size <= MAX_TREE,
                        "Undo disabled for a working tree over 64 MiB"
                    );
                    tree.excluded.remove(rel);
                    if keep(rel, &contents) {
                        contents.data.shrink_to_fit();
                        tree.files
                            .insert(rel.to_owned(), std::mem::take(&mut contents));
                    }
                }
            }
        }
        Ok(tree)
    }
}

impl Snapshots {
    pub fn new(session: &Path, workdir: &Path) -> Self {
        Self {
            workdir: workdir.to_owned(),
            session: session.to_owned(),
        }
    }

    fn root(&self) -> Result<PathBuf> {
        let root = self.workdir.canonicalize()?;
        let home = std::env::var_os("HOME").and_then(|h| fs::canonicalize(h).ok());
        ensure!(
            root.is_dir()
                && root.parent().is_some()
                && home.as_ref() != Some(&root)
                && !root.components().any(|c| c.as_os_str() == ".git")
                && !root.starts_with(self.session.canonicalize()?),
            "Undo disabled in {}",
            root.display()
        );
        Ok(root)
    }

    fn store(&self) -> Result<Store> {
        Store::open(&self.session, true)
    }

    pub fn checkpoint(&self, cancel: &CancellationToken) -> Result<Checkpoint> {
        let root = self.root()?;
        let before = Tree::scan(&root, &self.session, cancel, |_, _| true)?;
        Ok(Checkpoint { root, before })
    }

    // A timed-out or failed scan is a gap, not an empty change set. Neither
    // /undo nor a rewind across it may silently restore an earlier submission.
    pub fn unavailable(&self) -> Result<()> {
        self.record(None, true, Vec::new())
    }

    /// Publish one undo point even when a blocking question split the turn.
    /// As with a multi-turn rewind, never join edits across a manual change.
    pub fn finish(&self, segments: Vec<Turn>, prompt: Option<String>) -> Result<()> {
        self.record(prompt, false, segments)
    }

    fn record(&self, prompt: Option<String>, unavailable: bool, segments: Vec<Turn>) -> Result<()> {
        let root = self.root()?;
        let sweep = unavailable || segments.len() > 1;
        check_budget(&segments, 0)?;
        let changes = changes(segments.into_iter(), Some(&root))?;
        let store = &self.store()?.path;
        let turn = Turn {
            captured_bytes: 0,
            root,
            unavailable,
            prompt,
            changes,
        };
        append(store, turn, sweep)
    }

    /// Save changed contents, but don't publish a partial turn to history.
    pub fn capture(&self, checkpoint: Checkpoint) -> Result<Turn> {
        self.capture_after(checkpoint, &[])
    }

    /// Question waits split a submission into scans, not separate budgets.
    pub fn capture_after(&self, checkpoint: Checkpoint, prior: &[Turn]) -> Result<Turn> {
        self.capture_with_space(checkpoint, prior, |store| {
            let space = rustix::fs::statvfs(store)?;
            Ok(space.f_bavail.saturating_mul(space.f_frsize))
        })
    }

    fn capture_with_space(
        &self,
        checkpoint: Checkpoint,
        prior: &[Turn],
        available: impl FnOnce(&Path) -> Result<u64>,
    ) -> Result<Turn> {
        let Checkpoint { root, mut before } = checkpoint;
        ensure!(
            self.root()? == root,
            "Working directory changed during the turn"
        );
        // Drop matching pairs as we walk. Still finish the scan (including the
        // size and exclusion checks) before writing any changed file to disk.
        let mut after = Tree::scan(
            &root,
            &self.session,
            &CancellationToken::new(),
            |path, new| {
                if before.files.get(path) == Some(new) {
                    before.files.remove(path);
                    return false;
                }
                true
            },
        )?;
        before.files.retain(|p, _| !after.omitted(p));
        after.files.retain(|p, _| !before.omitted(p));
        let files = before.files.values().chain(after.files.values());
        let captured_bytes = files.map(|f| f.data.len() as u64).sum();
        check_budget(prior, captured_bytes)?;
        let store = &self.store()?.path;
        if !before.files.is_empty() || !after.files.is_empty() {
            ensure!(
                available(store)? >= MIN_FREE + captured_bytes,
                "Not enough disk space for a file snapshot"
            );
        }
        let mut changes = BTreeMap::<_, Change>::new();
        for (path, file) in before.files {
            changes.entry(path).or_default().before = Some(file.save(store)?);
        }
        for (path, file) in after.files {
            changes.entry(path).or_default().after = Some(file.save(store)?);
        }
        Ok(Turn {
            captured_bytes,
            root,
            unavailable: false,
            changes,
            prompt: None,
        })
    }

    /// Compare recorded start and end versions. Later manual edits are excluded.
    pub fn diff(&self, all: bool, path: Option<&Path>) -> Result<String> {
        let store = &self.store()?.path;
        let mut turns = history(store)?;
        let start = if all {
            0
        } else {
            turns.len().saturating_sub(1)
        };
        let files = changes(turns.drain(start..), None)?;
        let mut patch = String::new();
        for (name, change) in files {
            if path.is_some_and(|p| !name.starts_with(p)) {
                continue;
            }
            let name = name.display().to_string();
            let before = change.before.as_ref();
            let after = change.after.as_ref();
            patch.push_str(&format!("diff --git a/{name} b/{name}\n"));
            match (before, after) {
                (None, Some(v)) => patch.push_str(&format!("new file mode 100{:03o}\n", v.mode)),
                (Some(v), None) => {
                    patch.push_str(&format!("deleted file mode 100{:03o}\n", v.mode))
                }
                (Some(a), Some(b)) if a.mode != b.mode => patch.push_str(&format!(
                    "old mode 100{:03o}\nnew mode 100{:03o}\n",
                    a.mode, b.mode
                )),
                _ => {}
            }
            let old = before
                .map(|v| v.load(store))
                .transpose()?
                .unwrap_or_default();
            let new = after
                .map(|v| v.load(store))
                .transpose()?
                .unwrap_or_default();
            if old.contains(&0) || new.contains(&0) {
                patch.push_str("Binary files differ\n");
            } else {
                let a = before.map_or_else(|| "/dev/null".into(), |_| format!("a/{name}"));
                let b = after.map_or_else(|| "/dev/null".into(), |_| format!("b/{name}"));
                let old = String::from_utf8_lossy(&old);
                let new = String::from_utf8_lossy(&new);
                let diff = TextDiff::configure()
                    .timeout(Duration::from_millis(100))
                    .diff_lines(&*old, &*new);
                patch.push_str(&diff.unified_diff().header(&a, &b).to_string());
            }
            if patch.len() > MAX_DIFF {
                patch.truncate(patch.floor_char_boundary(MAX_DIFF));
                patch.push_str("\n… diff truncated\n");
                break;
            }
        }
        Ok(patch)
    }

    fn existing_store(&self) -> Result<Option<Store>> {
        match Store::open(&self.session, false) {
            Err(e) if e.downcast_ref::<Errno>() == Some(&Errno::NOENT) => Ok(None),
            store => store.map(Some),
        }
    }

    pub fn has_prompt(&self, prompt: &str) -> Result<bool> {
        let Some(store) = self.existing_store()? else {
            return Ok(false);
        };
        Ok(history(&store.path)?
            .iter()
            .rev()
            .take_while(|t| !t.unavailable)
            .any(|t| t.prompt.as_deref() == Some(prompt)))
    }

    pub fn undo(&self) -> Result<Vec<PathBuf>> {
        self.restore_from(None, Restore::Apply)
            .map(RestorePreview::paths)
    }

    /// Restore the selected submission and everything recorded since it. A missing
    /// snapshot (e.g. after /undo) must never fall back to an unrelated turn.
    pub fn undo_from(&self, prompt: &str) -> Result<Vec<PathBuf>> {
        self.restore_from(Some(prompt), Restore::Apply)
            .map(RestorePreview::paths)
    }

    pub fn preview_from(&self, prompt: &str) -> Result<RestorePreview> {
        self.restore_from(Some(prompt), Restore::Preview)
    }

    pub fn confirm_from(&self, prompt: &str, preview: &RestorePreview) -> Result<usize> {
        Ok(self
            .restore_from(Some(prompt), Restore::Confirm(preview))?
            .changes
            .len())
    }

    fn restore_from(&self, prompt: Option<&str>, mode: Restore<'_>) -> Result<RestorePreview> {
        let store = self.existing_store()?.context(if prompt.is_some() {
            "No file snapshot for this prompt"
        } else {
            "No turn to undo"
        })?;
        let store = &store.path;
        let mut turns = history(store)?;
        let start = match prompt {
            None => turns.len().checked_sub(1).context("No turn to undo")?,
            Some(id) => turns
                .iter()
                .position(|t| t.prompt.as_deref() == Some(id))
                .context("No file snapshot for this prompt")?,
        };
        let root = self.root()?;
        let changes = changes(turns.drain(start..), Some(&root))?;
        let preview = RestorePreview { root, changes };
        if let Restore::Confirm(expected) = mode {
            ensure!(
                expected == &preview,
                "File history changed. Preview the rewind again."
            );
        }
        let apply = !matches!(mode, Restore::Preview);
        if !preview.changes.is_empty() {
            preview.restore(&self.session, store, apply)?;
        }
        // Only /undo steps past an empty turn. A net-empty range can contain
        // mutually cancelling edits that must remain individually undoable.
        if apply && (prompt.is_none() || !preview.changes.is_empty()) {
            save_and_collect(store, &turns)?;
        }
        Ok(preview)
    }
}

// Keep endpoints, not file contents, while waiting for confirmation. An undo
// in another process can change the plan without changing the conversation.
#[derive(Debug, PartialEq, Eq)]
pub struct RestorePreview {
    root: PathBuf,
    changes: BTreeMap<PathBuf, Change>,
}

impl RestorePreview {
    /// Relative path and whether the restore will remove the file.
    pub fn files(&self) -> impl ExactSizeIterator<Item = (&Path, bool)> {
        self.changes
            .iter()
            .map(|(p, c)| (p.as_path(), c.before.is_none()))
    }

    fn paths(self) -> Vec<PathBuf> {
        self.changes.into_keys().collect()
    }

    // Preflight the entire range before writing. A preview verifies the same
    // blobs but discards the bytes instead of keeping them while the menu is open.
    fn restore(&self, session: &Path, store: &Path, apply: bool) -> Result<()> {
        let root = &self.root;
        let private = private_dir(root, session)?;
        let mut matcher = walk(root).build_matchers().remove(0);
        let mut plan = Vec::new();
        for (path, change) in &self.changes {
            ensure!(
                !root.join(path).starts_with(&private) && allowed(path, false),
                "Nothing was restored. {path:?} is excluded."
            );
            for dir in path
                .ancestors()
                .skip(1)
                .take_while(|p| p.file_name().is_some())
            {
                ensure!(
                    allowed(dir, true),
                    "Nothing was restored. {dir:?} is excluded."
                );
                ensure!(
                    !self.changes.contains_key(dir),
                    "Nothing was restored. {dir:?} cannot be restored as both a file and a directory."
                );
            }
            // Validate parent directories before loading any nested .gitignore,
            // and apply ignore rules before opening the file itself.
            let parent = open_parent(root, path, false).with_context(|| {
                format!("Nothing was restored. Cannot access the parent of {path:?}")
            })?;
            ensure!(
                !matcher.matched(path, false).is_ignore(),
                "Nothing was restored. {path:?} is now ignored."
            );
            if let Some(parent) = parent {
                check_file(&parent, path, &change.after).with_context(|| {
                    format!("Nothing was restored. {path:?} changed after the turn")
                })?;
            } else {
                ensure!(
                    change.after.is_none(),
                    "Nothing was restored. {path:?} is missing."
                );
            }
            let old = change
                .before
                .as_ref()
                .map(|v| v.load(store).map(|data| (data, v.mode)))
                .transpose()
                .with_context(|| {
                    format!("Nothing was restored. Cannot read the snapshot for {path:?}")
                })?;
            if apply {
                plan.push((path, old, &change.after));
            }
        }
        for (path, old, expected) in plan {
            restore(root, path, old, expected)
                .with_context(|| format!("Cannot restore {path:?}"))?;
        }
        Ok(())
    }
}

enum Restore<'a> {
    Preview,
    Apply,
    Confirm(&'a RestorePreview),
}

// Diff shows the endpoints. Undo also requires an unbroken chain: never
// overwrite a manual edit made between two recorded turns.
fn changes(
    turns: impl Iterator<Item = Turn>,
    restore: Option<&Path>,
) -> Result<BTreeMap<PathBuf, Change>> {
    let mut files = BTreeMap::<PathBuf, Change>::new();
    for turn in turns {
        ensure!(
            !turn.unavailable,
            "Missing file snapshot. Cannot compare or restore across this turn."
        );
        ensure!(
            restore.is_none_or(|r| r == turn.root),
            "Undo belongs to another working directory"
        );
        for (path, change) in turn.changes {
            if let Some(prior) = files.get_mut(&path) {
                ensure!(
                    restore.is_none() || prior.after == change.before,
                    "{} changed between turns. Nothing was restored.",
                    path.display()
                );
                prior.after = change.after;
            } else {
                files.insert(path, change);
            }
        }
    }
    files.retain(|_, change| change.before != change.after);
    Ok(files)
}

fn check_budget(prior: &[Turn], bytes: u64) -> Result<()> {
    let used: u64 = prior.iter().map(|s| s.captured_bytes).sum();
    ensure!(
        used + bytes <= MAX_TURN,
        "Changes exceed the 100 MiB undo budget for this turn"
    );
    Ok(())
}

// Open each directory under the previous descriptor, so a replaced parent
// cannot redirect an undo through a symbolic link outside the work tree.
fn open_parent(root: &Path, path: &Path, create: bool) -> Result<Option<OwnedFd>> {
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut parent = rustix::fs::open(root, flags, Mode::empty())?;
    for name in path.parent().context("Missing parent")? {
        parent = match openat(&parent, name, flags, Mode::empty()) {
            Err(Errno::NOENT) => {
                if !create {
                    return Ok(None);
                }
                mkdirat(&parent, name, Mode::RWXU)?;
                openat(&parent, name, flags, Mode::empty())?
            }
            fd => fd?,
        };
        ensure!(
            matches!(
                statat(&parent, ".git", AtFlags::SYMLINK_NOFOLLOW),
                Err(Errno::NOENT)
            ),
            "Nested Git repository"
        );
    }
    Ok(Some(parent))
}

fn check_file(parent: &OwnedFd, path: &Path, expected: &Option<Version>) -> Result<()> {
    let name = path.file_name().context("Missing file name")?;
    let entry = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW);
    if let Some(version) = expected {
        ensure!(
            FileType::from_raw_mode(entry?.st_mode) == FileType::RegularFile,
            "Expected a regular file"
        );
        let fd = openat(
            parent,
            name,
            OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut current = Contents::default();
        ensure!(
            current.read_from(fd.into())? && current.version() == *version,
            "contents, permissions or link count differ"
        );
    } else {
        ensure!(
            matches!(entry, Err(Errno::NOENT)),
            "Expected file to be absent"
        );
    }
    Ok(())
}

fn restore(
    root: &Path,
    path: &Path,
    old: Option<(Vec<u8>, u32)>,
    expected: &Option<Version>,
) -> Result<()> {
    let parent = open_parent(root, path, expected.is_none())?.context("Missing parent")?;
    let name = path.file_name().context("Missing file name")?;
    if let Some((data, mode)) = old {
        // Linux procfs gives tempfile the pinned parent while keeping the
        // temporary file on the destination filesystem for atomic rename.
        let dir = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd()));
        let mut temp = NamedTempFile::new_in(&dir)?;
        temp.write_all(&data)?;
        temp.as_file()
            .set_permissions(Permissions::from_mode(mode))?;
        if expected.is_some() {
            check_file(&parent, path, expected)?;
            temp.persist(dir.join(name))?;
        } else {
            temp.persist_noclobber(dir.join(name))?;
        }
    } else if expected.is_some() {
        check_file(&parent, path, expected)?;
        unlinkat(&parent, name, AtFlags::empty())?;
    } else {
        bail!("Invalid empty change");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn low_space_and_split_turn_budget_fail_before_writing_any_new_blob() -> Result<()> {
        let work = tempdir()?;
        let session = tempdir()?;
        let snaps = Snapshots::new(session.path(), work.path());
        let path = work.path().join("file");
        let start = snaps.checkpoint(&Default::default())?;
        fs::write(&path, "old")?;
        let mut first = snaps.capture_with_space(start, &[], |_| Ok(MIN_FREE + 3))?;
        assert_eq!(first.captured_bytes, 3);

        // The next interval needs both endpoints (3 + 4), not just the new file.
        let start = snaps.checkpoint(&Default::default())?;
        fs::write(&path, "next")?;
        let error = snaps
            .capture_with_space(start, std::slice::from_ref(&first), |_| Ok(MIN_FREE + 6))
            .err()
            .unwrap();
        assert!(error.to_string().contains("disk space"));
        // Simulate a nearly full budget without allocating 100 MiB in the test.
        first.captured_bytes = MAX_TURN - 6;
        fs::write(&path, "old")?;
        let start = snaps.checkpoint(&Default::default())?;
        fs::write(&path, "next")?;
        let error = snaps.capture_after(start, &[first]).err().unwrap();
        assert!(error.to_string().contains("budget"));
        let store = session.path().join(".state/snapshots");
        assert_eq!(store.read_dir()?.count(), 1);
        assert!(!store.join("history.json").exists());
        snaps.unavailable()?;
        assert!(
            snaps
                .undo()
                .unwrap_err()
                .to_string()
                .contains("Missing file snapshot")
        );
        assert_eq!(store.read_dir()?.count(), 1);
        assert_eq!(fs::read_to_string(path)?, "next");
        Ok(())
    }
}
