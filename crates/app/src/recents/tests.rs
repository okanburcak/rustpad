use super::*;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t057-{tag}-{}-{}",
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

    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.path(name);
        fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn t057_recents_are_bounded_deduplicated_and_most_recent_first() {
    let mut recents = RecentFiles::with_limit(3);
    assert_eq!(recents.limit(), 3);
    assert!(recents.is_empty());
    for name in ["a", "b", "c", "b", "d"] {
        assert!(recents.record(format!("/tmp/rustpad-t057-{name}.txt")));
    }
    assert_eq!(
        recents.entries(),
        vec![
            PathBuf::from("/tmp/rustpad-t057-d.txt"),
            PathBuf::from("/tmp/rustpad-t057-b.txt"),
            PathBuf::from("/tmp/rustpad-t057-c.txt"),
        ]
    );
    assert_eq!(recents.len(), 3);
    assert!(!recents.record(""));
    assert!(recents.contains(Path::new("/tmp/rustpad-t057-b.txt")));
    assert_eq!(
        recents.position(Path::new("/tmp/rustpad-t057-b.txt")),
        Some(1)
    );
    assert_eq!(RecentFiles::with_limit(0).limit(), 1);

    // Relative, `.` and `..` spellings of the same existing file collapse to one.
    let scratch = Scratch::new("dedup");
    let file = scratch.file("same.txt", "x");
    let mut list = RecentFiles::with_limit(5);
    assert!(list.record(&file));
    assert!(list.record(scratch.0.join(".").join("same.txt")));
    assert!(list.record(scratch.0.join("sub").join("..").join("same.txt")));
    assert_eq!(list.len(), 1);
    assert_eq!(list.entries(), vec![normalize_path(&file)]);
}

#[test]
fn t057_reopening_updates_position_and_failure_leaves_it_unchanged() {
    let scratch = Scratch::new("position");
    let a = scratch.file("a.txt", "a");
    let b = scratch.file("b.txt", "b");
    let c = scratch.file("c.txt", "c");
    let mut recents = RecentFiles::with_limit(5);
    assert!(recents.record(&a));
    assert!(recents.record(&b));
    assert!(recents.record(&c));
    assert_eq!(
        recents.entries(),
        vec![normalize_path(&c), normalize_path(&b), normalize_path(&a)]
    );

    // Reopening an older entry moves it to the front.
    assert_eq!(recents.reopen(&a).unwrap(), normalize_path(&a));
    assert_eq!(
        recents.entries(),
        vec![normalize_path(&a), normalize_path(&c), normalize_path(&b)]
    );

    // An unavailable path is rejected and does not move anything.
    let missing = scratch.path("missing.txt");
    assert!(recents.reopen(&missing).is_err());
    assert_eq!(
        recents.entries(),
        vec![normalize_path(&a), normalize_path(&c), normalize_path(&b)]
    );
    // A directory is not an openable file.
    assert!(recents.reopen(&scratch.0).is_err());

    // Callback-based opening updates only on success.
    let opened = recents.reopen_with(&b, |path| Ok::<_, &str>(path.to_path_buf()));
    assert_eq!(opened.unwrap(), b);
    assert_eq!(
        recents.entries(),
        vec![normalize_path(&b), normalize_path(&a), normalize_path(&c)]
    );
    let failed = recents.reopen_with(&c, |_| Err::<PathBuf, &str>("cannot open"));
    assert_eq!(failed, Err("cannot open"));
    assert_eq!(
        recents.entries(),
        vec![normalize_path(&b), normalize_path(&a), normalize_path(&c)]
    );
}

