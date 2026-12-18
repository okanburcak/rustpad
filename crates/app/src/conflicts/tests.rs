use super::*;
use crate::ports::gtk_thread;
use gtk::prelude::*;
use rustpad_contracts::{DocumentId, Edit};
use rustpad_editor::{EditorEngine, MemoryEngine};
use rustpad_storage::files::LocalFiles;
use rustpad_storage::watch::{ChangeKind, FileWatcher, WatchEvent};
use rustpad_storage::{LineEnding, StorageError};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t060-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn append_edit(engine: &MemoryEngine, added: &str) {
    let current = engine.text();
    engine
        .replace(
            engine.version(),
            &Edit {
                range: current.len()..current.len(),
                replacement: added.to_owned(),
            },
        )
        .unwrap();
}

fn conflict_for(
    scratch: &Scratch,
    name: &str,
    base: &str,
    external: Option<&str>,
) -> (PathBuf, FileWatcher, MemoryEngine, Conflict) {
    let path = scratch.path(name);
    fs::write(&path, base).unwrap();
    let watcher = FileWatcher::new(&path);
    let engine = MemoryEngine::new();
    engine.load(base);
    append_edit(&engine, "local\n");
    if let Some(text) = external {
        fs::write(&path, text).unwrap();
    } else {
        fs::remove_file(&path).unwrap();
    }
    let event = watcher.poll().expect("external change event");
    let mut manager = ConflictManager::new();
    let outcome = manager.on_watch_event(
        engine.version().document,
        &path,
        &engine,
        true,
        &LocalFiles,
        &event,
    );
    let conflict = match outcome {
        ChangeOutcome::NeedsChoice(conflict) => conflict,
        other => panic!("expected conflict, got {other:?}"),
    };
    (path, watcher, engine, conflict)
}

#[test]
fn t060_clean_file_reloads_automatically_after_external_edit() {
    let scratch = Scratch::new("clean_reload");
    let path = scratch.path("clean.txt");
    fs::write(&path, b"base\n").unwrap();
    let watcher = FileWatcher::new(&path);
    let engine = MemoryEngine::new();
    engine.load("base\n");
    let document = engine.version().document;
    let mut manager = ConflictManager::new();
    assert_eq!(
        manager
            .track_opened(document, &LocalFiles, &path)
            .unwrap()
            .text,
        "base\n"
    );

    fs::write(&path, b"external\n").unwrap();
    let outcome = manager
        .poll_document(document, &path, &engine, false, &LocalFiles, &watcher)
        .expect("change reported");
    match outcome {
        ChangeOutcome::Reloaded {
            disk,
            path: changed,
            ..
        } => {
            assert_eq!(changed, path);
            assert_eq!(disk.text, "external\n");
        }
        other => panic!("expected automatic reload, got {other:?}"),
    }
    assert_eq!(engine.text(), "external\n");
    assert!(!manager.has_pending());
    assert_eq!(manager.baseline(document).unwrap().text, "external\n");
    assert_eq!(watcher.poll(), None, "reload did not loop");
}

#[test]
fn t060_clean_rename_follows_new_path_and_content() {
    let scratch = Scratch::new("clean_rename");
    let old = scratch.path("old.txt");
    let new = scratch.path("new.txt");
    fs::write(&old, b"base\n").unwrap();
    let watcher = FileWatcher::new(&old);
    let engine = MemoryEngine::new();
    engine.load("base\n");
    let document = engine.version().document;
    let mut manager = ConflictManager::new();

    fs::rename(&old, &new).unwrap();
    fs::write(&new, b"renamed content\n").unwrap();
    let event = watcher.poll().expect("rename reported");
    let outcome = manager.on_watch_event(document, &old, &engine, false, &LocalFiles, &event);
    match outcome {
        ChangeOutcome::Renamed { from, to, disk, .. } => {
            assert_eq!(from, old);
            assert_eq!(to, new);
            assert_eq!(disk.text, "renamed content\n");
        }
        other => panic!("expected rename follow, got {other:?}"),
    }
    assert_eq!(engine.text(), "renamed content\n");
    assert!(!manager.has_pending());
    assert_eq!(manager.baseline(document).unwrap().path, new);
}

#[test]
fn t060_dirty_conflict_retains_both_versions_and_cancel_is_intact() {
    let scratch = Scratch::new("acceptance");
    let (path, _watcher, engine, conflict) =
        conflict_for(&scratch, "doc.txt", "base\n", Some("external\n"));
    let document = engine.version().document;

    // Both versions are retained at detection.
    assert_eq!(conflict.local, "base\nlocal\n");
    assert!(conflict.dirty);
    assert_eq!(conflict.disk.as_ref().unwrap().text, "external\n");
    assert_eq!(engine.text(), "base\nlocal\n");
    assert_eq!(engine.undo_depth(), 1);
    assert_eq!(fs::read_to_string(&path).unwrap(), "external\n");

    let mut manager = ConflictManager::new();
    let outcome = manager.on_watch_event(
        document,
        &path,
        &engine,
        true,
        &LocalFiles,
        &WatchEvent {
            path: path.clone(),
            kind: ChangeKind::Modified,
            version: None,
        },
    );
    let conflict = match outcome {
        ChangeOutcome::NeedsChoice(conflict) => conflict,
        other => panic!("expected retained conflict, got {other:?}"),
    };
    assert_eq!(conflict.local, "base\nlocal\n");
    assert_eq!(conflict.disk.as_ref().unwrap().text, "external\n");

    // Compare never mutates anything and keeps the conflict pending.
    let compared = manager
        .resolve(document, ConflictChoice::Compare, &engine)
        .unwrap();
    match compared {
        ResolutionOutcome::Compared(comparison) => {
            assert_eq!(comparison.local, "base\nlocal\n");
            assert_eq!(comparison.external.as_deref(), Some("external\n"));
        }
        other => panic!("expected comparison, got {other:?}"),
    }
    assert!(manager.pending(document).is_some());
    assert_eq!(engine.text(), "base\nlocal\n");
    assert_eq!(engine.undo_depth(), 1);
    assert_eq!(fs::read_to_string(&path).unwrap(), "external\n");

    // Cancel leaves buffer, disk and undo history intact.
    let cancelled = manager
        .resolve(document, ConflictChoice::Cancel, &engine)
        .unwrap();
    assert!(matches!(cancelled, ResolutionOutcome::Cancelled { .. }));
    assert_eq!(engine.text(), "base\nlocal\n");
    assert_eq!(engine.undo_depth(), 1);
    assert_eq!(fs::read_to_string(&path).unwrap(), "external\n");
    assert!(manager.pending(document).is_some());
    assert!(
        engine.undo(),
        "undo history survived the cancelled conflict"
    );
    assert_eq!(engine.text(), "base\n");
}

