//! One private content store per session. The caller holds the session lock
//! from before the first capture until publication, or throughout collection.
use super::{Change, MAX_FILE, Turn};
use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{Mode, OFlags, mkdirat, open, openat},
    io::Errno,
};
use serde::de::{Deserializer, Error as _, MapAccess, Visitor};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{BufReader, BufWriter, ErrorKind},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    path::{Component, Path, PathBuf},
};
use tempfile::NamedTempFile;

const MAX_POINTS: usize = 100;
const HISTORY: &str = "history.json";

// Pin the private directory so that neither a renamed directory nor a
// substituted symlink can redirect publication or cleanup to another tree.
pub(super) struct Store {
    _dir: OwnedFd,
    pub path: PathBuf,
}

impl Store {
    pub fn open(session: &Path, create: bool) -> Result<Self> {
        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut dir = open(session, flags, Mode::empty())?;
        for name in [".state", "snapshots"] {
            if create {
                match mkdirat(&dir, name, Mode::RWXU) {
                    Ok(()) | Err(Errno::EXIST) => (),
                    Err(e) => return Err(e.into()),
                }
            }
            dir = openat(&dir, name, flags, Mode::empty())?;
        }
        let path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        Ok(Self { _dir: dir, path })
    }
}

pub(super) fn regular(path: &Path) -> std::io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = File::from(open(path, flags, Mode::empty())?);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(std::io::Error::other(
            "Expected a private regular snapshot file",
        ));
    }
    Ok(file)
}

// Serde's normal map decoding silently replaces duplicate keys. That would
// hide live references from both checkpoint rotation and garbage collection.
pub(super) fn read_changes<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<PathBuf, Change>, D::Error> {
    struct Changes;
    impl<'de> Visitor<'de> for Changes {
        type Value = BTreeMap<PathBuf, Change>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("unique relative snapshot paths")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut changes = BTreeMap::new();
            while let Some((path, change)) = map.next_entry::<PathBuf, Change>()? {
                if path.file_name().is_none()
                    || path.as_os_str().as_encoded_bytes().contains(&0)
                    || !path
                        .components()
                        .all(|c| matches!(c, Component::Normal(n) if n != ".git"))
                {
                    return Err(A::Error::custom("Unsafe undo path"));
                }
                if change.before.is_none() && change.after.is_none() {
                    return Err(A::Error::custom("Invalid empty snapshot change"));
                }
                for version in change.before.iter().chain(&change.after) {
                    version.validate().map_err(A::Error::custom)?;
                }
                if changes.insert(path, change).is_some() {
                    return Err(A::Error::custom("Duplicate undo path"));
                }
            }
            Ok(changes)
        }
    }
    deserializer.deserialize_map(Changes)
}

fn digests(turns: &[Turn]) -> impl Iterator<Item = &str> {
    turns
        .iter()
        .flat_map(|t| t.changes.values())
        .flat_map(|c| c.before.iter().chain(&c.after))
        .map(|v| v.digest.as_str())
}

fn read(store: &Path) -> Result<Option<Vec<Turn>>> {
    let file = match regular(&store.join(HISTORY)) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let turns: Vec<Turn> = serde_json::from_reader(BufReader::new(file))?;
    // Validate even the part that will be dropped before treating any blob as garbage.
    for turn in &turns {
        ensure!(
            turn.root.is_absolute() && (!turn.unavailable || turn.changes.is_empty()),
            "Invalid snapshot checkpoint"
        );
    }
    Ok(Some(turns))
}

pub(super) fn history(store: &Path) -> Result<Vec<Turn>> {
    let mut turns = read(store)?.unwrap_or_default();
    // Older builds wrote unbounded histories. Reads never mutate them.
    turns.drain(..turns.len().saturating_sub(MAX_POINTS));
    Ok(turns)
}

fn publish(store: &Path, turns: &[Turn]) -> Result<()> {
    let mut writer = BufWriter::new(NamedTempFile::new_in(store)?);
    serde_json::to_writer(&mut writer, turns)?;
    let temp = writer.into_inner()?;
    temp.as_file().sync_all()?;
    temp.persist(store.join(HISTORY))?;
    Ok(())
}

pub(super) fn append(store: &Path, turn: Turn, sweep: bool) -> Result<()> {
    let mut turns = read(store)?.unwrap_or_default();
    turns.push(turn);
    let (expired, retained) = turns.split_at(turns.len().saturating_sub(MAX_POINTS));
    if sweep {
        return save_and_collect(store, retained);
    }
    publish(store, retained)?;
    // A normal append can only release versions in the evicted prefix. Avoid
    // walking the store on every turn once the window is full.
    let mut unused: HashSet<_> = digests(expired).collect();
    for digest in digests(retained) {
        if unused.is_empty() {
            break;
        }
        unused.remove(digest);
    }
    if !unused.is_empty() && sync_history(store).is_ok() {
        for digest in unused {
            let _ = reclaim(&store.join(digest), false);
        }
    }
    Ok(())
}

// The rename must be durable before deleting anything referenced by the
// previous index. On failure, leave the new index intact and defer cleanup.
fn sync_history(store: &Path) -> Result<()> {
    File::open(store)?.sync_all()?;
    Ok(())
}

pub(super) fn save_and_collect(store: &Path, retained: &[Turn]) -> Result<()> {
    publish(store, retained)?;
    // The new history is authoritative. A cleanup failure is not a failed
    // checkpoint or undo: explicit gc can retry any leftover files.
    let _ = collect(store, retained, false);
    Ok(())
}

#[derive(Default, Debug)]
pub struct SnapshotCleanup {
    pub checkpoints: usize,
    pub blobs: usize,
    pub bytes: u64,
}

/// Preview or reclaim unused versions under an existing session lock. Never
/// infer an empty history from a missing, unreadable or unsupported index.
pub fn collect_snapshots(session: &Path, dry: bool) -> Result<SnapshotCleanup> {
    let store = &Store::open(session, false)?.path;
    let turns = read(store)?.context("Missing snapshot history")?;
    collect(store, &turns, dry)
}

pub(super) fn digest_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// Only private regular files are ours to reclaim. Never follow a link,
// descend into a directory, or count bytes shared by a hard link.
fn reclaim(path: &Path, dry: bool) -> Result<Option<u64>> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Ok(None);
    }
    if !dry {
        fs::remove_file(path)?;
    }
    Ok(Some(meta.len()))
}

// Before a full sweep, check that the retained index still points at private
// files. Content verification belongs to reuse/load, not a multi-GiB gc scan.
fn collect(store: &Path, turns: &[Turn], dry: bool) -> Result<SnapshotCleanup> {
    let checkpoints = turns.len().saturating_sub(MAX_POINTS);
    let retained = &turns[checkpoints..];
    let live: HashSet<_> = digests(retained).collect();
    for digest in &live {
        let meta = store
            .join(digest)
            .symlink_metadata()
            .context("Missing snapshot version")?;
        ensure!(
            meta.is_file() && meta.nlink() == 1 && meta.len() <= MAX_FILE,
            "Invalid snapshot version"
        );
    }
    if !dry {
        if checkpoints != 0 {
            publish(store, retained)?;
        }
        sync_history(store)?;
    }
    let mut report = SnapshotCleanup {
        checkpoints,
        ..Default::default()
    };
    for entry in fs::read_dir(store)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if digest_name(name)
            && !live.contains(name)
            && let Some(size) = reclaim(&entry.path(), dry)?
        {
            report.blobs += 1;
            report.bytes += size;
        }
    }
    Ok(report)
}