#[test]
fn t057_clear_and_removals_persist_after_restart() {
    let scratch = Scratch::new("persist");
    let a = scratch.file("a.txt", "a");
    let b = scratch.file("b.txt", "b");
    let store = scratch.path("nested").join("recent-files");

    let mut recents = RecentFiles::load(&store).unwrap();
    assert!(recents.is_empty(), "a missing store starts empty");
    assert!(recents.record(&a));
    assert!(recents.record(&b));
    assert!(store.is_file());
    assert!(recents.last_error().is_none());

    // Restart: reload sees the same order.
    let mut reloaded = RecentFiles::load(&store).unwrap();
    assert_eq!(
        reloaded.entries(),
        vec![normalize_path(&b), normalize_path(&a)]
    );
    // Opening/reopening a file updates its position and persists immediately.
    reloaded.reopen(&a).unwrap();
    assert_eq!(
        RecentFiles::load(&store).unwrap().entries(),
        vec![normalize_path(&a), normalize_path(&b)]
    );

    // Removing one entry persists.
    assert!(reloaded.remove(&b));
    assert!(!reloaded.remove(&b));
    assert_eq!(
        RecentFiles::load(&store).unwrap().entries(),
        vec![normalize_path(&a)]
    );

    // Clearing history persists across a restart.
    reloaded.clear();
    assert!(reloaded.is_empty());
    assert!(store.is_file());
    assert!(RecentFiles::load(&store).unwrap().is_empty());
    assert!(RecentFiles::load_or_empty(&store).is_empty());
}

#[test]
fn t057_missing_entries_can_be_removed_without_blocking_startup() {
    let scratch = Scratch::new("missing");
    let present = scratch.file("present.txt", "ok");
    let missing = scratch.path("gone.txt");
    let directory = scratch.path("folder");
    fs::create_dir_all(&directory).unwrap();
    let store = scratch.path("recent-files");

    let mut recents = RecentFiles::load(&store).unwrap();
    assert!(recents.record(&missing));
    assert!(recents.record(&directory));
    assert!(recents.record(&present));
    assert_eq!(recents.len(), 3);

    // Loading the list does not require listed files to exist.
    let mut loaded = RecentFiles::load(&store).unwrap();
    assert_eq!(loaded.len(), 3);
    assert!(is_available(&present));
    assert!(!is_available(&missing));
    assert!(!is_available(&directory));
    let items = loaded.items();
    assert_eq!(items.len(), 3);
    assert!(items[0].available);
    assert!(!items[1].available);
    assert!(!items[2].available);
    assert_eq!(items[0].label, "present.txt");

    let removed = loaded.remove_missing();
    assert_eq!(
        removed,
        vec![normalize_path(&directory), normalize_path(&missing)]
    );
    assert_eq!(loaded.entries(), vec![normalize_path(&present)]);
    // The removal persisted.
    assert_eq!(
        RecentFiles::load(&store).unwrap().entries(),
        vec![normalize_path(&present)]
    );
}

#[test]
fn t057_corrupt_or_partial_store_falls_back_without_failing_startup() {
    let scratch = Scratch::new("corrupt");
    let valid = scratch.file("valid.txt", "ok");
    let store = scratch.path("recent-files");
    let content = format!(
        "# rustpad recent files v1\nnot a record\n1\tzz\n1\t{}\n",
        path_to_hex(&valid)
    );
    fs::write(&store, content).unwrap();
    let loaded = RecentFiles::load(&store).unwrap();
    assert_eq!(loaded.entries(), vec![normalize_lexical(&valid)]);

    fs::write(&store, b"\xFF\xFEnot utf8").unwrap();
    let loaded = RecentFiles::load(&store).unwrap();
    assert!(loaded.is_empty());
    assert!(loaded.last_error().is_some());

    // A store path that cannot be read as a history file still yields an
    // in-memory list through load_or_empty.
    let directory = scratch.path("as-directory");
    fs::create_dir_all(&directory).unwrap();
    let fallback = RecentFiles::load_or_empty(&directory);
    assert!(fallback.is_empty());
    assert!(fallback.last_error().is_some());
    assert!(RecentFiles::load(&directory).is_err());
}

