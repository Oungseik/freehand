use anyhow::Result;
use freehand_shell::Snapshots;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};
use tempfile::tempdir;

#[test]
fn undo_only_the_recorded_regular_file_edits() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let root = work.path();
    fs::create_dir(root.join("dir"))?;
    fs::write(root.join("dir/script"), "hello")?;
    fs::set_permissions(root.join("dir/script"), fs::Permissions::from_mode(0o755))?;
    fs::write(root.join("old"), "before\n")?;
    let snapshots = Snapshots::new(session.path(), root);
    let start = snapshots.checkpoint(&Default::default())?;
    fs::remove_file(root.join("dir/script"))?;
    fs::remove_dir(root.join("dir"))?;
    fs::write(root.join("new"), b"b\0inary")?;
    fs::write(root.join("old"), "after\n")?;
    snapshots.finish(vec![snapshots.capture(start)?], None)?;
    let snapshots = Snapshots::new(session.path(), root);
    let patch = snapshots.diff(false, None)?;
    assert!(patch.contains("Binary files differ"), "{patch}");
    assert!(patch.contains("-before\n+after"), "{patch}");
    assert!(patch.contains("deleted file mode 100755"), "{patch}");
    let patch = snapshots.diff(false, Some(Path::new("dir")))?;
    assert!(patch.contains("dir/script") && !patch.contains("old"));
    fs::write(root.join("mine"), "manual")?;
    assert_eq!(snapshots.undo()?.len(), 3);
    assert_eq!(fs::read_to_string(root.join("dir/script"))?, "hello");
    assert_eq!(
        fs::metadata(root.join("dir/script"))?.permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(fs::read_to_string(root.join("old"))?, "before\n");
    assert_eq!(fs::read_to_string(root.join("mine"))?, "manual");
    assert!(!root.join("new").exists());
    assert!(snapshots.undo().is_err());
    Ok(())
}

#[test]
fn subsequent_edits_block_the_entire_restore_until_resolved() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let root = work.path();
    let snapshots = Snapshots::new(session.path(), root);
    let start = snapshots.checkpoint(&Default::default())?;
    fs::write(root.join("first"), "agent")?;
    fs::write(root.join("last"), "agent")?;
    snapshots.finish(vec![snapshots.capture(start)?], None)?;
    fs::write(root.join("last"), "manual")?;
    assert!(snapshots.undo().unwrap_err().to_string().contains("last"));
    assert_eq!(fs::read_to_string(root.join("first"))?, "agent");
    assert_eq!(fs::read_to_string(root.join("last"))?, "manual");
    fs::write(root.join("last"), "agent")?;
    assert_eq!(snapshots.undo()?.len(), 2);
    Ok(())
}

#[test]
fn undo_stack_and_diff_across_turns() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let snaps = Snapshots::new(session.path(), work.path());
    let path = work.path().join("art");
    for content in ["one\n", "two\n"] {
        let checkpoint = snaps.checkpoint(&Default::default())?;
        fs::write(&path, content)?;
        snaps.finish(vec![snaps.capture(checkpoint)?], None)?;
    }
    assert!(snaps.diff(false, None)?.contains("-one"));
    assert!(!snaps.diff(true, None)?.contains("-one"));
    snaps.undo()?;
    assert_eq!(fs::read_to_string(&path)?, "one\n");
    snaps.undo()?;
    assert!(!path.exists());
    Ok(())
}

#[test]
fn skip_ignored_oversized_and_nested_paths_even_after_rules_change() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let root = work.path();
    let snaps = Snapshots::new(session.path(), root);
    fs::write(root.join(".gitignore"), "hidden/\nignored\n")?;
    fs::create_dir(root.join("hidden"))?;
    fs::create_dir(root.join(".git"))?;
    fs::create_dir_all(root.join("nested/.git"))?;
    let skip = ["hidden/file", "ignored", ".git/index", "nested/test"];
    for path in skip {
        fs::write(root.join(path), "original")?;
    }
    fs::write(root.join("large"), vec![b'x'; 1_048_577])?;
    let start = snaps.checkpoint(&Default::default())?;
    for path in skip {
        fs::write(root.join(path), "changed")?;
    }
    fs::write(root.join("large"), "small")?;
    fs::write(root.join(".gitignore"), "")?;
    snaps.finish(vec![snaps.capture(start)?], None)?;
    let changes = snaps.undo()?;
    assert_eq!(changes, [Path::new(".gitignore")]);
    for path in skip {
        assert_eq!(fs::read_to_string(root.join(path))?, "changed");
    }
    assert_eq!(fs::read_to_string(root.join("large"))?, "small");
    Ok(())
}

