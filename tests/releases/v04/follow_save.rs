// T066 regression: stopping Follow Log must never let ordinary Save replace a
// stationary log with the bounded tail that was being displayed.
//
// This file is included from `tests/releases/v04/mod.rs`, so it shares that
// file's imports and live helpers (`Scratch`, `live_shell`, `pump`,
// `wait_until`) and its test keeps its exact harness name.

#[test]
fn t066_live_stopped_log_does_not_overwrite_source() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("stopped-log-save");
        let profile = scratch.path("profile");
        let (window, shell) = live_shell(&profile);
        let runtime = shell.session().expect("session runtime");

        // A stationary log over the retained line budget: 5200 lines of
        // exactly 10 bytes each (52000 bytes).
        let mut original = String::new();
        for i in 0..5_200 {
            original.push_str(&format!("line {i:04}\n"));
        }
        assert_eq!(original.len(), 52_000);
        let log_path = scratch.write("stationary.log", original.as_bytes());
        let original_bytes = fs::read(&log_path).unwrap();

        let log_tab = shell.open_path(&log_path).unwrap();
        assert_eq!(log_tab.engine().text(), original);
        assert!(!log_tab.is_dirty());

        // Real Follow Log action: the view is replaced by the bounded tail.
        window.activate_action("win.follow-log", None).unwrap();
        pump();
        assert!(log_tab.is_following());
        assert!(log_tab.is_read_only());
        wait_until("bounded follow tail", || {
            let text = log_tab.engine().text();
            text.contains("line 5199\n") && !text.contains("line 0000\n")
        });
        let tail = log_tab.engine().text();
        assert!(
            tail.lines().count() <= rustpad_editor::follow::DEFAULT_MAX_LINES,
            "the followed view is bounded"
        );
        assert!(original.ends_with(&tail), "the view is a suffix of the log");
        assert!(tail.len() < original.len(), "the view drops the oldest lines");

        // Real Stop Following action: an editable frozen snapshot remains.
        window.activate_action("win.follow-stop", None).unwrap();
        pump();
        assert!(!log_tab.is_following());
        assert!(log_tab.follow_mode().is_none());
        assert!(!log_tab.is_read_only());
        assert!(log_tab.engine().view().is_editable());
        assert_eq!(log_tab.engine().text(), tail);
        assert!(log_tab.is_dirty(), "the partial snapshot is unsaved work");
        assert!(log_tab.display_title().starts_with('*'));

        // It is detached from the log before being marked dirty: no path,
        // watcher, raw byte baseline or journal base fingerprint remains.
        assert_eq!(log_tab.path(), None);
        assert!(!log_tab.has_watcher());
        assert_eq!(log_tab.raw_baseline(), None);
        assert_eq!(log_tab.base_fingerprint(), None);
        assert_ne!(log_tab.title(), "stationary.log");
        assert!(
            shell.status_label().text().contains("Save As"),
            "status: {}",
            shell.status_label().text()
        );

        // Ordinary Save (the call Save makes for the current document) has no
        // file to write and must leave every original byte in place.
        assert!(!shell.save_tab(&log_tab, None));
        assert_eq!(fs::read(&log_path).unwrap(), original_bytes);
        assert!(log_tab.is_dirty());
        assert_eq!(log_tab.engine().text(), tail);

        // Nothing re-binds or reloads the snapshot from the old log.
        let deadline = Instant::now() + Duration::from_millis(350);
        while Instant::now() < deadline {
            pump();
        }
        assert_eq!(log_tab.engine().text(), tail);
        assert_eq!(log_tab.path(), None);
        assert!(shell.conflict_manager().pending_conflicts().is_empty());
        assert_eq!(fs::read(&log_path).unwrap(), original_bytes);

        // Recovery keeps it as an untitled draft, never as the old log.
        wait_until("detached snapshot journaled", || {
            runtime.journal().recover().ok().is_some_and(|recovery| {
                recovery
                    .drafts
                    .iter()
                    .any(|draft| draft.snapshot.text == tail)
            })
        });
        let recovery = runtime.journal().recover().unwrap();
        for draft in recovery
            .drafts
            .iter()
            .filter(|draft| draft.snapshot.text == tail)
        {
            assert_eq!(draft.snapshot.meta.origin, None);
            assert_eq!(draft.snapshot.meta.base, None);
        }
        let state = rustpad_app::session::capture_workspace(shell.tabs());
        let saved = state
            .tabs
            .iter()
            .find(|saved| saved.key == log_tab.key())
            .expect("snapshot tab recorded in the workspace state");
        assert_eq!(saved.path, None);

        // The snapshot can still be kept deliberately in a new file.
        let copy_path = scratch.path("stationary-tail.log");
        assert!(shell.save_tab(&log_tab, Some(&copy_path)));
        assert_eq!(fs::read(&copy_path).unwrap(), tail.as_bytes());
        assert_eq!(log_tab.path().as_deref(), Some(copy_path.as_path()));
        assert!(!log_tab.is_dirty());
        assert_eq!(fs::read(&log_path).unwrap(), original_bytes);

        // A stopped view that still shows the whole unchanged file stays
        // attached to it, clean, and saves normally without changing bytes.
        let short_path = scratch.write("short.log", b"alpha\nbeta\n");
        let short_tab = shell.open_path(&short_path).unwrap();
        window.activate_action("win.follow-log", None).unwrap();
        pump();
        assert!(short_tab.is_following());
        assert_eq!(short_tab.engine().text(), "alpha\nbeta\n");
        window.activate_action("win.follow-stop", None).unwrap();
        pump();
        assert!(!short_tab.is_following());
        assert!(!short_tab.is_read_only());
        assert!(short_tab.engine().view().is_editable());
        assert_eq!(short_tab.path().as_deref(), Some(short_path.as_path()));
        assert_eq!(short_tab.title(), "short.log");
        assert!(!short_tab.is_dirty());
        assert!(short_tab.has_watcher());
        assert!(short_tab.raw_baseline().is_some());
        assert!(shell.save_tab(&short_tab, None));
        assert_eq!(fs::read(&short_path).unwrap(), b"alpha\nbeta\n");

        window.destroy();
        drop(shell);
    });
}