#[test]
fn t057_reopen_closed_stack_is_bounded_and_skips_unavailable_files() {
    let scratch = Scratch::new("closed");
    let a = scratch.file("a.txt", "alpha");
    let b = scratch.file("b.txt", "beta");
    let missing = scratch.path("gone.txt");

    let mut stack = ReopenStack::with_limit(2);
    assert!(stack.record(&a));
    assert!(stack.record(&b));
    assert!(stack.record(&missing));
    assert_eq!(stack.len(), 2);
    assert_eq!(
        stack
            .entries()
            .iter()
            .map(|f| f.path.clone())
            .collect::<Vec<_>>(),
        vec![normalize_path(&missing), normalize_path(&b)]
    );
    // Re-closing b moves it to the front without duplicating.
    assert!(stack.record(&b));
    assert_eq!(
        stack
            .entries()
            .iter()
            .map(|f| f.path.clone())
            .collect::<Vec<_>>(),
        vec![normalize_path(&b), normalize_path(&missing)]
    );
    assert_eq!(stack.take().unwrap().path, normalize_path(&b));
    assert_eq!(stack.take().unwrap().path, normalize_path(&missing));
    assert!(stack.take().is_none());
    stack.record(&a);
    stack.clear();
    assert!(stack.is_empty());

    let mut recents = Recents::with_limit(3);
    recents.record(&a);
    recents.record_closed(&a);
    recents.record_closed(&missing);
    // The missing closed file is skipped and the available one opens.
    let opened = recents
        .reopen_closed_with(|path| Ok::<_, String>(path.to_path_buf()))
        .unwrap();
    assert_eq!(opened, normalize_path(&a));
    assert!(recents.closed().is_empty());
    assert_eq!(recents.entries()[0], normalize_path(&a));

    // An opener failure is reported without moving the file into recents.
    recents.clear();
    recents.record_closed(&b);
    let failure = recents
        .reopen_closed_with(|_| Err::<PathBuf, _>("bad encoding".to_owned()))
        .unwrap_err();
    assert_eq!(
        failure,
        ReopenError::OpenFailed {
            path: normalize_path(&b),
            error: "bad encoding".to_owned(),
        }
    );
    assert!(recents.entries().is_empty());
    assert!(recents.closed().is_empty());

    // Nothing to reopen reports skipped unavailable entries.
    recents.record_closed(&missing);
    let none = recents
        .reopen_closed_with(|path| Ok::<_, String>(path.to_path_buf()))
        .unwrap_err();
    assert_eq!(
        none,
        ReopenError::NothingToReopen {
            skipped: vec![normalize_path(&missing)]
        }
    );

    // reopen_last_closed records the file as recent.
    recents.record_closed(&b);
    assert_eq!(recents.reopen_last_closed().unwrap(), normalize_path(&b));
    assert_eq!(recents.entries(), vec![normalize_path(&b)]);
}

#[test]
fn t057_default_store_path_uses_xdg_state_then_home() {
    assert_eq!(
        recent_path_for(
            Some(OsString::from("/var/state")),
            Some(OsString::from("/home/u")),
        ),
        PathBuf::from("/var/state/rustpad/recent-files")
    );
    assert_eq!(
        recent_path_for(Some(OsString::from("")), Some(OsString::from("/home/u"))),
        PathBuf::from("/home/u/.local/state/rustpad/recent-files")
    );
    assert_eq!(
        recent_path_for(None, Some(OsString::from("/home/u"))),
        PathBuf::from("/home/u/.local/state/rustpad/recent-files")
    );
    assert_eq!(
        recent_path_for(
            Some(OsString::from("relative")),
            Some(OsString::from("home/u"))
        ),
        recent_path_for(None, Some(OsString::from("home/u")))
    );
    assert!(default_recent_path().is_absolute());
    assert!(default_recent_path().ends_with(RECENT_FILE_NAME));
    assert_eq!(recent_file_index("recent-file-3"), Some(3));
    assert_eq!(recent_file_index("win.recent-file-2"), Some(2));
    assert_eq!(recent_file_action(7), "recent-file-7");
    assert_eq!(recent_file_index("reopen-closed"), None);
}

#[test]
fn t066_recent_and_closed_entries_keep_explicit_encoding() {
    let scratch = Scratch::new("encoding");
    let file = scratch.file("turkce.txt", "x");
    let store = scratch.path("recent-files");
    let encoding = crate::encoding::Encoding::Windows1254;

    let mut recents = RecentFiles::load(&store).unwrap();
    assert!(recents.record_with_encoding(&file, Some(encoding)));
    assert_eq!(recents.encoding_for(&file), Some(encoding));

    // Encoding survives a restart with the persisted store.
    let reloaded = RecentFiles::load(&store).unwrap();
    assert_eq!(reloaded.encoding_for(&file), Some(encoding));

    // Re-recording a path without an explicit encoding preserves the old one.
    let mut preserved = reloaded.clone();
    assert!(preserved.record(&file));
    assert_eq!(preserved.encoding_for(&file), Some(encoding));

    // Closed entries carry the encoding into the recent list on reopen.
    let mut combined = Recents::with_limit(3);
    assert!(combined.record_closed_with_encoding(&file, Some(encoding)));
    combined
        .reopen_closed_with(|path| Ok::<_, String>(path.to_path_buf()))
        .unwrap();
    assert_eq!(combined.encoding_for(&file), Some(encoding));

    // Putting a taken closed entry back keeps its path and encoding.
    let mut stack = ReopenStack::with_limit(2);
    assert!(stack.record_with_encoding(&file, Some(encoding)));
    let taken = stack.take().unwrap();
    assert!(stack.restore(taken));
    assert_eq!(stack.peek().unwrap().encoding, Some(encoding));
}