#[test]
fn replaced_parent_cannot_redirect_undo_to_another_directory() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let other = tempdir()?;
    let root = work.path();
    let snaps = Snapshots::new(session.path(), root);
    fs::create_dir(root.join("real"))?;
    fs::write(root.join("real/file"), "old")?;
    let checkpoint = snaps.checkpoint(&Default::default())?;
    fs::remove_file(root.join("real/file"))?;
    snaps.finish(vec![snaps.capture(checkpoint)?], None)?;
    fs::remove_dir(root.join("real"))?;
    symlink(other.path(), root.join("real"))?;
    assert!(snaps.undo().is_err());
    assert!(!other.path().join("file").exists());
    Ok(())
}

#[test]
fn multi_turn_restore_validates_the_whole_chain_before_writing() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let snaps = Snapshots::new(session.path(), work.path());
    let file = work.path().join("choice");
    let extra = work.path().join("extra");
    for (prompt, content) in [("keep", "old"), ("target", "one"), ("later", "two")] {
        let checkpoint = snaps.checkpoint(&Default::default())?;
        fs::write(&file, content)?;
        snaps.finish(vec![snaps.capture(checkpoint)?], Some(prompt.into()))?;
    }
    fs::write(&file, "manual")?;
    let checkpoint = snaps.checkpoint(&Default::default())?;
    fs::write(&file, "three")?;
    fs::write(&extra, "later")?;
    snaps.finish(vec![snaps.capture(checkpoint)?], None)?;
    assert!(
        snaps
            .undo_from("target")
            .unwrap_err()
            .to_string()
            .contains("between turns")
    );
    assert_eq!(fs::read_to_string(&extra)?, "later");
    assert_eq!(fs::read_to_string(&file)?, "three");
    snaps.undo()?;
    assert_eq!(fs::read_to_string(&file)?, "manual");
    assert!(
        snaps
            .undo_from("target")
            .unwrap_err()
            .to_string()
            .contains("after the turn")
    );
    fs::write(&file, "two")?;
    snaps.undo_from("target")?;
    assert_eq!(fs::read_to_string(&file)?, "old");
    assert!(snaps.undo_from("target").is_err());
    snaps.undo()?;
    assert!(!file.exists());
    Ok(())
}

#[test]
fn missing_checkpoint_blocks_undo_without_disabling_new_turns() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let snaps = Snapshots::new(session.path(), work.path());
    let file = work.path().join("example");
    let first = snaps.checkpoint(&Default::default())?;
    fs::write(&file, "keep")?;
    snaps.finish(vec![snaps.capture(first)?], Some("first".into()))?;
    snaps.unavailable()?;
    let later = snaps.checkpoint(&Default::default())?;
    fs::write(&file, "later")?;
    snaps.finish(vec![snaps.capture(later)?], Some("later".into()))?;
    assert!(!snaps.has_prompt("first")?);
    assert!(snaps.undo_from("first").is_err());
    assert_eq!(fs::read_to_string(&file)?, "later");
    snaps.undo()?;
    assert!(snaps.undo().is_err());
    assert_eq!(fs::read_to_string(file)?, "keep");
    Ok(())
}