#[test]
fn t060_keep_local_preserves_buffer_and_acknowledges_disk_for_next_save() {
    let scratch = Scratch::new("keep");
    let (path, _watcher, engine, conflict) =
        conflict_for(&scratch, "keep.txt", "base\n", Some("external\n"));
    let document = engine.version().document;
    let mut manager = ConflictManager::new();
    manager.on_watch_event(
        document,
        &path,
        &engine,
        true,
        &LocalFiles,
        &WatchEvent {
            path: path.clone(),
            kind: ChangeKind::Modified,
            version: None,
        },
    );

    let outcome = manager
        .resolve(document, ConflictChoice::KeepLocal, &engine)
        .unwrap();
    match outcome {
        ResolutionOutcome::KeptLocal {
            path: kept_path,
            local_text,
            ..
        } => {
            assert_eq!(kept_path, path);
            assert_eq!(local_text, "base\nlocal\n");
        }
        other => panic!("expected keep local, got {other:?}"),
    }
    assert!(!manager.has_pending());
    assert_eq!(engine.text(), "base\nlocal\n");
    assert_eq!(engine.undo_depth(), 1, "keep must not clear undo history");
    assert_eq!(fs::read_to_string(&path).unwrap(), "external\n");
    assert_eq!(
        manager.baseline(document).unwrap().text,
        "external\n",
        "keep acknowledges the external version without writing"
    );
    assert_eq!(conflict.local, "base\nlocal\n");

    // A later deliberate save replaces the acknowledged version.
    let result = manager
        .save_document(
            document,
            &LocalFiles,
            &path,
            "base\nlocal\n",
            FileFormat::default(),
        )
        .unwrap();
    assert!(matches!(result, WriteResult::Written(_)));
    assert_eq!(fs::read_to_string(&path).unwrap(), "base\nlocal\n");

    // A *new* external edit is caught again before writing.
    fs::write(&path, b"external again\n").unwrap();
    let blocked = manager
        .save_document(
            document,
            &LocalFiles,
            &path,
            "another local edit\n",
            FileFormat::default(),
        )
        .unwrap();
    match blocked {
        WriteResult::Conflict(conflict) => {
            assert_eq!(conflict.disk.as_ref().unwrap().text, "external again\n");
            assert_eq!(conflict.local, "another local edit\n");
        }
        other => panic!("expected recheck conflict, got {other:?}"),
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), "external again\n");
    assert!(manager.pending(document).is_some());
}

#[test]
fn t060_reload_replaces_local_buffer_with_external_version() {
    let scratch = Scratch::new("reload");
    let (path, _watcher, engine, _conflict) =
        conflict_for(&scratch, "reload.txt", "base\n", Some("external\n"));
    let document = engine.version().document;
    let mut manager = ConflictManager::new();
    manager.on_watch_event(
        document,
        &path,
        &engine,
        true,
        &LocalFiles,
        &WatchEvent {
            path: path.clone(),
            kind: ChangeKind::Modified,
            version: None,
        },
    );
    let outcome = manager
        .resolve(document, ConflictChoice::ReloadDisk, &engine)
        .unwrap();
    match outcome {
        ResolutionOutcome::Reloaded {
            path: reloaded_path,
            disk,
            ..
        } => {
            assert_eq!(reloaded_path, path);
            assert_eq!(disk.text, "external\n");
        }
        other => panic!("expected reload, got {other:?}"),
    }
    assert_eq!(engine.text(), "external\n");
    assert_eq!(
        engine.undo_depth(),
        0,
        "reload replaces history deliberately"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "external\n");
    assert!(!manager.has_pending());
    assert_eq!(manager.baseline(document).unwrap().text, "external\n");
}

#[test]
fn t060_dirty_delete_keeps_buffer_and_can_recreate_file() {
    let scratch = Scratch::new("delete");
    let path = scratch.path("deleted.txt");
    fs::write(&path, b"base\n").unwrap();
    let watcher = FileWatcher::new(&path);
    let engine = MemoryEngine::new();
    engine.load("base\n");
    append_edit(&engine, "local\n");
    let document = engine.version().document;
    let mut manager = ConflictManager::new();
    manager.track_opened(document, &LocalFiles, &path).unwrap();

    fs::remove_file(&path).unwrap();
    let event = watcher.poll().expect("delete reported");
    let outcome = manager.on_watch_event(document, &path, &engine, true, &LocalFiles, &event);
    let conflict = match outcome {
        ChangeOutcome::NeedsChoice(conflict) => conflict,
        other => panic!("expected delete conflict, got {other:?}"),
    };
    assert_eq!(conflict.change, ExternalChange::Removed);
    assert!(conflict.disk.is_none());
    assert!(conflict.disk_error.is_none());
    assert_eq!(conflict.local, "base\nlocal\n");

    // Compare still works with no external version, and reload is refused
    // without mutating the buffer or undo history.
    let compared = manager
        .resolve(document, ConflictChoice::Compare, &engine)
        .unwrap();
    match compared {
        ResolutionOutcome::Compared(comparison) => {
            assert!(comparison.external.is_none());
            assert_eq!(comparison.local, "base\nlocal\n");
        }
        other => panic!("expected comparison, got {other:?}"),
    }
    assert_eq!(
        manager.resolve(document, ConflictChoice::ReloadDisk, &engine),
        Err(ConflictError::NoExternalVersion)
    );
    assert!(manager.pending(document).is_some());
    assert_eq!(engine.text(), "base\nlocal\n");
    assert_eq!(engine.undo_depth(), 1);
    assert!(!path.exists());

    let kept = manager
        .resolve(document, ConflictChoice::KeepLocal, &engine)
        .unwrap();
    assert!(matches!(kept, ResolutionOutcome::KeptLocal { .. }));
    assert_eq!(engine.text(), "base\nlocal\n");
    assert_eq!(engine.undo_depth(), 1);
    assert!(!path.exists());

    // Keep on a delete allows a deliberate save to recreate the file.
    let written = manager
        .save_document(
            document,
            &LocalFiles,
            &path,
            &engine.text(),
            FileFormat::default(),
        )
        .unwrap();
    assert!(matches!(written, WriteResult::Written(_)));
    assert_eq!(fs::read_to_string(&path).unwrap(), "base\nlocal\n");
}

#[test]
fn t060_clean_delete_is_not_auto_reloaded_and_cancel_is_intact() {
    let scratch = Scratch::new("clean_delete");
    let path = scratch.path("clean-del.txt");
    fs::write(&path, b"base\n").unwrap();
    let watcher = FileWatcher::new(&path);
    let engine = MemoryEngine::new();
    engine.load("base\n");
    let document = engine.version().document;
    let mut manager = ConflictManager::new();

    fs::remove_file(&path).unwrap();
    let event = watcher.poll().expect("delete reported");
    let outcome = manager.on_watch_event(document, &path, &engine, false, &LocalFiles, &event);
    let conflict = match outcome {
        ChangeOutcome::NeedsChoice(conflict) => conflict,
        other => panic!("clean delete cannot be reloaded: {other:?}"),
    };
    assert_eq!(conflict.change, ExternalChange::Removed);
    assert!(!conflict.dirty);
    assert_eq!(engine.text(), "base\n");
    assert!(manager
        .resolve(document, ConflictChoice::Compare, &engine)
        .is_ok());
    assert!(manager
        .resolve(document, ConflictChoice::Cancel, &engine)
        .is_ok());
    assert_eq!(engine.text(), "base\n");
    assert!(!path.exists());
    assert!(manager.pending(document).is_some());
}

