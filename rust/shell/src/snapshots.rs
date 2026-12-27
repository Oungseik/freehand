//! File-only undo. Never consult or mutate the project's Git index.
//! Store only changes made during active portions of a turn.
use anyhow::{Context, Result, bail, ensure};
use ignore::WalkBuilder;
use rustix::fs::{AtFlags, Mode, OFlags, mkdirat, openat, statat, unlinkat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use similar::TextDiff;
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, Permissions},
    io::{ErrorKind, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

const MAX_FILE: u64 = 1024 * 1024;
const MAX_TREE: usize = 64 * 1024 * 1024;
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

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Version {
    digest: String,
    mode: u32,
}

#[derive(Clone, Serialize, Deserialize)]
struct Change {
    before: Option<Version>,
    after: Option<Version>,
}

#[derive(Serialize, Deserialize)]
pub struct Turn {
    #[serde(default)]
    unavailable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    root: PathBuf,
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
        if !path.try_exists()? {
            let mut temp = NamedTempFile::new_in(store)?;
            temp.write_all(&self.data)?;
            temp.persist(path)?;
        }
        Ok(version)
    }
}

impl Version {
    fn load(&self, store: &Path) -> Result<Vec<u8>> {
        ensure!(
            self.digest.len() == 64
                && self.digest.bytes().all(|b| b.is_ascii_hexdigit())
                && self.mode <= 0o777,
            "Invalid snapshot file metadata"
        );
        let mut data = Vec::new();
        File::open(store.join(&self.digest))?
            .take(MAX_FILE + 1)
            .read_to_end(&mut data)?;
        ensure!(
            format!("{:x}", Sha256::digest(&data)) == self.digest,
            "Damaged undo snapshot"
        );
        Ok(data)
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
        let session = session.canonicalize()?;
        let private = match session
            .parent()
            .filter(|p| p.ends_with("sessions"))
            .and_then(Path::parent)
        {
            Some(home) if home.starts_with(root) && home != root => home.to_owned(),
            _ => session,
        };
        let walk = WalkBuilder::new(root)
            .hidden(false)
            .ignore(false)
            .require_git(false)
            .current_dir(root)
            .filter_entry(move |e| {
                if e.depth() == 0 {
                    return true;
                }
                if e.path() == private
                    || e.file_name().to_str().is_none()
                    || e.file_name() == ".git"
                {
                    return false;
                }
                if e.file_type().is_some_and(|kind| kind.is_dir()) {
                    return !matches!(
                        e.file_name().to_str(),
                        Some(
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
                    ) && e.path().join(".git").symlink_metadata().is_err();
                }
                e.path().extension().is_none_or(|ext| ext != "pyc")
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

    fn store(&self) -> Result<PathBuf> {
        let mut path = self.session.clone();
        for name in [".state", "snapshots"] {
            path.push(name);
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    ensure!(
                        path.symlink_metadata()?.is_dir(),
                        "Unsafe snapshot directory"
                    );
                }
                result => result?,
            }
        }
        Ok(path)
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
        let changes = changes(segments.into_iter(), Some(&root))?;
        let store = self.store()?;
        let mut turns = history(&store)?;
        turns.push(Turn {
            root,
            unavailable,
            prompt,
            changes,
        });
        save_history(&store, &turns)
    }

    /// Save changed contents, but don't publish a partial turn to history.
    pub fn capture(&self, checkpoint: Checkpoint) -> Result<Turn> {
        let Checkpoint { root, mut before } = checkpoint;
        ensure!(
            self.root()? == root,
            "Working directory changed during the turn"
        );
        // Drop matching pairs as we walk. Still finish the scan (including the
        // size and exclusion checks) before writing any changed file to disk.
        let after = Tree::scan(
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
        let store = self.store()?;
        let mut changes = BTreeMap::new();
        for path in before.files.keys().chain(after.files.keys()) {
            if changes.contains_key(path) || before.omitted(path) || after.omitted(path) {
                continue;
            }
            let save = |file: &Contents| file.save(&store);
            changes.insert(
                path.clone(),
                Change {
                    before: before.files.get(path).map(save).transpose()?,
                    after: after.files.get(path).map(save).transpose()?,
                },
            );
        }
        Ok(Turn {
            root,
            unavailable: false,
            changes,
            prompt: None,
        })
    }

    /// Compare recorded start and end versions. Later manual edits are excluded.
    pub fn diff(&self, all: bool, path: Option<&Path>) -> Result<String> {
        let store = self.store()?;
        let mut turns = history(&store)?;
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
                .map(|v| v.load(&store))
                .transpose()?
                .unwrap_or_default();
            let new = after
                .map(|v| v.load(&store))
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

    pub fn has_prompt(&self, prompt: &str) -> Result<bool> {
        Ok(history(&self.store()?)?
            .iter()
            .rev()
            .take_while(|t| !t.unavailable)
            .any(|t| t.prompt.as_deref() == Some(prompt)))
    }

    pub fn undo(&self) -> Result<Vec<PathBuf>> {
        self.restore_from(None)
    }

    /// Restore the selected submission and everything recorded since it. A missing
    /// snapshot (e.g. after /undo) must never fall back to an unrelated turn.
    pub fn undo_from(&self, prompt: &str) -> Result<Vec<PathBuf>> {
        self.restore_from(Some(prompt))
    }

    fn restore_from(&self, prompt: Option<&str>) -> Result<Vec<PathBuf>> {
        let store = self.store()?;
        let mut turns = history(&store)?;
        let start = match prompt {
            None => turns.len().checked_sub(1).context("No turn to undo")?,
            Some(id) => turns
                .iter()
                .position(|t| t.prompt.as_deref() == Some(id))
                .context("No file snapshot for this prompt")?,
        };
        let root = self.root()?;
        let changes = changes(turns.drain(start..), Some(&root))?;
        if changes.is_empty() {
            save_history(&store, &turns)?;
            return Ok(vec![]);
        }
        let current = Tree::scan(
            &root,
            &self.session,
            &CancellationToken::new(),
            |path, _| changes.contains_key(path),
        )?;
        let mut plan = Vec::new();
        for (path, change) in &changes {
            ensure!(
                path.file_name().is_some()
                    && path
                        .components()
                        .all(|c| matches!(c, Component::Normal(n) if n != ".git")),
                "Unsafe undo path {}",
                path.display()
            );
            let actual = current.files.get(path).map(Contents::version);
            ensure!(
                !current.omitted(path)
                    && actual == change.after
                    && (actual.is_some() || root.join(path).symlink_metadata().is_err()),
                "{} changed after the turn. Nothing was restored.",
                path.display()
            );
            let old = change
                .before
                .as_ref()
                .map(|v| -> Result<_> { Ok((v.load(&store)?, v.mode)) })
                .transpose()?;
            plan.push((path, old, &change.after));
        }
        for (path, old, expected) in plan {
            restore(&root, path, old, expected)
                .with_context(|| format!("Cannot restore {}", path.display()))?;
        }
        save_history(&store, &turns)?;
        Ok(changes.into_keys().collect())
    }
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

fn history(store: &Path) -> Result<Vec<Turn>> {
    match File::open(store.join("history.json")) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        file => Ok(serde_json::from_reader(file?)?),
    }
}

fn save_history(store: &Path, turns: &[Turn]) -> Result<()> {
    let mut temp = NamedTempFile::new_in(store)?;
    serde_json::to_writer(temp.as_file_mut(), turns)?;
    temp.persist(store.join("history.json"))?;
    Ok(())
}

// Open each directory under the previous descriptor, so a replaced parent
// cannot redirect an undo through a symbolic link outside the work tree.
fn restore(
    root: &Path,
    path: &Path,
    old: Option<(Vec<u8>, u32)>,
    expected: &Option<Version>,
) -> Result<()> {
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut parent = rustix::fs::open(root, flags, Mode::empty())?;
    for name in path.parent().context("Missing parent")? {
        parent = match openat(&parent, name, flags, Mode::empty()) {
            Err(Errno::NOENT) if expected.is_none() => {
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
    let name = path.file_name().context("Missing file name")?;
    if let Some(version) = expected {
        let fd = openat(
            &parent,
            name,
            OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut current = Contents::default();
        ensure!(
            current.read_from(fd.into())? && current.version() == *version,
            "File changed during undo"
        );
    }
    if let Some((data, mode)) = old {
        // Linux procfs gives tempfile the pinned parent while keeping the
        // temporary file on the destination filesystem for atomic rename.
        let dir = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd()));
        let mut temp = NamedTempFile::new_in(&dir)?;
        temp.write_all(&data)?;
        temp.as_file()
            .set_permissions(Permissions::from_mode(mode))?;
        if expected.is_some() {
            temp.persist(dir.join(name))?;
        } else {
            temp.persist_noclobber(dir.join(name))?;
        }
    } else if expected.is_some() {
        unlinkat(&parent, name, AtFlags::empty())?;
    } else {
        bail!("Invalid empty change");
    }
    Ok(())
}