#[test]
fn t066_auto_detected_codecs_are_not_remembered_as_explicit() {
    let scratch = Scratch::new("auto-encoding");
    let file = scratch.file("auto.txt", "x");
    let mut recents = RecentFiles::with_limit(4);
    for encoding in [
        crate::encoding::Encoding::Utf8,
        crate::encoding::Encoding::Utf8Bom,
        crate::encoding::Encoding::Utf16LeBom,
        crate::encoding::Encoding::Utf16BeBom,
    ] {
        assert!(recents.record_with_encoding(&file, Some(encoding)));
        assert_eq!(
            recents.encoding_for(&file),
            None,
            "auto-detected {encoding:?} must not be remembered as explicit"
        );
    }
    for encoding in [
        crate::encoding::Encoding::Utf16Le,
        crate::encoding::Encoding::Utf16Be,
        crate::encoding::Encoding::Windows1254,
        crate::encoding::Encoding::Windows1252,
        crate::encoding::Encoding::Iso8859_9,
        crate::encoding::Encoding::Iso8859_1,
    ] {
        assert!(recents.record_with_encoding(&file, Some(encoding)));
        assert_eq!(recents.encoding_for(&file), Some(encoding));
    }

    // Closed entries follow the same rule, including entries restored into
    // the stack from older state.
    let mut stack = ReopenStack::with_limit(2);
    assert!(stack.record_with_encoding(&file, Some(crate::encoding::Encoding::Utf8Bom)));
    assert_eq!(stack.peek().unwrap().encoding, None);
    let taken = stack.take().unwrap();
    assert!(stack.restore(taken.with_encoding(Some(crate::encoding::Encoding::Utf16LeBom))));
    assert_eq!(stack.peek().unwrap().encoding, None);

    // A persisted auto-detected label from an older build is ignored on load.
    let store = scratch.path("recent-files-auto");
    let line = format!(
        "{HEADER}\n1\t{}\tutf-8-bom\n",
        path_to_hex(&normalize_path(&file))
    );
    fs::write(&store, line).unwrap();
    let loaded = RecentFiles::load(&store).unwrap();
    assert_eq!(loaded.encoding_for(&file), None);

    // The old-history parse boundary filters every auto-detected codec while
    // preserving explicit non-auto codecs from the same history file.
    let auto_file = scratch.file("old-auto.txt", "x");
    let bom_file = scratch.file("old-bom.txt", "x");
    let explicit_file = scratch.file("explicit.txt", "x");
    let utf16_file = scratch.file("explicit-utf16.txt", "x");
    let mixed_store = scratch.path("recent-files-mixed");
    let mixed = format!(
        "{HEADER}\n1\t{}\t{}\n1\t{}\t{}\n1\t{}\t{}\n1\t{}\t{}\n",
        path_to_hex(&normalize_path(&auto_file)),
        crate::encoding::Encoding::Utf8.label(),
        path_to_hex(&normalize_path(&explicit_file)),
        crate::encoding::Encoding::Windows1254.label(),
        path_to_hex(&normalize_path(&bom_file)),
        crate::encoding::Encoding::Utf16LeBom.label(),
        path_to_hex(&normalize_path(&utf16_file)),
        crate::encoding::Encoding::Utf16Le.label(),
    );
    fs::write(&mixed_store, mixed).unwrap();
    let loaded = RecentFiles::load(&mixed_store).unwrap();
    assert_eq!(loaded.encoding_for(&auto_file), None);
    assert_eq!(loaded.encoding_for(&bom_file), None);
    assert_eq!(
        loaded.encoding_for(&explicit_file),
        Some(crate::encoding::Encoding::Windows1254)
    );
    assert_eq!(
        loaded.encoding_for(&utf16_file),
        Some(crate::encoding::Encoding::Utf16Le)
    );

    // Closed entry inputs use the same rule, including entries with an
    // auto-detected codec supplied directly to the model.
    let mut closed = Recents::new();
    assert!(closed.record_closed_with_encoding(&file, Some(crate::encoding::Encoding::Utf16BeBom)));
    assert_eq!(closed.peek_closed().unwrap().encoding, None);
    assert!(closed
        .record_closed_with_encoding(&explicit_file, Some(crate::encoding::Encoding::Iso8859_9)));
    assert_eq!(
        closed.peek_closed().unwrap().encoding,
        Some(crate::encoding::Encoding::Iso8859_9)
    );
}