#[test]
fn t060_dirty_rename_tracks_conflict_and_adopts_new_path() {
    let scratch = Scratch::new("dirty_rename");
    let old = scratch.path("old.txt");
    let new = scratch.path("new.txt");
    fs::write(&old, b"base\n").unwrap();
    let watcher = FileWatcher::new(&old);
    let engine = MemoryEngine::new();
    engine.load("base\n");
    append_edit(&engine, "local\n");
    let document = engine.version().document;
    let mut manager = ConflictManager::new();

    fs::rename(&old, &new).unwrap();
    let event = watcher.poll().expect("rename reported");
    let outcome = manager.on_watch_event(document, &old, &engine, true, &LocalFiles, &event);
    let conflict = match outcome {
        ChangeOutcome::NeedsChoice(conflict) => conflict,
        other => panic!("expected rename conflict, got {other:?}"),
    };
    assert_eq!(conflict.change, ExternalChange::Renamed { to: new.clone() });
    assert_eq!(conflict.destination_path(), new.as_path());
    assert_eq!(conflict.disk.as_ref().unwrap().path, new);
    assert_eq!(conflict.disk.as_ref().unwrap().text, "base\n");
    assert_eq!(engine.text(), "base\nlocal\n");

    let kept = manager
        .resolve(document, ConflictChoice::KeepLocal, &engine)
        .unwrap();
    match kept {
        ResolutionOutcome::KeptLocal {
            path: kept_path,
            local_text,
            ..
        } => {
            assert_eq!(kept_path, new);
            assert_eq!(local_text, "base\nlocal\n");
        }
        other => panic!("expected keep local, got {other:?}"),
    }
    assert_eq!(engine.text(), "base\nlocal\n");
    assert!(!old.exists());
    assert_eq!(fs::read_to_string(&new).unwrap(), "base\n");

    // Keeping local after a rename targets the new path on save.
    let written = manager
        .save_document(
            document,
            &LocalFiles,
            &new,
            "base\nlocal\n",
            FileFormat::default(),
        )
        .unwrap();
    assert!(matches!(written, WriteResult::Written(_)));
    assert_eq!(fs::read_to_string(&new).unwrap(), "base\nlocal\n");
    assert!(!old.exists());
}

#[test]
fn t066_keep_local_unreadable_rename_drops_stale_old_baseline() {
    let scratch = Scratch::new("unreadable_rename_keep");
    let old = scratch.path("old.txt");
    let new = scratch.path("new.txt");
    fs::write(&old, b"base\n").unwrap();
    let watcher = FileWatcher::new(&old);
    let engine = MemoryEngine::new();
    engine.load("base\n");
    append_edit(&engine, "local\n");
    let document = engine.version().document;
    let mut manager = ConflictManager::new();
    manager.track_opened(document, &LocalFiles, &old).unwrap();
    assert_eq!(manager.baseline(document).unwrap().path, old);

    fs::rename(&old, &new).unwrap();
    fs::write(&new, b"bad\xFF\n").unwrap();
    let event = watcher.poll().expect("rename reported");
    let outcome = manager.on_watch_event(document, &old, &engine, true, &LocalFiles, &event);
    let conflict = match outcome {
        ChangeOutcome::NeedsChoice(conflict) => conflict,
        other => panic!("expected unreadable rename conflict, got {other:?}"),
    };
    assert_eq!(conflict.destination_path(), new.as_path());
    assert!(conflict.disk.is_none());
    assert!(conflict.disk_error.is_some());

    let kept = manager
        .resolve(document, ConflictChoice::KeepLocal, &engine)
        .unwrap();
    match kept {
        ResolutionOutcome::KeptLocal { path, .. } => assert_eq!(path, new),
        other => panic!("expected keep local, got {other:?}"),
    }
    assert!(
        manager.baseline(document).is_none(),
        "an unreadable rename must not leave the old path's baseline behind"
    );
    assert_eq!(engine.text(), "base\nlocal\n");
    assert_eq!(fs::read(&new).unwrap(), b"bad\xFF\n");
    assert!(!old.exists());
}

#[test]
fn t060_unreadable_external_file_is_not_auto_reloaded() {
    let scratch = Scratch::new("unreadable");
    let path = scratch.path("bad.txt");
    fs::write(&path, b"base\n").unwrap();
    let watcher = FileWatcher::new(&path);
    let engine = MemoryEngine::new();
    engine.load("base\n");
    let document = engine.version().document;
    let mut manager = ConflictManager::new();

    fs::write(&path, b"ok\xFFno").unwrap();
    let event = watcher.poll().expect("change reported");
    let outcome = manager.on_watch_event(document, &path, &engine, false, &LocalFiles, &event);
    let conflict = match outcome {
        ChangeOutcome::NeedsChoice(conflict) => conflict,
        other => panic!("unreadable file must stay a conflict: {other:?}"),
    };
    assert_eq!(conflict.change, ExternalChange::Modified);
    assert!(conflict.disk.is_none());
    assert!(conflict.disk_error.is_some());
    assert_eq!(engine.text(), "base\n");
    assert_eq!(fs::read(&path).unwrap(), b"ok\xFFno");

    assert_eq!(
        manager.resolve(document, ConflictChoice::ReloadDisk, &engine),
        Err(ConflictError::NoExternalVersion)
    );
    assert_eq!(engine.text(), "base\n");
    assert_eq!(fs::read(&path).unwrap(), b"ok\xFFno");
    assert!(manager
        .resolve(document, ConflictChoice::Cancel, &engine)
        .is_ok());
    assert_eq!(fs::read(&path).unwrap(), b"ok\xFFno");
}

#[test]
fn t060_compare_reports_both_versions_with_line_differences() {
    let scratch = Scratch::new("compare");
    let rows = compare_texts("a\nb\nc", Some("a\nB\nc\nd"));
    assert!(rows.contains(&DiffLine::Both("a".into())));
    assert!(rows.contains(&DiffLine::Local("b".into())));
    assert!(rows.contains(&DiffLine::External("B".into())));
    assert!(rows.contains(&DiffLine::Both("c".into())));
    assert!(rows.contains(&DiffLine::External("d".into())));
    assert_eq!(
        compare_texts("only local", None),
        vec![DiffLine::Local("only local".into())]
    );
    assert!(compare_texts("", Some("")).is_empty());

    let (_path, _watcher, engine, _conflict) =
        conflict_for(&scratch, "compare.txt", "same\n", Some("same\nexternal\n"));
    let conflict = Conflict {
        document: engine.version().document,
        path: scratch.path("compare.txt"),
        change: ExternalChange::Modified,
        local: "same\nlocal\n".into(),
        disk: Some(DiskVersion {
            path: scratch.path("compare.txt"),
            text: "same\nexternal\n".into(),
            format: FileFormat::default(),
        }),
        disk_error: None,
        above_viewer_limit: false,
        dirty: true,
    };
    let comparison = conflict.compare(&engine);
    assert_eq!(comparison.local, "same\nlocal\n");
    assert_eq!(comparison.external.as_deref(), Some("same\nexternal\n"));
    assert!(comparison.rows.contains(&DiffLine::Both("same".into())));
    assert!(comparison.rows.contains(&DiffLine::Local("local".into())));
    assert!(comparison
        .rows
        .contains(&DiffLine::External("external".into())));
}