#[test]
fn partial_downloads_and_growing_files_are_never_restored_as_deletions() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let root = work.path();
    let snaps = Snapshots::new(session.path(), root);
    fs::create_dir(root.join("package.DOWNLOAD"))?;
    let partials = [
        "video.Part",
        "tmp.CRDOWNLOAD",
        "data.download",
        "package.DOWNLOAD/data",
    ];
    for name in partials {
        fs::write(root.join(name), "in progress")?;
    }
    fs::write(root.join("growing"), "small")?;
    let start = snaps.checkpoint(&Default::default())?;
    for name in partials {
        fs::write(root.join(name), "x")?;
    }
    fs::write(root.join("growing"), vec![0; 1_048_577])?;
    fs::write(root.join("ordinary.part.txt"), "tracked")?;
    snaps.finish(vec![snaps.capture(start)?], None)?;
    assert_eq!(snaps.undo()?, [Path::new("ordinary.part.txt")]);
    assert_eq!(fs::metadata(root.join("growing"))?.len(), 1_048_577);
    for name in partials {
        assert_eq!(fs::read_to_string(root.join(name))?, "x");
    }
    Ok(())
}

#[test]
fn rolling_history_keeps_shared_versions_until_the_last_reference_is_undone() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let snaps = Snapshots::new(session.path(), work.path());
    let path = work.path().join("choice");
    let store = session.path().join(".state/snapshots");
    fs::write(&path, "initial\n")?;
    for name in ["first", "second"] {
        let start = snaps.checkpoint(&Default::default())?;
        fs::write(&path, format!("{name}\n"))?;
        snaps.finish(vec![snaps.capture(start)?], Some(name.into()))?;
    }
    for i in 3..=100 {
        snaps.finish(vec![], Some(i.to_string()))?;
    }
    assert!(snaps.has_prompt("first")?);
    assert_eq!(store.read_dir()?.count(), 4); // Three versions and history.json.
    snaps.finish(vec![], Some("101".into()))?;
    let resumed = Snapshots::new(session.path(), work.path());
    assert!(!resumed.has_prompt("first")?);
    assert!(resumed.undo_from("first").is_err());
    assert!(resumed.has_prompt("second")? && resumed.has_prompt("101")?);
    assert!(resumed.diff(true, None)?.contains("-first\n+second"));
    assert_eq!(store.read_dir()?.count(), 3);
    resumed.undo_from("second")?;
    assert_eq!(fs::read_to_string(&path)?, "first\n");
    assert_eq!(store.read_dir()?.count(), 1);
    assert!(resumed.undo().is_err());
    Ok(())
}

#[test]
fn publishing_a_split_turn_only_keeps_its_endpoints() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let snaps = Snapshots::new(session.path(), work.path());
    let path = work.path().join("choice");
    let store = session.path().join(".state/snapshots");
    let mut segments = vec![];
    for name in ["intermediate", "final"] {
        let start = snaps.checkpoint(&Default::default())?;
        fs::write(&path, name)?;
        segments.push(snaps.capture_after(start, &segments)?);
    }
    snaps.finish(segments, Some("split".into()))?;
    assert_eq!(store.read_dir()?.count(), 2);
    assert!(snaps.diff(false, None)?.contains("+final"));
    snaps.undo()?;
    assert!(!path.exists());
    Ok(())
}

#[test]
fn capture_rejects_damaged_or_linked_versions_before_reuse() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let snaps = Snapshots::new(session.path(), work.path());
    let path = work.path().join("file");
    let start = snaps.checkpoint(&Default::default())?;
    fs::write(&path, "one")?;
    snaps.finish(vec![snaps.capture(start)?], None)?;
    let store = session.path().join(".state/snapshots");
    let history = store.join("history.json");
    let original = fs::read(&history)?;
    use sha2::{Digest, Sha256};
    let blob = store.join(format!("{:x}", Sha256::digest(b"one")));

    let start = snaps.checkpoint(&Default::default())?;
    fs::write(&path, "two")?;
    fs::write(&blob, "bad")?; // Same length as the expected before-version.
    assert!(snaps.capture(start).is_err());
    assert_eq!(fs::read(&blob)?, b"bad");

    fs::write(&blob, "one")?;
    fs::hard_link(&blob, session.path().join("other"))?;
    fs::write(&path, "one")?;
    let start = snaps.checkpoint(&Default::default())?;
    fs::write(&path, "two")?;
    assert!(snaps.capture(start).is_err());
    assert!(snaps.diff(false, None).is_err());
    assert_eq!(fs::read(&history)?, original);
    assert_eq!(fs::read(path)?, b"two");
    Ok(())
}