#[test]
fn t057_command_descriptors_are_distinct_and_nonempty() {
    let names: Vec<&str> = RECENT_COMMANDS.iter().map(|c| c.action).collect();
    assert_eq!(
        names,
        vec![
            REOPEN_CLOSED_ACTION,
            CLEAR_RECENTS_ACTION,
            REMOVE_MISSING_RECENTS_ACTION
        ]
    );
    for command in RECENT_COMMANDS {
        assert!(!command.label.is_empty());
    }
    assert!(!REOPEN_CLOSED_ACCELERATOR.is_empty());
}

#[test]
fn t057_gtk_reopen_clear_and_missing_actions_update_persisted_history() {
    crate::ports::gtk_thread::run(|| {
        use crate::ports::EditorEngine;
        use gtk::prelude::*;

        let scratch = Scratch::new("gtk");
        let a = scratch.file("a.txt", "alpha");
        let b = scratch.file("b.txt", "beta");
        let store = scratch.path("recent-files");
        let window = gtk::Window::new();
        let shell = crate::shell::Shell::new(&window);
        let wiring = install_with(&shell, Recents::load(&store).unwrap());
        assert!(shell
            .actions()
            .lookup_action(REOPEN_CLOSED_ACTION)
            .is_some());
        assert!(shell
            .actions()
            .lookup_action(CLEAR_RECENTS_ACTION)
            .is_some());
        assert!(shell
            .actions()
            .lookup_action(REMOVE_MISSING_RECENTS_ACTION)
            .is_some());
        assert!(shell
            .actions()
            .lookup_action(&recent_file_action(0))
            .is_some());

        let tab_a = shell.open_path(&a).unwrap();
        wiring.note_opened(&a);
        let tab_b = shell.open_path(&b).unwrap();
        wiring.note_opened(&b);
        assert_eq!(
            wiring.entries(),
            vec![normalize_path(&b), normalize_path(&a)]
        );

        wiring.note_closed(&a);
        assert!(shell.tabs().close(tab_a.id()));
        shell
            .window()
            .activate_action("win.reopen-closed", None)
            .unwrap();
        assert_eq!(shell.current().unwrap().engine().text(), "alpha");
        assert_eq!(
            wiring.entries(),
            vec![normalize_path(&a), normalize_path(&b)]
        );

        // Recent-file-1 is b; opening it moves it back to the front.
        shell
            .window()
            .activate_action("win.recent-file-1", None)
            .unwrap();
        assert_eq!(shell.current().unwrap().engine().text(), "beta");
        assert_eq!(
            wiring.entries(),
            vec![normalize_path(&b), normalize_path(&a)]
        );
        assert_eq!(
            RecentFiles::load(&store).unwrap().entries(),
            vec![normalize_path(&b), normalize_path(&a)]
        );

        // A deleted entry is removed without affecting available ones.
        fs::remove_file(&a).unwrap();
        shell
            .window()
            .activate_action("win.remove-missing-recents", None)
            .unwrap();
        assert_eq!(wiring.entries(), vec![normalize_path(&b)]);
        assert_eq!(
            RecentFiles::load(&store).unwrap().entries(),
            vec![normalize_path(&b)]
        );

        // Clearing history persists after closing/reloading.
        shell
            .window()
            .activate_action("win.clear-recents", None)
            .unwrap();
        assert!(wiring.entries().is_empty());
        assert!(RecentFiles::load(&store).unwrap().is_empty());
        assert_eq!(tab_b.id(), shell.tabs().tab(tab_b.id()).unwrap().id());
        window.destroy();
    });
}