#[test]
fn t060_recheck_before_write_blocks_external_change_and_delete() {
    let scratch = Scratch::new("recheck");
    let path = scratch.path("data.txt");
    fs::write(&path, b"base\n").unwrap();
    let baseline = DiskBaseline::load(&LocalFiles, &path).unwrap();
    let document = DocumentId(9000);

    fs::write(&path, b"external\n").unwrap();
    let blocked = save_with_recheck(
        document,
        &LocalFiles,
        &path,
        "local\n",
        FileFormat::default(),
        &WriteExpectation::Unchanged(baseline.clone()),
    )
    .unwrap();
    match blocked {
        WriteResult::Conflict(conflict) => {
            assert_eq!(conflict.change, ExternalChange::Modified);
            assert_eq!(conflict.local, "local\n");
            assert_eq!(conflict.disk.as_ref().unwrap().text, "external\n");
        }
        other => panic!("expected pre-write conflict, got {other:?}"),
    }
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "external\n",
        "blocked write did not touch disk"
    );

    fs::remove_file(&path).unwrap();
    let blocked = save_with_recheck(
        document,
        &LocalFiles,
        &path,
        "local\n",
        FileFormat::default(),
        &WriteExpectation::Unchanged(baseline),
    )
    .unwrap();
    match blocked {
        WriteResult::Conflict(conflict) => {
            assert_eq!(conflict.change, ExternalChange::Removed);
            assert!(conflict.disk.is_none());
        }
        other => panic!("expected removed conflict, got {other:?}"),
    }
    assert!(!path.exists(), "blocked write did not recreate the file");
}

#[test]
fn t060_recheck_allows_unchanged_write_and_preserves_unrepresentable_text() {
    let scratch = Scratch::new("write_ok");
    let path = scratch.path("ok.txt");
    fs::write(&path, b"base\n").unwrap();
    let baseline = DiskBaseline::load(&LocalFiles, &path).unwrap();
    let document = DocumentId(9001);

    let written = save_with_recheck(
        document,
        &LocalFiles,
        &path,
        "local\r\nline",
        FileFormat::default(),
        &WriteExpectation::Unchanged(baseline),
    )
    .unwrap();
    match written {
        WriteResult::Written(disk) => {
            assert_eq!(disk.text, "local\r\nline");
            assert_eq!(disk.format.line_ending, LineEnding::CrLf);
        }
        other => panic!("expected written, got {other:?}"),
    }
    assert_eq!(fs::read(&path).unwrap(), b"local\r\nline");

    // An encoding failure returns an error and leaves the file intact.
    let baseline = DiskBaseline::load(&LocalFiles, &path).unwrap();
    let result = save_with_recheck(
        document,
        &LocalFiles,
        &path,
        "\u{FEFF}unrepresentable",
        FileFormat::default(),
        &WriteExpectation::Unchanged(baseline),
    );
    assert!(matches!(result, Err(StorageError::InvalidEncoding { .. })));
    assert_eq!(fs::read(&path).unwrap(), b"local\r\nline");
}

#[test]
fn t060_save_as_expectations_catch_new_or_changed_target() {
    let scratch = Scratch::new("save_as");
    let target = scratch.path("new.txt");
    let expectation = WriteExpectation::capture(&LocalFiles, &target).unwrap();
    assert!(matches!(expectation, WriteExpectation::Absent));
    let document = DocumentId(9002);

    let written = save_with_recheck(
        document,
        &LocalFiles,
        &target,
        "first\n",
        FileFormat::default(),
        &expectation,
    )
    .unwrap();
    assert!(matches!(written, WriteResult::Written(_)));
    assert_eq!(fs::read_to_string(&target).unwrap(), "first\n");

    // Captured when absent; another writer creates it before the save lands.
    let absent = WriteExpectation::Absent;
    let blocked = save_with_recheck(
        document,
        &LocalFiles,
        &target,
        "second\n",
        FileFormat::default(),
        &absent,
    )
    .unwrap();
    match blocked {
        WriteResult::Conflict(conflict) => {
            assert_eq!(conflict.disk.as_ref().unwrap().text, "first\n");
        }
        other => panic!("expected Save As conflict, got {other:?}"),
    }
    assert_eq!(fs::read_to_string(&target).unwrap(), "first\n");

    // An existing target captured before an external edit is also protected.
    let captured = WriteExpectation::capture(&LocalFiles, &target).unwrap();
    assert!(matches!(captured, WriteExpectation::Unchanged(_)));
    fs::write(&target, b"external\n").unwrap();
    let blocked = save_with_recheck(
        document,
        &LocalFiles,
        &target,
        "third\n",
        FileFormat::default(),
        &captured,
    )
    .unwrap();
    assert!(matches!(blocked, WriteResult::Conflict(_)));
    assert_eq!(fs::read_to_string(&target).unwrap(), "external\n");
}

#[test]
fn t066_save_as_over_existing_windows1254_target_uses_exact_bytes() {
    let scratch = Scratch::new("save_as_1254");
    let target = scratch.path("old1254.txt");
    let old: &[u8] = b"eski \xFE\n"; // Windows-1254 "eski ş", not UTF-8.
    fs::write(&target, old).unwrap();
    assert!(
        LocalFiles.load(&target).is_err(),
        "fixture must be undecodable by the BOM/UTF-8 store"
    );
    let document = DocumentId(9100);

    // Capture succeeds for the undecodable target and records exact bytes.
    let captured = WriteExpectation::capture(&LocalFiles, &target).unwrap();
    assert_eq!(captured, WriteExpectation::ExactBytes(old.to_vec()));
    let written = save_with_recheck(
        document,
        &LocalFiles,
        &target,
        "yeni ş\n",
        FileFormat::default(),
        &captured,
    )
    .unwrap();
    assert!(matches!(written, WriteResult::Written(_)), "{written:?}");
    assert_eq!(fs::read(&target).unwrap(), "yeni ş\n".as_bytes());

    // Changed bytes after the capture still block the overwrite.
    fs::write(&target, old).unwrap();
    let captured = WriteExpectation::capture(&LocalFiles, &target).unwrap();
    fs::write(&target, b"degisti \xFD\n").unwrap();
    let blocked = save_with_recheck(
        document,
        &LocalFiles,
        &target,
        "yeni ş\n",
        FileFormat::default(),
        &captured,
    )
    .unwrap();
    match blocked {
        WriteResult::Conflict(conflict) => {
            assert_eq!(conflict.change, ExternalChange::Modified);
            assert!(conflict.disk.is_none());
            assert!(conflict.disk_error.is_some());
        }
        other => panic!("expected a blocked Save As, got {other:?}"),
    }
    assert_eq!(fs::read(&target).unwrap(), b"degisti \xFD\n");

    // A target removed after the capture is reported, not silently created.
    fs::remove_file(&target).unwrap();
    let blocked = save_with_recheck(
        document,
        &LocalFiles,
        &target,
        "yeni ş\n",
        FileFormat::default(),
        &WriteExpectation::ExactBytes(old.to_vec()),
    )
    .unwrap();
    assert!(
        matches!(&blocked, WriteResult::Conflict(c) if c.change == ExternalChange::Removed),
        "{blocked:?}"
    );
    assert!(!target.exists());
}

