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

#[test]
fn undo_checks_only_recorded_paths_even_beyond_the_scan_limit() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let root = work.path();
    let snaps = Snapshots::new(session.path(), root);
    let start = snaps.checkpoint(&Default::default())?;
    fs::write(root.join("task[1]"), "agent")?;
    snaps.finish(vec![snaps.capture(start)?], Some("edit".into()))?;
    fs::write(root.join("task1"), "manual")?;
    let other = root.join("unrelated");
    fs::create_dir(&other)?;
    for i in 0..65 {
        fs::File::create(other.join(i.to_string()))?.set_len(1 << 20)?;
    }
    assert_eq!(snaps.undo()?, [Path::new("task[1]")]);
    assert_eq!(fs::read(root.join("task1"))?, b"manual");
    assert_eq!(other.read_dir()?.count(), 65);
    Ok(())
}

#[test]
fn empty_prompt_rewind_keeps_the_individual_undo_points() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let snaps = Snapshots::new(session.path(), work.path());
    let path = work.path().join("file");
    let start = snaps.checkpoint(&Default::default())?;
    fs::write(&path, "temporary")?;
    snaps.finish(vec![snaps.capture(start)?], Some("start".into()))?;
    let start = snaps.checkpoint(&Default::default())?;
    fs::remove_file(&path)?;
    snaps.finish(vec![snaps.capture(start)?], None)?;
    snaps.finish(vec![], Some("empty".into()))?;
    assert!(snaps.undo_from("start")?.is_empty());
    assert!(snaps.has_prompt("start")? && snaps.has_prompt("empty")?);
    assert!(snaps.undo()?.is_empty()); // /undo still steps past an empty turn.
    assert_eq!(snaps.undo()?.len(), 1);
    assert_eq!(fs::read(path)?, b"temporary");
    Ok(())
}

#[test]
fn preview_is_read_only_and_confirmation_rechecks_the_plan_and_saved_data() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let snaps = Snapshots::new(session.path(), work.path());
    let store = session.path().join(".state/snapshots");
    assert!(!snaps.has_prompt("edit")?);
    assert!(snaps.preview_from("edit").is_err());
    assert!(!store.exists());

    let first = work.path().join("first");
    let last = work.path().join("last");
    fs::create_dir(&last)?;
    fs::write(last.join("file"), "old")?;
    let start = snaps.checkpoint(&Default::default())?;
    fs::write(&first, "one")?;
    fs::remove_dir_all(&last)?;
    snaps.finish(vec![snaps.capture(start)?], Some("edit".into()))?;
    let history = store.join("history.json");
    let original = fs::read(&history)?;
    let preview = snaps.preview_from("edit")?;
    assert_eq!(
        preview.files().collect::<Vec<_>>(),
        [(Path::new("first"), true), (Path::new("last/file"), false)]
    );
    assert!(!last.exists());
    assert_eq!(fs::read(&history)?, original);

    let json: serde_json::Value = serde_json::from_slice(&original)?;
    let blob = store.join(
        json[0]["changes"]["last/file"]["before"]["digest"]
            .as_str()
            .unwrap(),
    );
    fs::remove_file(&blob)?;
    assert!(snaps.confirm_from("edit", &preview).is_err());
    fs::write(&blob, "bad")?;
    assert!(snaps.preview_from("edit").is_err());
    assert!(snaps.confirm_from("edit", &preview).is_err());
    assert_eq!(fs::read(&first)?, b"one");
    assert_eq!(fs::read(&history)?, original);
    assert!(!last.exists());
    fs::write(&blob, "old")?;

    let start = snaps.checkpoint(&Default::default())?;
    fs::write(&first, "two")?;
    snaps.finish(vec![snaps.capture(start)?], None)?;
    assert!(
        snaps
            .confirm_from("edit", &preview)
            .unwrap_err()
            .to_string()
            .contains("history changed")
    );
    assert_eq!(fs::read(&first)?, b"two");
    assert!(!last.exists());
    let next = snaps.preview_from("edit")?;
    assert_eq!(snaps.confirm_from("edit", &next)?, 2);
    assert_eq!(fs::read(last.join("file"))?, b"old");
    assert!(!first.exists());
    Ok(())
}

#[test]
fn newly_ignored_linked_or_nested_targets_block_all_writes() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let root = work.path();
    let snaps = Snapshots::new(session.path(), root);
    let first = root.join("first");
    let dir = root.join("later");
    let file = dir.join("file");
    fs::create_dir(&dir)?;
    let start = snaps.checkpoint(&Default::default())?;
    fs::write(&first, "one")?;
    fs::write(&file, "two")?;
    snaps.finish(vec![snaps.capture(start)?], Some("edit".into()))?;
    let preview = snaps.preview_from("edit")?;
    let blocked = || -> Result<()> {
        assert!(snaps.confirm_from("edit", &preview).is_err());
        assert!(snaps.undo().is_err());
        assert_eq!(fs::read(&first)?, b"one");
        assert_eq!(fs::read(&file)?, b"two");
        Ok(())
    };
    for (rule, text) in [
        (root.join(".gitignore"), "/later/"),
        (dir.join(".gitignore"), "/file"),
        (dir.join(".git"), "gitdir: elsewhere"),
    ] {
        fs::write(&rule, text)?;
        blocked()?;
        fs::remove_file(rule)?;
    }
    let manual = root.join("manual");
    fs::hard_link(&file, &manual)?;
    blocked()?;
    fs::remove_file(&file)?;
    symlink(&manual, &file)?;
    blocked()?;
    fs::remove_file(&file)?;
    fs::rename(&manual, &file)?;
    fs::write(dir.join(".gitignore"), "*\n!file\n")?;
    assert_eq!(snaps.confirm_from("edit", &preview)?, 2);
    Ok(())
}

#[test]
fn conflicting_file_and_parent_restores_never_write_a_partial_range() -> Result<()> {
    let work = tempdir()?;
    let session = tempdir()?;
    let snaps = Snapshots::new(session.path(), work.path());
    let path = work.path().join("name");
    fs::write(&path, "first")?;
    let start = snaps.checkpoint(&Default::default())?;
    fs::remove_file(&path)?;
    snaps.finish(vec![snaps.capture(start)?], Some("edit".into()))?;
    // Between turns a manual edit reused the name as a directory.
    fs::create_dir(&path)?;
    fs::write(path.join("file"), "later")?;
    let start = snaps.checkpoint(&Default::default())?;
    fs::remove_dir_all(&path)?;
    snaps.finish(vec![snaps.capture(start)?], None)?;
    assert!(snaps.undo_from("edit").is_err());
    assert!(!path.exists());
    assert!(snaps.preview_from("edit").is_err());
    assert!(snaps.has_prompt("edit")?);
    Ok(())
}