#[test]
fn t066_raw_expectation_check_keeps_physical_disk_probes() {
    let scratch = Scratch::new("raw_probe");
    let path = scratch.path("raw-probe.txt");
    let document = DocumentId(9102);

    // The abstraction does not expose raw bytes and reports the path missing,
    // while a physical file exists for a raw custom-codec write.
    struct EmptyStore;
    impl FileStore for EmptyStore {
        fn load(&self, _path: &Path) -> Result<LoadedText, StorageError> {
            Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "not visible through this store",
            )))
        }

        fn save(&self, _path: &Path, _text: &str, _format: FileFormat) -> Result<(), StorageError> {
            panic!("the expectation check must never write")
        }
    }

    let old: &[u8] = b"eski \xFE\n";
    fs::write(&path, old).unwrap();

    // ExactBytes matches the physical bytes even when the store abstraction
    // cannot read them.
    assert_eq!(
        check_local_expectation(
            document,
            &path,
            "local\n",
            &WriteExpectation::ExactBytes(old.to_vec()),
            WRITE_EXPECTATION_MAX_BYTES,
        ),
        Ok(())
    );

    // Absent with the raw probe sees the physical file and blocks creation.
    match check_local_expectation(
        document,
        &path,
        "local\n",
        &WriteExpectation::Absent,
        WRITE_EXPECTATION_MAX_BYTES,
    ) {
        Err(conflict) => {
            assert_eq!(conflict.path, path);
            assert_eq!(conflict.change, ExternalChange::Unreadable);
        }
        Ok(()) => panic!("raw absent probe must not overwrite a physical file"),
    }

    // Store-backed Absent behavior is unchanged: absence is probed through the
    // decoded store load, which reports NotFound here.
    assert_eq!(
        check_expectation(
            document,
            &path,
            "local\n",
            &WriteExpectation::Absent,
            WriteProbe {
                store: &EmptyStore,
                byte_limit: WRITE_EXPECTATION_MAX_BYTES,
            },
        ),
        Ok(())
    );

    // A physical change after capture is still reported as a conflict.
    fs::write(&path, b"degisti \xFD\n").unwrap();
    match check_local_expectation(
        document,
        &path,
        "local\n",
        &WriteExpectation::ExactBytes(old.to_vec()),
        WRITE_EXPECTATION_MAX_BYTES,
    ) {
        Err(conflict) => {
            assert_eq!(conflict.change, ExternalChange::Modified);
            assert!(conflict.disk.is_none());
            assert!(conflict.disk_error.is_some());
        }
        Ok(()) => panic!("changed raw bytes must block the overwrite"),
    }
    assert_eq!(fs::read(&path).unwrap(), b"degisti \xFD\n");
}

#[test]
fn t066_save_as_target_conflict_never_touches_source_document() {
    let scratch = Scratch::new("save_as_source");
    let own = scratch.path("own.txt");
    fs::write(&own, b"base\n").unwrap();
    let watcher = FileWatcher::new(&own);
    let engine = MemoryEngine::new();
    engine.load("base\n");
    let document = engine.version().document;
    let mut manager = ConflictManager::new();
    manager.track_opened(document, &LocalFiles, &own).unwrap();

    let target = scratch.path("target.txt");
    let block_save_as = |manager: &mut ConflictManager| {
        fs::write(&target, b"eski \xFE\n").unwrap();
        let captured = WriteExpectation::capture(&LocalFiles, &target).unwrap();
        fs::write(&target, b"changed while choosing\n").unwrap();
        let result = manager
            .save_as_with_expectation(
                document,
                &LocalFiles,
                &target,
                &engine.text(),
                FileFormat::default(),
                captured,
            )
            .unwrap();
        assert!(matches!(result, WriteResult::Conflict(_)), "{result:?}");
        assert_eq!(fs::read(&target).unwrap(), b"changed while choosing\n");
    };

    block_save_as(&mut manager);
    assert!(manager.is_save_as_conflict(document));
    assert!(manager.pending(document).is_some());
    // Reload Disk would load the unrelated target into the buffer: refused.
    assert_eq!(
        manager.resolve(document, ConflictChoice::ReloadDisk, &engine),
        Err(ConflictError::SaveAsTarget)
    );
    assert_eq!(engine.text(), "base\n");
    assert_eq!(manager.baseline(document).unwrap().path, own);
    // Keep Local dismisses it without moving the source baseline.
    let kept = manager
        .resolve(document, ConflictChoice::KeepLocal, &engine)
        .unwrap();
    assert!(matches!(kept, ResolutionOutcome::KeptLocal { .. }));
    assert!(manager.pending(document).is_none());
    assert!(!manager.is_save_as_conflict(document));
    assert_eq!(manager.baseline(document).unwrap().path, own);
    assert_eq!(manager.baseline(document).unwrap().text, "base\n");

    // A still-pending Save As conflict does not turn a clean external change
    // of the document's own file into a prompt.
    block_save_as(&mut manager);
    fs::write(&own, b"external\n").unwrap();
    let event = watcher.poll().expect("own file change");
    let outcome = manager.on_watch_event(document, &own, &engine, false, &LocalFiles, &event);
    assert!(
        matches!(outcome, ChangeOutcome::Reloaded { .. }),
        "{outcome:?}"
    );
    assert_eq!(engine.text(), "external\n");
    assert!(manager.pending(document).is_none());
    assert!(!manager.is_save_as_conflict(document));

    // A pending own-file conflict is never replaced by a Save As conflict.
    append_edit(&engine, "local\n");
    fs::write(&own, b"external two\n").unwrap();
    let event = watcher.poll().expect("own file change while dirty");
    let outcome = manager.on_watch_event(document, &own, &engine, true, &LocalFiles, &event);
    assert!(matches!(outcome, ChangeOutcome::NeedsChoice(_)));
    block_save_as(&mut manager);
    assert!(!manager.is_save_as_conflict(document));
    assert_eq!(manager.pending(document).unwrap().path, own);
}

#[test]
fn t060_cancel_then_save_still_conflicts_until_deliberate_keep() {
    let scratch = Scratch::new("cancel_save");
    let path = scratch.path("cancel.txt");
    fs::write(&path, b"base\n").unwrap();
    let engine = MemoryEngine::new();
    engine.load("base\n");
    let document = engine.version().document;
    let mut manager = ConflictManager::new();
    manager.track_opened(document, &LocalFiles, &path).unwrap();
    append_edit(&engine, "local\n");

    fs::write(&path, b"external\n").unwrap();
    let blocked = manager
        .save_document(
            document,
            &LocalFiles,
            &path,
            &engine.text(),
            FileFormat::default(),
        )
        .unwrap();
    assert!(matches!(blocked, WriteResult::Conflict(_)));
    assert!(manager.pending(document).is_some());

    manager
        .resolve(document, ConflictChoice::Cancel, &engine)
        .unwrap();
    let still_blocked = manager
        .save_document(
            document,
            &LocalFiles,
            &path,
            &engine.text(),
            FileFormat::default(),
        )
        .unwrap();
    assert!(matches!(still_blocked, WriteResult::Conflict(_)));
    assert_eq!(fs::read_to_string(&path).unwrap(), "external\n");
    assert_eq!(engine.text(), "base\nlocal\n");

    manager
        .resolve(document, ConflictChoice::KeepLocal, &engine)
        .unwrap();
    let written = manager
        .save_document(
            document,
            &LocalFiles,
            &path,
            &engine.text(),
            FileFormat::default(),
        )
        .unwrap();
    assert!(matches!(written, WriteResult::Written(_)));
    assert_eq!(fs::read_to_string(&path).unwrap(), "base\nlocal\n");
}

#[test]
fn t060_conflict_dialog_offers_compare_keep_reload_cancel() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("dialog");
        let path = scratch.path("dialog.txt");
        let dialog = ConflictDialog::new();
        let choices = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = choices.clone();
        dialog.connect_choice(move |choice| sink.borrow_mut().push(choice));

        dialog.offer(Conflict {
            document: DocumentId(9010),
            path: path.clone(),
            change: ExternalChange::Modified,
            local: "local\n".into(),
            disk: Some(DiskVersion {
                path: path.clone(),
                text: "external\n".into(),
                format: FileFormat::default(),
            }),
            disk_error: None,
            above_viewer_limit: false,
            dirty: true,
        });
        assert!(dialog.title_text().contains("dialog.txt"));
        assert!(dialog.reload_button().is_sensitive());
        assert!(!dialog.comparison_visible());

        dialog.compare_button().emit_clicked();
        assert!(dialog.comparison_visible());
        dialog.keep_button().emit_clicked();
        dialog.reload_button().emit_clicked();
        dialog.cancel_button().emit_clicked();
        assert_eq!(
            *choices.borrow(),
            vec![
                ConflictChoice::Compare,
                ConflictChoice::KeepLocal,
                ConflictChoice::ReloadDisk,
                ConflictChoice::Cancel,
            ]
        );

        // Deleted file: reload is unavailable.
        dialog.offer(Conflict {
            document: DocumentId(9011),
            path,
            change: ExternalChange::Removed,
            local: "local\n".into(),
            disk: None,
            disk_error: None,
            above_viewer_limit: false,
            dirty: true,
        });
        assert!(!dialog.reload_button().is_sensitive());
    });
}

#[test]
fn t086_conflict_baseline_shares_text_and_is_forgotten_on_close() {
    let scratch = Scratch::new("shared-baseline");
    let path = scratch.path("doc.txt");
    fs::write(&path, b"baseline text\n").unwrap();
    let mut manager = ConflictManager::new();
    let document = DocumentId(9086);

    let tracked = manager.track_opened(document, &LocalFiles, &path).unwrap();
    let stored = manager.baseline(document).unwrap();
    assert!(tracked.text.shares_allocation(&stored.text));
    assert_eq!(tracked.text.strong_count(), 2);
    let cloned = stored.clone();
    assert!(cloned.text.shares_allocation(&tracked.text));
    drop(cloned);

    let decoded = manager.track_decoded(
        document,
        DiskVersion {
            path: path.clone(),
            text: "decoded baseline\n".to_owned(),
            format: FileFormat::default(),
        },
    );
    let stored = manager.baseline(document).unwrap();
    assert!(decoded.text.shares_allocation(&stored.text));
    assert_eq!(decoded.text.strong_count(), 2);
    manager.forget_document(document);
    assert!(manager.baseline(document).is_none());
    assert_eq!(decoded.text.strong_count(), 1);
    assert_eq!(tracked.text.strong_count(), 1);

    // Tracking the loaded disk version shares one allocation between the
    // stored baseline and the returned handle; forgetting the closed document
    // releases the map's ownership.
    let saved = manager.track_opened(document, &LocalFiles, &path).unwrap();
    assert_eq!(saved.text.as_str(), "baseline text\n");
    let stored = manager.baseline(document).unwrap();
    assert!(stored.text.shares_allocation(&saved.text));
    assert_eq!(saved.text.strong_count(), 2);
    manager.forget_document(document);
    assert!(manager.baseline(document).is_none());
    assert_eq!(saved.text.strong_count(), 1);
}

/// A store that fails the test when the bounded watcher path tries to read
/// (or write) the content of a file above the large-file viewer threshold.
struct NoContentReads;

impl FileStore for NoContentReads {
    fn load(&self, path: &Path) -> Result<LoadedText, StorageError> {
        panic!("oversized file was read through load: {}", path.display())
    }

    fn save(&self, path: &Path, _text: &str, _format: FileFormat) -> Result<(), StorageError> {
        panic!("the watcher path must never write: {}", path.display())
    }

    fn load_bytes(&self, path: &Path) -> Result<Vec<u8>, StorageError> {
        panic!(
            "oversized file was read through load_bytes: {}",
            path.display()
        )
    }
}

const T091_VIEW_LIMIT: u64 = 1024;

/// Append log lines (like `cat big >> app.log`) until the file is well above
/// `T091_VIEW_LIMIT`; returns the new length.
fn t091_grow(path: &Path) -> u64 {
    use std::io::Write;
    let line = b"appended log line alpha beta gamma delta\n";
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(&line.repeat(T091_VIEW_LIMIT as usize / line.len() * 4 + 1))
        .unwrap();
    drop(file);
    let len = fs::metadata(path).unwrap().len();
    assert!(len > T091_VIEW_LIMIT);
    len
}

#[test]
fn t091_watched_viewer_retries_stale_opens_without_ignoring_local_edits() {
    let scratch = Scratch::new("t091-retry-growing-viewer");
    let path = scratch.path("app.log");
    fs::write(&path, "small\n").unwrap();
    let watcher = FileWatcher::new(&path);
    let engine = MemoryEngine::new();
    engine.load("small\n");
    let document = engine.version().document;
    let original_len = t091_grow(&path);
    let poll = |manager: &mut ConflictManager, dirty| {
        manager.poll_document_bounded(
            document,
            &path,
            &engine,
            dirty,
            &NoContentReads,
            &watcher,
            T091_VIEW_LIMIT,
        )
    };

    let mut manager = ConflictManager::new();
    assert!(matches!(
        poll(&mut manager, false),
        Some(ChangeOutcome::TooLarge { .. })
    ));
    assert!(poll(&mut manager, false).is_none());
    assert!(manager.wait_for_stable_viewer_size(document));
    let latest_len = t091_grow(&path);
    assert!(latest_len > original_len);
    for expected_to_wait in [true, false] {
        assert!(matches!(
            poll(&mut manager, false),
            Some(ChangeOutcome::TooLarge { len, .. }) if len == latest_len
        ));
        assert_eq!(
            manager.wait_for_stable_viewer_size(document),
            expected_to_wait
        );
    }
    for _ in 0..8 {
        assert!(manager.defer_stale_viewer_open(document));
        assert!(matches!(
            poll(&mut manager, false),
            Some(ChangeOutcome::TooLarge { len, .. }) if len == latest_len
        ));
        assert!(poll(&mut manager, false).is_none());
    }
    assert!(!manager.defer_stale_viewer_open(document));
    assert!(!manager.has_pending());
    assert_eq!(engine.text(), "small\n");

    let mut manager = ConflictManager::new();
    assert!(matches!(
        poll(&mut manager, false),
        Some(ChangeOutcome::TooLarge { .. })
    ));
    assert!(manager.defer_stale_viewer_open(document));
    append_edit(&engine, "keep my changes\n");
    let Some(ChangeOutcome::NeedsChoice(conflict)) = poll(&mut manager, true) else {
        panic!("retry must report new local edits as an oversized conflict");
    };
    assert!(conflict.disk_too_large());
    assert_eq!(conflict.local, "small\nkeep my changes\n");
    assert_eq!(engine.text(), conflict.local);
}

/// Regression (T091 fix-16): a clean ordinary tab whose file grows past the
/// viewer threshold is reported from metadata only. Neither the watcher digest
/// nor the conflict manager reads the content, the buffer and baseline stay
/// untouched, the growth is reported once, and a file that shrinks back is
/// handled by the ordinary reload path again.
#[test]
fn t091_watcher_reports_grown_clean_file_without_reading_it() {
    let scratch = Scratch::new("t091-grown-clean");
    let path = scratch.path("app.log");
    fs::write(&path, b"line\n").unwrap();
    let watcher = FileWatcher::new(&path);
    let engine = MemoryEngine::new();
    engine.load("line\n");
    let document = engine.version().document;
    let mut manager = ConflictManager::new();
    manager.track_opened(document, &LocalFiles, &path).unwrap();

    let len = t091_grow(&path);
    let outcome = manager
        .poll_document_bounded(
            document,
            &path,
            &engine,
            false,
            &NoContentReads,
            &watcher,
            T091_VIEW_LIMIT,
        )
        .expect("growth past the threshold is reported");
    match outcome {
        ChangeOutcome::TooLarge {
            document: reported,
            path: large,
            len: reported_len,
            limit,
        } => {
            assert_eq!(reported, document);
            assert_eq!(large, path);
            assert_eq!(reported_len, len);
            assert_eq!(limit, T091_VIEW_LIMIT);
        }
        other => panic!("expected a too-large outcome, got {other:?}"),
    }
    assert_eq!(engine.text(), "line\n", "the buffer is not reloaded");
    assert_eq!(manager.baseline(document).unwrap().text, "line\n");
    assert!(!manager.has_pending());
    assert_eq!(manager.oversized_disk(document).unwrap().len, len);

    // Further growth while above the threshold is not reported again (and
    // is still never read).
    let grown_again = t091_grow(&path);
    assert!(grown_again > len);
    assert_eq!(
        manager.poll_document_bounded(
            document,
            &path,
            &engine,
            false,
            &NoContentReads,
            &watcher,
            T091_VIEW_LIMIT,
        ),
        None
    );

    // Truncated back below the threshold: the ordinary clean reload resumes
    // because the watcher kept its last small baseline.
    fs::write(&path, b"rotated\n").unwrap();
    let outcome = manager
        .poll_document_bounded(
            document,
            &path,
            &engine,
            false,
            &LocalFiles,
            &watcher,
            T091_VIEW_LIMIT,
        )
        .expect("rotation to a small file is reported");
    assert!(
        matches!(&outcome, ChangeOutcome::Reloaded { disk, .. } if disk.text == "rotated\n"),
        "{outcome:?}"
    );
    assert_eq!(engine.text(), "rotated\n");
    assert!(manager.oversized_disk(document).is_none());

    // A clean rename onto a large file is not followed by reading it either.
    let renamed = scratch.path("app.log.1");
    fs::write(&renamed, b"x").unwrap();
    t091_grow(&renamed);
    let outcome = manager.on_watch_event_with_encoding(
        WatchDocument {
            id: document,
            path: &path,
            engine: &engine,
            dirty: false,
            encoding: None,
            large_view_bytes: Some(T091_VIEW_LIMIT),
            native_disk: false,
        },
        &NoContentReads,
        &WatchEvent {
            path: path.clone(),
            kind: ChangeKind::Renamed {
                to: renamed.clone(),
            },
            version: None,
        },
    );
    assert!(
        matches!(&outcome, ChangeOutcome::TooLarge { path: large, .. } if *large == renamed),
        "{outcome:?}"
    );
    assert_eq!(engine.text(), "rotated\n");
}

/// Regression (T091 fix-16): a dirty tab whose file is replaced by a large
/// file keeps its local text and undo history and retains a conflict that
/// reports the size instead of the disk text. Reload is refused by the
/// manager (the wiring opens the viewer instead), Compare reads nothing, and a
/// later small disk version is compared normally.
#[test]
fn t091_watcher_keeps_dirty_text_when_file_is_replaced_by_large_one() {
    let scratch = Scratch::new("t091-grown-dirty");
    let path = scratch.path("app.log");
    fs::write(&path, b"base\n").unwrap();
    let base_time = fs::metadata(&path).unwrap().modified().unwrap();
    let watcher = FileWatcher::new(&path);
    let engine = MemoryEngine::new();
    engine.load("base\n");
    let document = engine.version().document;
    let mut manager = ConflictManager::new();
    manager.track_opened(document, &LocalFiles, &path).unwrap();
    append_edit(&engine, "local\n");

    let big = scratch.path("big.log");
    fs::write(&big, b"x").unwrap();
    let len = t091_grow(&big);
    fs::copy(&big, &path).unwrap();
    let outcome = manager
        .poll_document_bounded(
            document,
            &path,
            &engine,
            true,
            &NoContentReads,
            &watcher,
            T091_VIEW_LIMIT,
        )
        .expect("replacement is reported");
    let conflict = match outcome {
        ChangeOutcome::NeedsChoice(conflict) => conflict,
        other => panic!("expected a retained conflict, got {other:?}"),
    };
    assert!(conflict.disk_too_large());
    assert!(conflict.disk.is_none());
    assert!(!conflict.can_reload());
    assert!(conflict.dirty);
    assert_eq!(conflict.local, "base\nlocal\n");
    let message = conflict.disk_error.as_deref().unwrap();
    assert!(message.contains(&len.to_string()), "{message}");
    assert!(message.contains(&T091_VIEW_LIMIT.to_string()), "{message}");
    assert_eq!(engine.text(), "base\nlocal\n");
    assert_eq!(engine.undo_depth(), 1);
    assert_eq!(manager.baseline(document).unwrap().text, "base\n");

    // Repeated ticks while the file stays large neither read nor re-prompt.
    t091_grow(&path);
    assert_eq!(
        manager.poll_document_bounded(
            document,
            &path,
            &engine,
            true,
            &NoContentReads,
            &watcher,
            T091_VIEW_LIMIT,
        ),
        None
    );
    assert_eq!(
        manager.resolve(document, ConflictChoice::ReloadDisk, &engine),
        Err(ConflictError::NoExternalVersion)
    );
    match manager
        .resolve(document, ConflictChoice::Compare, &engine)
        .unwrap()
    {
        ResolutionOutcome::Compared(comparison) => {
            assert_eq!(comparison.local, "base\nlocal\n");
            assert_eq!(comparison.external, None);
        }
        other => panic!("expected comparison, got {other:?}"),
    }
    assert_eq!(engine.text(), "base\nlocal\n");
    assert!(manager.pending(document).unwrap().disk_too_large());

    // Restoring the original bytes and timestamp can be identical to the
    // watcher's old baseline. The pending oversized conflict still expires.
    fs::write(&path, b"base\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(base_time))
        .unwrap();
    assert!(matches!(
        manager.poll_document_bounded(
            document, &path, &engine, true, &LocalFiles, &watcher, T091_VIEW_LIMIT,
        ),
        Some(ChangeOutcome::NeedsChoice(conflict))
            if !conflict.disk_too_large()
                && conflict.disk.as_ref().is_some_and(|disk| disk.text == "base\n")
    ));

    // Normal comparison resumes once the file is small again; the local
    // snapshot retained by the first conflict is kept.
    fs::write(&path, b"shrunk\n").unwrap();
    let outcome = manager
        .poll_document_bounded(
            document,
            &path,
            &engine,
            true,
            &LocalFiles,
            &watcher,
            T091_VIEW_LIMIT,
        )
        .expect("shrink is reported");
    let conflict = match outcome {
        ChangeOutcome::NeedsChoice(conflict) => conflict,
        other => panic!("expected a readable conflict, got {other:?}"),
    };
    assert!(!conflict.disk_too_large());
    assert_eq!(conflict.disk.as_ref().unwrap().text, "shrunk\n");
    assert_eq!(conflict.local, "base\nlocal\n");
    assert!(manager.oversized_disk(document).is_none());
    assert_eq!(engine.text(), "base\nlocal\n");
}

/// FileStore that fails the test if capture or pre-write rechecks fall back to
/// unbounded whole-file reads or writes.
struct PanicOnContent;
impl FileStore for PanicOnContent {
    fn is_local_filesystem(&self) -> bool {
        true
    }

    fn load(&self, path: &Path) -> Result<LoadedText, StorageError> {
        panic!("unexpected whole-file load: {}", path.display())
    }

    fn save(&self, path: &Path, _text: &str, _format: FileFormat) -> Result<(), StorageError> {
        panic!("unexpected save: {}", path.display())
    }

    fn load_bytes(&self, path: &Path) -> Result<Vec<u8>, StorageError> {
        panic!("unexpected whole-file load_bytes: {}", path.display())
    }
}

/// Regression (T091 fix-33): an existing multi-gigabyte Save As target is
/// captured from descriptor metadata only (no content read), a recheck after
/// the target changes blocks without reading it, and an ordinary baseline that
/// grows large is also blocked with a bounded descriptor probe.
#[test]
fn t091_save_as_capture_and_recheck_never_read_large_targets() {
    let scratch = Scratch::new("t091-bounded-save-as");
    let huge = scratch.path("huge.bin");
    let large_len = WRITE_EXPECTATION_MAX_BYTES + 4096;
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&huge)
        .unwrap();
    file.set_len(large_len).unwrap();
    drop(file);

    let captured = WriteExpectation::capture(&PanicOnContent, &huge).unwrap();
    assert!(
        matches!(&captured, WriteExpectation::UnchangedLarge(stamp) if stamp.len == large_len),
        "{captured:?}"
    );

    // A later metadata change blocks the overwrite without reading content.
    fs::OpenOptions::new()
        .write(true)
        .open(&huge)
        .unwrap()
        .set_len(large_len + 1)
        .unwrap();
    let blocked = save_with_recheck(
        DocumentId(9310),
        &PanicOnContent,
        &huge,
        "local\n",
        FileFormat::default(),
        &captured,
    )
    .unwrap();
    assert!(
        matches!(
            &blocked,
            WriteResult::Conflict(conflict)
                if conflict.change == ExternalChange::Modified && conflict.disk.is_none()
        ),
        "{blocked:?}"
    );

    // An unchanged huge target can still be replaced by a deliberate save.
    let captured = WriteExpectation::capture(&LocalFiles, &huge).unwrap();
    assert!(matches!(&captured, WriteExpectation::UnchangedLarge(_)));
    let written = save_with_recheck(
        DocumentId(9311),
        &LocalFiles,
        &huge,
        "replacement\n",
        FileFormat::default(),
        &captured,
    )
    .unwrap();
    assert!(matches!(written, WriteResult::Written(_)), "{written:?}");
    assert_eq!(fs::read_to_string(&huge).unwrap(), "replacement\n");

    // An ordinary captured baseline whose target grows past the bounded cap
    // blocks the write without invoking the unbounded store load.
    let small = scratch.path("small.txt");
    fs::write(&small, b"base\n").unwrap();
    let baseline = DiskBaseline::load(&LocalFiles, &small).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&small)
        .unwrap()
        .set_len(WRITE_EXPECTATION_MAX_BYTES + 1)
        .unwrap();
    let blocked = save_with_recheck(
        DocumentId(9312),
        &PanicOnContent,
        &small,
        "local\n",
        FileFormat::default(),
        &WriteExpectation::Unchanged(baseline),
    )
    .unwrap();
    match blocked {
        WriteResult::Conflict(conflict) => {
            assert_eq!(conflict.change, ExternalChange::Modified);
            assert!(conflict.disk.is_none());
            assert!(
                conflict
                    .disk_error
                    .as_deref()
                    .is_some_and(|message| message.contains("bounded recheck limit")),
                "{:?}",
                conflict.disk_error
            );
        }
        other => panic!("expected bounded recheck conflict, got {other:?}"),
    }
    assert_eq!(
        fs::metadata(&small).unwrap().len(),
        WRITE_EXPECTATION_MAX_BYTES + 1
    );
}

/// A raw absent probe uses bounded disk bytes and reports existing files,
/// including targets that cannot be decoded into an editable buffer.
#[test]
fn t091_raw_absent_probe_reports_physical_file_without_raw_read_fallback() {
    let scratch = Scratch::new("t091-raw-absent-regression");
    let path = scratch.path("existing.txt");
    let document = DocumentId(9313);
    fs::write(&path, b"existing\n").unwrap();

    let blocked = check_local_expectation(
        document,
        &path,
        "local\n",
        &WriteExpectation::Absent,
        WRITE_EXPECTATION_MAX_BYTES,
    );
    match blocked {
        Err(conflict) => {
            assert_eq!(conflict.path, path);
            assert_eq!(conflict.change, ExternalChange::Modified);
            assert_eq!(
                conflict.disk.as_ref().map(|disk| disk.text.as_str()),
                Some("existing\n")
            );
            assert!(conflict.disk_error.is_none());
        }
        Ok(()) => panic!("the raw absent probe must block creation over an existing file"),
    }
    assert_eq!(fs::read(&path).unwrap(), b"existing\n");

    let unavailable = b"eski \xFE\n";
    fs::write(&path, unavailable).unwrap();
    let blocked = check_local_expectation(
        document,
        &path,
        "local\n",
        &WriteExpectation::Absent,
        WRITE_EXPECTATION_MAX_BYTES,
    );
    assert_eq!(fs::read(&path).unwrap(), unavailable);
    assert!(
        matches!(
            blocked,
            Err(conflict) if conflict.path == path && conflict.change == ExternalChange::Unreadable
        ),
        "a physical file the store cannot decode must still block creation"
    );
}
