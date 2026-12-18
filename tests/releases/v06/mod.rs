// RustPad v0.6 performance and large-file release acceptance tests (T091).
//
// These tests drive the real GTK window, the product filesystem store, the
// shared performance wiring, the virtualized read-only large-file viewer and
// its cancellable streaming search. They cover asynchronous open cancellation
// and failure paths, launch/file-drop policy routing, bounded navigation and
// exact original-offset copy, cross-window search/jump/cancellation, workspace
// session retention without journaling large-file contents, and restoring
// ordinary small-file editing budgets after large-file work.

use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use rustpad_app::conflicts::ConflictChoice;
use rustpad_app::launch::open_into;
use rustpad_app::shell::{Shell, Tab};
use rustpad_app::startup::main_window_at;
use rustpad_app::wiring::performance::large::{go_to_line, LargeSearchState};
use rustpad_app::wiring::performance::{
    install_performance_with, PerformancePolicy, PerformanceWiring,
};
use rustpad_editor::budgets::RenderFeature;
use rustpad_editor::gtk_thread;
use rustpad_editor::split::SplitOrientation;
use rustpad_editor::EditorEngine;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t091-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, relative: &str) -> PathBuf {
        let path = self.0.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pump() {
    let context = glib::MainContext::default();
    for _ in 0..8 {
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(6));
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let context = glib::MainContext::default();
    let deadline = Instant::now() + Duration::from_secs(25);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn new_live_shell(policy: PerformancePolicy) -> (gtk::Window, Rc<Shell>, Rc<PerformanceWiring>) {
    let window = gtk::Window::new();
    let shell = Shell::new(&window);
    let performance = install_performance_with(&shell, policy);
    rustpad_app::wiring::core::install_wiring(&shell);
    shell.present();
    pump();
    (window, shell, performance)
}

fn tab_for_path(shell: &Shell, path: &Path) -> Option<Rc<Tab>> {
    shell
        .tabs()
        .tabs()
        .into_iter()
        .find(|tab| tab.path().as_deref() == Some(path))
}

/// Build a deterministic CRLF/UTF-8 log with a rare token. The returned text
/// is the exact fixture content so searches and copies can be checked against
/// original byte offsets.
fn write_log_fixture(path: &Path, target_bytes: usize, token_every: usize) -> String {
    let mut text = String::with_capacity(target_bytes + 256);
    let mut index = 0usize;
    while text.len() < target_bytes {
        if index.is_multiple_of(token_every) {
            text.push_str(&format!(
                "L{index:07} İstanbul 🦀 NEEDLE alpha beta gamma delta\r\n"
            ));
        } else {
            text.push_str(&format!(
                "L{index:07} plain text alpha beta gamma delta epsilon zeta eta theta\r\n"
            ));
        }
        index += 1;
    }
    fs::write(path, text.as_bytes()).unwrap();
    text
}

fn write_ascii_fixture(path: &Path, target_bytes: usize, tag: &str) -> String {
    let mut text = String::with_capacity(target_bytes + 128);
    let mut index = 0usize;
    while text.len() < target_bytes {
        text.push_str(&format!(
            "{tag}-{index:07} alpha beta gamma delta epsilon\n"
        ));
        index += 1;
    }
    fs::write(path, text.as_bytes()).unwrap();
    text
}

fn resident_kib() -> u64 {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

#[test]
fn t091_live_async_open_cancellation() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("async-open");
        let slow = scratch.path("slow-zero.bin");
        {
            let file = fs::File::create(&slow).unwrap();
            file.set_len(4 * 1024 * 1024).unwrap();
        }
        let slow_again = scratch.path("slow-again.bin");
        {
            let file = fs::File::create(&slow_again).unwrap();
            file.set_len(2 * 1024 * 1024).unwrap();
        }
        let good = scratch.path("good.txt");
        fs::write(&good, b"after cancel\r\n\xC4\xB0zmir").unwrap();
        let invalid = scratch.path("invalid.txt");
        fs::write(&invalid, b"ok\xFFno").unwrap();

        let policy = PerformancePolicy {
            async_open: rustpad_storage::async_open::AsyncOpenLimits {
                chunk_bytes: 1,
                progress_step_bytes: 1,
                progress_capacity: 8,
                ..rustpad_storage::async_open::AsyncOpenLimits::default()
            },
            large_file_bytes: 8 * 1024 * 1024,
            large_view_bytes: 8 * 1024 * 1024,
            search_max_file_bytes: 1024 * 1024,
            ..PerformancePolicy::default()
        };
        let (window, shell, performance) = new_live_shell(policy);
        let sentinel = shell.current().unwrap();
        sentinel.engine().load("keep me");
        pump();

        // Start a large ordinary async open, then press the shared Cancel.
        let cancelled = shell.open_path_async(&slow).unwrap();
        let cancelled_id = cancelled.id();
        assert_ne!(cancelled_id, sentinel.id());
        let large_path = scratch.path("overlapping-large.log");
        write_log_fixture(&large_path, 9 * 1024 * 1024, 97);
        let large_tab = shell.open_path_async(&large_path).unwrap();
        assert_ne!(
            large_tab.id(),
            cancelled_id,
            "a large file cannot take a reserved tab"
        );
        assert!(large_tab.large_view().is_some());
        assert!(performance.jobs_ui().cancel_button().is_sensitive());
        performance.jobs_ui().cancel_button().emit_clicked();
        wait_until("cancelled async open drained", || {
            !performance.jobs_ui().is_active()
                && performance.async_open_service().stats().workers == 0
                && performance.async_open_service().stats().ready_results == 0
                && shell.tabs().tab(cancelled_id).is_none()
        });
        pump();
        assert!(
            performance.async_open_service().stats().counters.cancelled >= 1,
            "worker cancellation must be counted"
        );
        assert!(!performance.jobs_ui().progress_bar().is_visible());
        assert_eq!(performance.jobs_ui().progress_bar().fraction(), 0.0);
        assert_eq!(sentinel.engine().text(), "keep me");
        assert!(shell
            .status_label()
            .text()
            .contains("Cancelled background work"));

        // A subsequent ordinary open still installs its exact decoded text,
        // encoding and line endings in the bound target tab.
        let good_tab = shell.open_path_async(&good).unwrap();
        let good_id = good_tab.id();
        wait_until("good file installed after cancel", || {
            shell
                .tabs()
                .tab(good_id)
                .is_some_and(|tab| tab.path().as_deref() == Some(good.as_path()))
        });
        pump();
        let good_tab = shell.tabs().tab(good_id).unwrap();
        assert_eq!(good_tab.engine().text(), "after cancel\r\nİzmir");
        assert!(!good_tab.is_dirty());
        assert!(!good_tab.is_large_file_mode());
        assert!(good_tab.engine().view().is_editable());
        assert!(!performance.jobs_ui().progress_bar().is_visible());

        // A decoder failure reports the error and removes only its own
        // placeholder; the existing buffers remain intact.
        let before_tabs = shell.tabs().len();
        let bad_target = shell.open_path_async(&invalid).unwrap();
        let bad_id = bad_target.id();
        wait_until("decoder failure reported", || {
            shell.status_label().text().contains("Could not open")
                && !performance.jobs_ui().is_active()
                && performance.async_open_service().stats().workers == 0
        });
        pump();
        assert!(
            shell.status_label().text().contains("invalid")
                || shell.status_label().text().contains("UTF-8"),
            "decoder error status: {}",
            shell.status_label().text()
        );
        assert!(shell.tabs().tab(bad_id).is_none());
        assert_eq!(
            shell.tabs().tab(sentinel.id()).unwrap().engine().text(),
            "keep me"
        );
        assert_eq!(
            shell.tabs().tab(good_id).unwrap().engine().text(),
            "after cancel\r\nİzmir"
        );
        assert!(shell.tabs().len() <= before_tabs);
        assert!(!performance.jobs_ui().progress_bar().is_visible());

        // Closing a tab while its open is still in flight detaches the worker
        // and no late completion can update another tab.
        let closed_target = shell.open_path_async(&slow_again).unwrap();
        let closed_id = closed_target.id();
        let cancelled_before = performance.async_open_service().stats().counters.cancelled;
        shell.tabs().close(closed_id);
        wait_until("closed target worker detached", || {
            performance.async_open_service().stats().workers == 0
                && performance.async_open_service().stats().ready_results == 0
                && !performance.jobs_ui().is_active()
        });
        pump();
        assert!(shell.tabs().tab(closed_id).is_none());
        assert!(performance.async_open_service().stats().counters.cancelled > cancelled_before);
        assert_eq!(
            shell.tabs().tab(sentinel.id()).unwrap().engine().text(),
            "keep me"
        );
        assert_eq!(
            shell.tabs().tab(good_id).unwrap().engine().text(),
            "after cancel\r\nİzmir"
        );

        window.destroy();
    });
}

#[test]
fn t091_live_large_view_navigation_and_copy() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("large-view");
        let path = scratch.path("large.log");
        let text = write_log_fixture(&path, 5 * 1024 * 1024, 43);
        let expected_bytes = text.len() as u64;

        let policy = PerformancePolicy {
            large_file_bytes: 2048,
            large_view_bytes: 2048,
            search_max_file_bytes: 1024 * 1024,
            window_bytes: 2048,
            ..PerformancePolicy::default()
        };
        let (window, shell, performance) = new_live_shell(policy);

        // Normal launch/drop handler: launch::open_into goes through the shell
        // policy before any complete file read.
        open_into(&shell, &[gio::File::for_path(&path)]);
        pump();
        let tab = tab_for_path(&shell, &path).expect("large file tab attached");
        let view = tab.large_view().expect("large viewer selected by policy");
        assert!(tab.is_large_file_mode());
        assert!(tab.is_read_only());
        assert!(!tab.engine().view().is_editable());
        assert!(
            tab.engine().text().is_empty(),
            "large file must not be copied into the editor buffer"
        );
        assert_eq!(view.viewer().file_len(), expected_bytes);
        assert!(
            view.viewer().displayed_buffer_char_count() < 20_000,
            "GTK buffer must hold only the viewport"
        );
        assert!(view.status_text().contains("Read-only large-file viewer"));
        assert!(view.status_text().contains("window 2.0 KiB"));
        assert!(shell.status_label().text().contains("large file"));
        assert!(performance.budget_text().contains("viewer >"));
        assert!(performance.budget_text().contains("read-only"));

        // Bounded Go to Line through the real action and dialog: the input
        // event itself scans only a bounded slice, then indexing paints it.
        let target_line = 30_000u64;
        let expected_line = text
            .lines()
            .nth((target_line - 1) as usize)
            .expect("target line exists")
            .to_owned();
        assert!(text.lines().count() > target_line as usize);

        window
            .activate_action("win.goto-line", None)
            .expect("goto-line action");
        pump();
        let dialog = shell.go_to_line_dialog().expect("Go to Line dialog open");
        dialog.entry().set_text("0");
        dialog.go_button().emit_clicked();
        pump();
        assert!(dialog
            .message_label()
            .text()
            .contains("Enter a line number"));
        dialog.entry().set_text(&target_line.to_string());
        let before = view.viewer().index_progress().bytes_scanned;
        dialog.go_button().emit_clicked();
        let after = view.viewer().index_progress().bytes_scanned;
        assert!(
            after.saturating_sub(before) <= 2 * 1024 * 1024,
            "one bounded scroll/input event scanned {} bytes",
            after.saturating_sub(before)
        );
        assert!(
            after.saturating_sub(before) < expected_bytes,
            "navigation must not scan the whole file in one event"
        );
        pump();
        wait_until("target line painted", || {
            view.viewer().rendered_first_line() == Some(target_line - 1)
        });
        assert!(view.viewer().displayed_text().starts_with(&expected_line));

        // Direct helper agrees with the dialog and rejects zero/out-of-range.
        assert!(go_to_line(&shell, 1).unwrap());
        assert!(go_to_line(&shell, 0).is_err());

        // Cross-window copy keeps original file bytes (CRLF + UTF-8) even
        // though the visible display normalizes line terminators.
        let mut start = 65_536usize - 80;
        while !text.is_char_boundary(start) {
            start -= 1;
        }
        let mut end = 65_536usize + 1600;
        while !text.is_char_boundary(end) {
            end += 1;
        }
        assert!(end <= text.len());
        let expected_copy = text[start..end].to_owned();
        assert!(expected_copy.contains('\r'));
        view.viewer()
            .select_bytes(start as u64..end as u64)
            .unwrap();
        window
            .activate_action("win.copy", None)
            .expect("copy action");
        pump();
        assert!(
            shell.status_label().text().contains("large-file viewer"),
            "copy status: {}",
            shell.status_label().text()
        );
        let copied = view
            .viewer()
            .copy_selection()
            .unwrap()
            .expect("selection copied");
        assert_eq!(copied, expected_copy);
        assert_eq!(view.viewer().selection(), Some(start as u64..end as u64));

        // Select All is routed to the viewer (not the empty editor buffer).
        window
            .activate_action("win.select-all", None)
            .expect("select-all action");
        pump();
        assert_eq!(view.viewer().selection(), Some(0..expected_bytes));
        assert!(shell
            .status_label()
            .text()
            .contains("Selected the whole file"));

        // Fold large-file work into a real session workspace without
        // journaling the large file content.
        let startup_path = scratch.path("launch-large.log");
        let startup_text = write_log_fixture(&startup_path, 8_500_000, 997);
        let profile = scratch.path("profile");
        let window2 = gtk::Window::new();
        let shell2 = main_window_at(&window2, Some(&profile));
        open_into(&shell2, &[gio::File::for_path(&startup_path)]);
        shell2.present();
        wait_until("deferred startup/session ready", || {
            shell2.session_controller().is_some() && shell2.performance().is_some()
        });
        pump();
        let launch_tab = tab_for_path(&shell2, &startup_path).expect("launch large tab");
        let launch_view = launch_tab
            .large_view()
            .expect("launch path policy selected the viewer before full read");
        assert!(launch_tab.engine().text().is_empty());
        assert_eq!(launch_view.viewer().file_len(), startup_text.len() as u64);
        let workspace = rustpad_app::session::capture_workspace(shell2.tabs());
        assert!(
            workspace
                .tabs
                .iter()
                .any(|state| { state.path.as_deref() == Some(startup_path.as_path()) }),
            "large file stays in the workspace"
        );
        let runtime = shell2.session().expect("session runtime");
        runtime.submit_journal(&launch_tab);
        runtime.flush(shell2.tabs()).unwrap();
        assert!(
            runtime.journal().recover().unwrap().drafts.is_empty(),
            "large file contents must never enter the journal"
        );
        assert_eq!(
            fs::metadata(&startup_path).unwrap().len(),
            startup_text.len() as u64
        );

        // Restart from the same profile: the clean large tab restores in the
        // bounded viewer without reading the whole file into an editor buffer.
        drop(runtime);
        drop(launch_view);
        drop(launch_tab);
        window2.destroy();
        drop(shell2);
        drop(window2);
        let window3 = gtk::Window::new();
        let shell3 = main_window_at(&window3, Some(&profile));
        shell3.present();
        wait_until("restored large tab", || {
            tab_for_path(&shell3, &startup_path).is_some_and(|tab| tab.large_view().is_some())
        });
        let restored = tab_for_path(&shell3, &startup_path).unwrap();
        assert!(restored.large_view().is_some());
        assert!(restored.engine().text().is_empty());
        assert!(restored.is_large_file_mode());
        assert!(restored.is_read_only());
        window3.destroy();

        window.destroy();
    });
}

#[test]
fn t091_live_large_search_jump_and_cancellation() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("large-search");
        let path = scratch.path("search.log");
        let text = write_log_fixture(&path, 3 * 1024 * 1024, 97);
        let expected_hits = text.matches("NEEDLE").count();
        assert!(expected_hits > 0);

        let policy = PerformancePolicy {
            large_file_bytes: 2048,
            large_view_bytes: 2048,
            search_max_file_bytes: 1024 * 1024,
            window_bytes: 512,
            ..PerformancePolicy::default()
        };
        let (window, shell, performance) = new_live_shell(policy);
        let tab = shell.open_path(&path).unwrap();
        pump();
        let view = tab
            .large_view()
            .expect("policy routes the file into the large viewer");
        assert!(view
            .query_model_label()
            .text()
            .contains("Large-file search"));
        assert!(view.query_model_label().text().contains("never rewritten"));

        // Find action focuses the viewer's own bounded search field.
        window.activate_action("win.find", None).unwrap();
        pump();
        let entry = view.search_entry();
        let focus = entry
            .root()
            .and_then(|root| gtk::prelude::RootExt::focus(&root));
        assert!(
            focus.is_some_and(|widget| {
                widget == *entry.upcast_ref::<gtk::Widget>() || widget.is_ancestor(entry)
            }),
            "Find must put keyboard focus inside the large-file search field"
        );

        // Unsupported regex: explained in the UI, never run or rewritten.
        view.regex_toggle().set_active(true);
        view.search_entry().set_text("NEEDLE*");
        let scanned_before = view.viewer().index_progress().bytes_scanned;
        let error = view.start_search_from_entry(false).unwrap_err();
        assert!(error.contains("Unsupported"), "{error}");
        assert!(error.contains("not run") || error.contains("never substitutes"));
        let state = view.search_state();
        match &state {
            LargeSearchState::Unsupported(reason) => assert!(
                reason.contains("not run"),
                "unsupported reason should explain that the pattern was not run: {reason}"
            ),
            other => panic!("unexpected state: {other:?}"),
        }
        assert_eq!(view.search_entry().text().as_str(), "NEEDLE*");
        assert!(view.result_hits().is_empty());
        assert!(!view.is_searching());
        assert_eq!(
            view.viewer().index_progress().bytes_scanned,
            scanned_before,
            "an unsupported pattern must be rejected before reading bytes"
        );
        assert!(view.search_label().text().contains("never substitutes"));

        // A literal search completes in bounded windows and jumps to a hit in
        // original file offsets.
        view.regex_toggle().set_active(false);
        view.search_entry().set_text("NEEDLE");
        view.find_button().emit_clicked();
        wait_until("large literal search complete", || {
            matches!(view.search_state(), LargeSearchState::Complete { .. })
        });
        pump();
        assert_eq!(view.result_match_count(), Some(expected_hits));
        let hits = view.result_hits();
        assert_eq!(hits.len(), expected_hits);
        for hit in &hits {
            let start = hit.range.start as usize;
            let end = hit.range.end as usize;
            assert_eq!(&text[start..end], "NEEDLE");
        }
        let first = hits.first().unwrap().clone();
        let first_offset = first.range.start as usize;
        let expected_line = text[..first_offset].matches('\n').count() as u64 + 1;
        assert_eq!(first.line, expected_line);
        assert_eq!(view.viewer().selection(), Some(first.range.clone()));
        assert!(view.search_label().text().contains("Match at line"));

        // Next/Previous actions route to the viewer and stay in file offsets.
        let second = hits.get(1).expect("at least two matches").clone();
        window.activate_action("win.find-next", None).unwrap();
        pump();
        assert_eq!(view.viewer().selection(), Some(second.range.clone()));
        assert!(shell.status_label().text().contains("bytes"));
        window.activate_action("win.find-previous", None).unwrap();
        pump();
        assert_eq!(view.viewer().selection(), Some(first.range.clone()));

        // Cross-window search cancellation through both Cancel buttons.
        view.search_entry().set_text("NEEDLE");
        view.start_search_from_entry(false).unwrap();
        assert!(view.is_searching());
        view.cancel_search_button().emit_clicked();
        assert!(matches!(view.search_state(), LargeSearchState::Cancelled));
        assert!(view.result_hits().is_empty());
        view.search_entry().set_text("NEEDLE");
        view.start_search_from_entry(false).unwrap();
        assert!(view.is_searching());
        performance.jobs_ui().cancel_button().emit_clicked();
        wait_until("shared cancel stops large search", || {
            !view.is_searching() && !performance.jobs_ui().is_active()
        });
        pump();
        assert!(matches!(view.search_state(), LargeSearchState::Cancelled));
        assert!(view.result_hits().is_empty());

        // Replacement after a completed search makes retained hits stale.
        view.search_entry().set_text("NEEDLE");
        view.find_button().emit_clicked();
        wait_until("search complete before replacement", || {
            matches!(view.search_state(), LargeSearchState::Complete { .. })
        });
        let replacement = scratch.path("replacement.log");
        fs::write(&replacement, b"replacement\n").unwrap();
        fs::rename(&replacement, &path).unwrap();
        let stale = view.find_next().unwrap_err();
        assert!(
            stale.contains("changed") || stale.contains("stale"),
            "unexpected stale error: {stale}"
        );
        assert!(view.result_hits().is_empty());
        assert!(matches!(view.search_state(), LargeSearchState::Failed(_)));

        window.destroy();
    });
}

#[test]
fn t091_live_edit_budgets_restore_small_file() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("edit-budgets");
        let medium = scratch.path("medium.json");
        let mut medium_text = String::from("{\"data\":\"");
        while medium_text.len() < 2 * 1024 * 1024 + 128 * 1024 {
            medium_text.push_str("abcdefghijklmnopqrstuvwxyz0123456789");
        }
        medium_text.push_str("\"}\n");
        fs::write(&medium, medium_text.as_bytes()).unwrap();
        let medium_len = medium_text.len() as u64;
        let small = scratch.path("small.json");
        fs::write(&small, b"{\"a\":[1,2]}\n").unwrap();

        // Phase A: an ordinary file above the edit/render budget but below the
        // viewer threshold opens in the guarded large-file editor mode.
        let policy = PerformancePolicy {
            async_open: rustpad_storage::async_open::AsyncOpenLimits {
                chunk_bytes: 4096,
                progress_step_bytes: 4096,
                progress_capacity: 1024,
                ..rustpad_storage::async_open::AsyncOpenLimits::default()
            },
            large_file_bytes: 512,
            large_view_bytes: 8 * 1024 * 1024,
            search_max_file_bytes: 8 * 1024 * 1024,
            ..PerformancePolicy::default()
        };
        let (window, shell, performance) = new_live_shell(policy);
        let medium_tab = shell.open_path_async(&medium).unwrap();
        let medium_id = medium_tab.id();
        wait_until("budgeted medium file loaded", || {
            shell.tabs().tab(medium_id).is_some_and(|tab| {
                tab.engine().text().len() == medium_text.len() && !performance.is_busy()
            })
        });
        pump();
        let medium_tab = shell.tabs().tab(medium_id).unwrap();
        assert!(medium_tab.is_large_file_mode());
        assert!(medium_tab.is_read_only());
        assert!(!medium_tab.engine().view().is_editable());
        let medium_budget = medium_tab.render_budget().expect("render budget attached");
        assert!(!medium_budget.allows(RenderFeature::Syntax));
        assert!(!medium_budget.allows(RenderFeature::Folding));
        assert!(!medium_budget.allows(RenderFeature::Wrapping));
        assert!(!medium_budget.allows(RenderFeature::MatchOverlays));
        assert!(medium_budget.status_text().contains("Paused"));
        assert!(!medium_tab
            .engine()
            .buffer()
            .property::<bool>("highlight-syntax"));
        // Mutating commands refuse the protected document without edits.
        let expect_undo = medium_tab.engine().buffer().can_undo();
        window.activate_action("win.pretty-print", None).unwrap();
        pump();
        assert!(shell.status_label().text().contains("read-only"));
        assert_eq!(medium_tab.engine().text().len(), medium_text.len());
        assert_eq!(medium_tab.engine().buffer().can_undo(), expect_undo);

        // A subsequent small file gets a normal editable tab and its rendering
        // features are automatically enabled again.
        let small_tab = shell.open_path(&small).unwrap();
        pump();
        assert_ne!(small_tab.id(), medium_tab.id());
        assert_eq!(small_tab.engine().text(), "{\"a\":[1,2]}\n");
        assert!(!small_tab.is_large_file_mode());
        assert!(!small_tab.is_read_only());
        assert!(small_tab.engine().view().is_editable());
        let small_budget = small_tab.render_budget().expect("render budget attached");
        assert!(small_budget.allows(RenderFeature::Syntax));
        assert!(small_budget.allows(RenderFeature::Folding));
        assert!(small_budget.allows(RenderFeature::Wrapping));
        assert!(small_budget.allows(RenderFeature::MatchOverlays));
        assert!(small_tab
            .engine()
            .buffer()
            .property::<bool>("highlight-syntax"));
        // Existing small-file formatting + one-step undo still work.
        window.activate_action("win.pretty-print", None).unwrap();
        pump();
        assert_eq!(
            small_tab.engine().text(),
            "{\n  \"a\": [\n    1,\n    2\n  ]\n}\n"
        );
        window.activate_action("win.undo", None).unwrap();
        pump();
        assert_eq!(small_tab.engine().text(), "{\"a\":[1,2]}\n");
        // The large tab remains read-only and unchanged after small-file work.
        let medium_after = shell.tabs().tab(medium_id).unwrap();
        assert!(medium_after.is_large_file_mode());
        assert!(!medium_after.engine().view().is_editable());
        assert_eq!(
            fs::metadata(&medium).unwrap().len(),
            medium_len,
            "large-file work and small-file edits never rewrite the source"
        );
        window.destroy();

        // Phase B: after the virtualized viewer handled a large file, small
        // files still open with default editable behavior and search UI.
        let viewer_file = scratch.path("viewer.log");
        let viewer_text = write_log_fixture(&viewer_file, 64 * 1024, 17);
        let policy = PerformancePolicy {
            large_file_bytes: 512,
            large_view_bytes: 512,
            search_max_file_bytes: 1024 * 1024,
            window_bytes: 1024,
            ..PerformancePolicy::default()
        };
        let (window, shell, _performance) = new_live_shell(policy);
        let viewer_tab = shell.open_path(&viewer_file).unwrap();
        pump();
        assert!(viewer_tab.large_view().is_some());
        assert!(viewer_tab.engine().text().is_empty());
        let small2 = scratch.path("small-after-viewer.txt");
        fs::write(&small2, b"small default\nsecond line\n").unwrap();
        let small_tab = shell.open_path(&small2).unwrap();
        pump();
        assert!(small_tab.large_view().is_none());
        assert_eq!(small_tab.engine().text(), "small default\nsecond line\n");
        assert!(!small_tab.is_read_only());
        assert!(small_tab.engine().view().is_editable());
        let small_budget = small_tab.render_budget().expect("render budget attached");
        assert!(small_budget.allows(RenderFeature::Syntax));
        assert!(small_budget.allows(RenderFeature::Folding));
        assert!(small_budget.allows(RenderFeature::Wrapping));
        assert!(small_budget.allows(RenderFeature::MatchOverlays));
        window.activate_action("win.find", None).unwrap();
        pump();
        let search = shell.search().expect("search wiring installed");
        assert!(search.dialog().widget().is_visible());
        assert_eq!(
            viewer_tab.large_view().unwrap().viewer().file_len(),
            viewer_text.len() as u64
        );
        assert_eq!(
            fs::metadata(&viewer_file).unwrap().len(),
            viewer_text.len() as u64
        );
        window.destroy();
    });
}

/// Regression (T091 fix-03): every File > Encoding command on a large-file
/// viewer tab must be refused before reading the file, leaving the hidden
/// editor placeholder empty and memory bounded.
#[test]
fn t091_live_large_view_encoding_refused_without_loading_buffer() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("encoding-gate");
        let path = scratch.path("large-ascii.log");
        let text = write_ascii_fixture(&path, 4 * 1024 * 1024, "row");
        let policy = PerformancePolicy {
            large_file_bytes: 2048,
            large_view_bytes: 2048,
            search_max_file_bytes: 1024 * 1024,
            window_bytes: 2048,
            ..PerformancePolicy::default()
        };
        let (window, shell, _performance) = new_live_shell(policy);
        let tab = shell.open_path(&path).unwrap();
        pump();
        assert!(
            tab.large_view().is_some(),
            "large file uses the bounded viewer"
        );
        assert!(tab.engine().text().is_empty());
        let before_rss = resident_kib();

        for (action, target) in [
            ("win.reopen-with-encoding", "windows-1254"),
            ("win.convert-encoding", "windows-1254"),
            ("win.set-bom", "on"),
            ("win.set-line-ending", "crlf"),
        ] {
            window
                .activate_action(action, Some(&target.to_variant()))
                .unwrap_or_else(|_| panic!("{action} registered"));
            let tab = shell.tabs().tab(tab.id()).expect("viewer tab kept");
            assert!(
                tab.engine().text().is_empty(),
                "{action} must not load the large file into the editor buffer"
            );
            assert!(tab.large_view().is_some());
            assert!(tab.raw_baseline().is_none());
            let status = shell.status_label().text();
            assert!(
                status.contains("large-file viewer"),
                "{action} must be refused through the viewer gate, got: {status}"
            );
        }
        let after_rss = resident_kib();
        if before_rss > 0 && after_rss > 0 {
            assert!(
                after_rss.saturating_sub(before_rss) < (text.len() as u64) / (2 * 1024),
                "refused encoding commands grew RSS by {} KiB for a {} byte file",
                after_rss.saturating_sub(before_rss),
                text.len()
            );
        }
        pump();
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            text.len() as u64,
            "refused commands never rewrite the source file"
        );
        window.destroy();
    });
}

/// Regression (T091 fix-03): tools run on the active document must refuse a
/// large-file viewer tab instead of hashing/parsing/formatting its empty hidden
/// editor placeholder, including Compare Tabs when the viewer is the other tab.
#[test]
fn t091_live_large_view_tools_refuse_hidden_buffer() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("tools-gate");
        let large = scratch.path("large.log");
        let large_text = write_ascii_fixture(&large, 1024 * 1024, "large");
        let small = scratch.path("small.json");
        fs::write(&small, b"{\"a\":1}\n").unwrap();
        let policy = PerformancePolicy {
            large_file_bytes: 2048,
            large_view_bytes: 2048,
            search_max_file_bytes: 1024 * 1024,
            window_bytes: 2048,
            ..PerformancePolicy::default()
        };
        let (window, shell, _performance) = new_live_shell(policy);
        let large_tab = shell.open_path(&large).unwrap();
        pump();
        assert!(large_tab.large_view().is_some());
        assert!(large_tab.engine().text().is_empty());
        let tools = shell.tools().expect("tools wiring installed");

        for action in [
            "win.checksum-editor-sha256",
            "win.checksum-editor-crc32",
            "win.json-tree",
            "win.jwt-inspect",
            "win.sql-validate",
            "win.pretty-print",
            "win.diff-tabs",
        ] {
            window.activate_action(action, None).unwrap();
            pump();
            let status = shell.status_label().text();
            assert!(
                status.contains("large-file viewer"),
                "{action} must be refused through the viewer gate, got: {status}"
            );
            assert!(
                tools.output_text().is_none(),
                "{action} hidden-buffer output"
            );
            assert!(
                tools.json_tree_preview().is_none(),
                "{action} must not open a JSON tree for the placeholder"
            );
            assert!(
                tools.last_diff().is_none(),
                "{action} compared the placeholder"
            );
            assert!(large_tab.engine().text().is_empty());
        }
        window
            .activate_action("win.checksum", Some(&"text-sha256".to_variant()))
            .unwrap();
        pump();
        assert!(shell.status_label().text().contains("large-file viewer"));
        assert!(tools.output_text().is_none());
        assert_eq!(fs::metadata(&large).unwrap().len(), large_text.len() as u64);

        // Compare Tabs must also refuse when the viewer is the non-current
        // tab; otherwise the ordinary tab would diff against the empty buffer.
        let small_tab = shell.open_path(&small).unwrap();
        pump();
        assert_ne!(small_tab.id(), large_tab.id());
        assert!(small_tab.has_editor_document());
        window.activate_action("win.diff-tabs", None).unwrap();
        pump();
        assert!(
            shell.status_label().text().contains("large-file viewer"),
            "Compare Tabs must refuse a viewer tab on either side: {}",
            shell.status_label().text()
        );
        assert!(tools.last_diff().is_none());
        assert!(tools.output_text().is_none());

        // Ordinary tabs keep their normal tool behavior after the refusals.
        window
            .activate_action("win.checksum-editor-sha256", None)
            .unwrap();
        pump();
        assert!(tools.output_text().is_some());
        assert!(large_tab.engine().text().is_empty());

        // Save All is scoped to the window. It still saves the ordinary
        // document when the read-only viewer has focus.
        let buffer = small_tab.engine().buffer();
        buffer.insert(&mut buffer.end_iter(), "updated");
        assert!(small_tab.is_dirty());
        shell.show_tab(&large_tab);
        window.activate_action("win.save-all", None).unwrap();
        pump();
        assert!(!small_tab.is_dirty());
        assert_eq!(
            fs::read_to_string(&small).unwrap(),
            small_tab.engine().text()
        );
        assert_eq!(fs::read_to_string(&large).unwrap(), large_text);
        window.destroy();
    });
}

/// Regression (T091 fix-36): the parameterized `win.checksum` action uses the
/// same viewer gate as the dedicated raw-file actions. Raw-file targets run in
/// the bounded viewer, while editor-text targets stay refused instead of
/// hashing the hidden empty placeholder buffer.
#[test]
fn t091_live_large_view_checksum_targets() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("checksum-targets");
        let path = scratch.path("large-checksum.log");
        let text = write_ascii_fixture(&path, 1024 * 1024, "sum");
        let expected_sha = rustpad_tools::checksum::sha256_hex(text.as_bytes());
        let expected_crc = rustpad_tools::checksum::crc32_hex(text.as_bytes());
        let policy = PerformancePolicy {
            large_file_bytes: 2048,
            large_view_bytes: 2048,
            search_max_file_bytes: 1024 * 1024,
            window_bytes: 2048,
            ..PerformancePolicy::default()
        };
        let (window, shell, _performance) = new_live_shell(policy);
        let tab = shell.open_path(&path).unwrap();
        pump();
        assert!(tab.large_view().is_some());
        assert!(tab.engine().text().is_empty());
        let tools = shell.tools().expect("tools wiring installed");

        // Editor-text targets remain refused on the viewer tab, including the
        // explicit text mode and the bare algorithm aliases.
        for target in ["text-sha256", "text-crc32", "sha256", "crc32"] {
            window
                .activate_action("win.checksum", Some(&target.to_variant()))
                .unwrap();
            pump();
            let status = shell.status_label().text();
            assert!(
                status.contains("large-file viewer"),
                "win.checksum::{target} must be refused in the viewer, got: {status}"
            );
            assert!(
                tools.output_text().is_none(),
                "win.checksum::{target} must not hash the hidden placeholder"
            );
            assert!(tab.engine().text().is_empty());
        }

        // Raw-file targets resolve to the raw-file worker and complete without
        // touching the viewer's empty placeholder.
        for (target, label, digest) in [
            (
                "file-sha256",
                "SHA-256 of Raw File Bytes",
                expected_sha.as_str(),
            ),
            (
                "file-crc32",
                "CRC-32 of Raw File Bytes",
                expected_crc.as_str(),
            ),
            (
                "raw:sha256",
                "SHA-256 of Raw File Bytes",
                expected_sha.as_str(),
            ),
            (
                "raw-file-bytes:crc32",
                "CRC-32 of Raw File Bytes",
                expected_crc.as_str(),
            ),
        ] {
            window
                .activate_action("win.checksum", Some(&target.to_variant()))
                .unwrap();
            wait_until(&format!("win.checksum::{target} completed"), || {
                let status = shell.status_label().text();
                status.contains(&format!("{label} computed for raw file bytes"))
                    && tools.output_text().is_some_and(|body| {
                        body.contains(digest) && body.contains("Raw file bytes")
                    })
            });
            pump();
            let status = shell.status_label().text();
            assert!(
                status.contains(&format!("{label} computed for raw file bytes")),
                "win.checksum::{target} status: {status}"
            );
            assert!(tab.engine().text().is_empty());
            assert!(tab.large_view().is_some());
        }
        assert_eq!(fs::metadata(&path).unwrap().len(), text.len() as u64);
        window.destroy();
    });
}

/// Regression (T091 fix-03): an ordinary async open reserves its reused empty
/// tab. A following small synchronous open through launch/startup must not
/// steal that reserved tab, and both files must remain in distinct tabs.
#[test]
fn t091_mixed_size_launch_keeps_distinct_tabs() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("mixed-size-launch");
        let medium = scratch.path("medium.txt");
        let medium_text = write_ascii_fixture(
            &medium,
            (rustpad_app::shell::SYNC_OPEN_MAX_BYTES + 64 * 1024) as usize,
            "medium",
        );
        let small = scratch.path("small.txt");
        let small_text = "small file content\n";
        fs::write(&small, small_text).unwrap();
        let profile = scratch.path("profile");

        let window = gtk::Window::new();
        let (shell, _handle) = rustpad_app::startup::start_window_at(&window, Some(&profile));
        open_into(
            &shell,
            &[gio::File::for_path(&medium), gio::File::for_path(&small)],
        );

        assert_eq!(
            shell.tabs().len(),
            2,
            "the medium open reserves the first tab; the small file gets a distinct tab"
        );
        let small_tab = tab_for_path(&shell, &small).expect("small file installed synchronously");
        assert_eq!(small_tab.engine().text(), small_text);
        let reserved = shell
            .tabs()
            .tabs()
            .into_iter()
            .find(|tab| tab.id() != small_tab.id())
            .expect("medium placeholder tab");
        assert!(shell.is_open_pending(&reserved));
        assert!(reserved.path().is_none());
        assert!(reserved.engine().text().is_empty());

        shell.present();
        wait_until("medium file installed into its reserved tab", || {
            tab_for_path(&shell, &medium).is_some_and(|tab| tab.engine().text() == medium_text)
        });
        wait_until("deferred startup wiring", || shell.search().is_some());
        pump();
        assert_eq!(shell.tabs().len(), 2);
        let medium_tab = tab_for_path(&shell, &medium).expect("medium tab present");
        assert_eq!(medium_tab.engine().text(), medium_text);
        assert_eq!(
            tab_for_path(&shell, &small).unwrap().engine().text(),
            small_text
        );
        // Closing the small tab leaves the medium file open (the original bug
        // lost it when the synchronous open stole its reserved placeholder).
        shell.tabs().close(small_tab.id());
        assert!(tab_for_path(&shell, &medium).is_some_and(|tab| tab.engine().text() == medium_text));
        window.destroy();
    });
}

/// Regression (T091 fix-03): user edits typed into a placeholder while an
/// async open is in flight are preserved; the stale completion never
/// overwrites, rebinds or removes the edited tab.
#[test]
fn t091_async_open_preserves_edits_made_while_loading() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("inflight-edit");
        let slow = scratch.path("slow.txt");
        write_ascii_fixture(&slow, 2 * 1024 * 1024, "slow");
        let policy = PerformancePolicy {
            async_open: rustpad_storage::async_open::AsyncOpenLimits {
                chunk_bytes: 64 * 1024,
                progress_step_bytes: 64 * 1024,
                progress_capacity: 64,
                ..rustpad_storage::async_open::AsyncOpenLimits::default()
            },
            large_file_bytes: 8 * 1024 * 1024,
            large_view_bytes: 8 * 1024 * 1024,
            search_max_file_bytes: 1024 * 1024,
            ..PerformancePolicy::default()
        };
        let (window, shell, performance) = new_live_shell(policy);
        let target = shell.open_path_async(&slow).unwrap();
        assert!(shell.is_open_pending(&target));
        let buffer = target.engine().buffer();
        buffer.begin_user_action();
        buffer.insert(&mut buffer.end_iter(), "draft edit while loading");
        buffer.end_user_action();
        buffer.set_modified(true);
        assert!(!target.is_pristine());
        assert_eq!(target.engine().text(), "draft edit while loading");

        wait_until("stale async open completion drained", || {
            !performance.is_busy()
                && performance.async_open_service().stats().workers == 0
                && performance.async_open_service().stats().ready_results == 0
        });
        pump();
        let kept = shell.tabs().tab(target.id()).expect("edited tab kept");
        assert_eq!(kept.engine().text(), "draft edit while loading");
        assert!(
            kept.path().is_none(),
            "stale completion must not rebind the edited tab"
        );
        assert!(shell.status_label().text().contains("Could not open"));
        assert!(kept.engine().buffer().is_modified());

        let small = scratch.path("small.txt");
        fs::write(&small, b"next file\n").unwrap();
        let small_tab = shell.open_path(&small).unwrap();
        pump();
        assert_ne!(small_tab.id(), target.id());
        assert_eq!(small_tab.engine().text(), "next file\n");
        assert_eq!(
            shell.tabs().tab(target.id()).unwrap().engine().text(),
            "draft edit while loading"
        );
        window.destroy();
    });
}

/// Regression (T091 review): real action routing keeps Ctrl+A in the search
/// entry native while the viewer selects all original bytes, Copy reports the
/// viewer copy budget through the established action, and Go to Line past EOF
/// reports the invalid line without moving the prior location.
#[test]
fn t091_live_large_view_key_routing_copy_budget_and_past_eof() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("large-routing");
        let path = scratch.path("routing.log");
        let text = write_log_fixture(&path, 9 * 1024 * 1024, 211);
        let expected_bytes = text.len() as u64;

        let policy = PerformancePolicy {
            large_file_bytes: 2048,
            large_view_bytes: 2048,
            search_max_file_bytes: 1024 * 1024,
            window_bytes: 4096,
            ..PerformancePolicy::default()
        };
        let (window, shell, _performance) = new_live_shell(policy);
        let tab = shell.open_path(&path).unwrap();
        pump();
        let view = tab
            .large_view()
            .expect("policy routes the file into the large viewer");
        assert_eq!(view.viewer().file_len(), expected_bytes);

        // Viewer selection survives an unfocused value change, then focusing
        // the search entry and invoking Select All edits only the entry text.
        view.focus();
        view.viewer().select_bytes(4..12).unwrap();
        assert_eq!(view.viewer().selection(), Some(4..12));
        window.activate_action("win.find", None).unwrap();
        pump();
        let entry = view.search_entry();
        entry.set_text("needle in entry");
        entry.select_region(0, 0);
        pump();
        let focus = entry
            .root()
            .and_then(|root| gtk::prelude::RootExt::focus(&root));
        assert!(
            focus.is_some_and(|widget| {
                widget == *entry.upcast_ref::<gtk::Widget>() || widget.is_ancestor(entry)
            }),
            "the viewer search entry owns focus"
        );
        window.activate_action("win.select-all", None).unwrap();
        pump();
        assert_eq!(
            entry.selection_bounds(),
            Some((0, "needle in entry".len() as i32)),
            "Select All in the search entry must keep native text editing"
        );
        assert_eq!(
            view.viewer().selection(),
            Some(4..12),
            "the search entry action must not select the whole viewer"
        );
        assert_eq!(entry.text().as_str(), "needle in entry");

        // Focused viewer Select All selects the entire original file even
        // though the GTK buffer holds only the viewport.
        view.focus();
        pump();
        window.activate_action("win.select-all", None).unwrap();
        pump();
        assert_eq!(view.viewer().selection(), Some(0..expected_bytes));
        assert!(
            view.viewer().displayed_buffer_char_count() < 20_000,
            "whole-file selection must not load the original into the buffer"
        );
        assert!(shell
            .status_label()
            .text()
            .contains("Selected the whole file"));

        // Copy over the default 8 MiB budget reports the limit through the
        // routed viewer action and keeps the selection.
        window.activate_action("win.copy", None).unwrap();
        pump();
        let copy_status = shell.status_label().text();
        assert!(
            copy_status.contains("Copy limited to 8.0 MiB")
                && copy_status.contains("large-file viewer")
                && copy_status.contains("9."),
            "copy budget status: {copy_status}"
        );
        assert_eq!(view.viewer().selection(), Some(0..expected_bytes));
        assert!(view.viewer().status_text().contains("copy budget"));

        // Complete indexing so the exact line count is known, move to a known
        // line, then request a line past EOF through the real dialog/action.
        wait_until("large routing fixture indexed", || {
            view.viewer().index_progress().complete
        });
        pump();
        let total_lines = view
            .viewer()
            .status()
            .total_lines
            .expect("complete index has a line count");
        assert!(total_lines > 100);
        assert!(go_to_line(&shell, 37).unwrap());
        pump();
        let before_line = view.viewer().first_line();
        assert_eq!(before_line, 36);
        let past = total_lines + 25;
        window
            .activate_action("win.goto-line", None)
            .expect("goto-line action");
        pump();
        let dialog = shell.go_to_line_dialog().expect("Go to Line dialog open");
        dialog.entry().set_text(&past.to_string());
        dialog.go_button().emit_clicked();
        pump();
        assert!(
            shell.go_to_line_dialog().is_some(),
            "an invalid line keeps the dialog open"
        );
        let message = dialog.message_label().text().to_string();
        assert!(
            message.contains("outside the file")
                && message.contains(&format!("Line {past}"))
                && message.contains(&total_lines.to_string()),
            "invalid-line message: {message}"
        );
        assert!(shell.status_label().text().contains("Go to Line:"));
        assert_eq!(view.viewer().first_line(), before_line);
        assert_eq!(view.viewer().rendered_first_line(), Some(before_line));
        dialog.cancel_button().emit_clicked();
        pump();

        let direct = go_to_line(&shell, total_lines + 5).unwrap_err();
        assert!(
            direct.contains("outside the file")
                && direct.contains(&format!("Line {}", total_lines + 5)),
            "direct past-EOF error: {direct}"
        );
        assert_eq!(view.viewer().first_line(), before_line);
        window.destroy();
    });
}

/// Regression (T091 review): a giant single-line GTK fixture validates a
/// pending Go to Line jump at EOF instead of clamping it, reports line 2 as
/// invalid, restores line 1, and Reload treats bounded indexing as progress.
#[test]
fn t091_live_giant_single_line_pending_jump_and_reload() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("giant-single-line");
        let path = scratch.path("giant-line.log");
        let unit = "aé🦀";
        let repeats = (3 * 1024 * 1024) / unit.len();
        let text = unit.repeat(repeats);
        assert!(!text.contains('\n'));
        fs::write(&path, text.as_bytes()).unwrap();
        let expected_bytes = text.len() as u64;

        let policy = PerformancePolicy {
            large_file_bytes: 1024,
            large_view_bytes: 1024,
            search_max_file_bytes: 1024 * 1024,
            window_bytes: 4096,
            ..PerformancePolicy::default()
        };
        let (window, shell, _performance) = new_live_shell(policy);
        let tab = shell.open_path(&path).unwrap();
        let view = tab
            .large_view()
            .expect("policy routes the giant line into the large viewer");
        assert_eq!(view.viewer().file_len(), expected_bytes);
        assert!(
            !view.viewer().index_progress().complete,
            "the giant single line needs background indexing"
        );

        // A line impossible for the known file size is rejected immediately
        // without moving or scanning.
        let scanned_before = view.viewer().index_progress().bytes_scanned;
        let impossible = go_to_line(&shell, u64::MAX).unwrap_err();
        assert!(
            impossible.contains("outside the file"),
            "impossible line error: {impossible}"
        );
        assert_eq!(view.viewer().first_line(), 0);
        assert_eq!(
            view.viewer().index_progress().bytes_scanned,
            scanned_before,
            "an impossible line must not trigger indexing work"
        );

        // Line 2 exists? It cannot, but it is plausible for the known file
        // size until indexing reaches EOF, so it remains a pending jump.
        assert!(!view.go_to_line(2).unwrap(), "line 2 is pending");
        assert_eq!(view.viewer().first_line(), 1);
        assert!(view.viewer().has_pending_scroll());
        wait_until("giant line indexing reaches EOF and rejects", || {
            view.viewer().index_progress().complete && !view.viewer().has_pending_scroll()
        });
        pump();
        assert_eq!(view.viewer().first_line(), 0);
        let status = view.viewer().status_text();
        assert!(
            status.contains("outside the file") && status.contains("line 2"),
            "pending past-EOF jump must report invalid line: {status}"
        );
        let displayed = view.viewer().displayed_text();
        assert!(displayed.starts_with('a'), "line 1 is painted again");
        assert!(
            view.viewer().displayed_buffer_char_count() < 64 * 1024,
            "giant line display stays bounded"
        );

        let direct = go_to_line(&shell, 2).unwrap_err();
        assert!(
            direct.contains("outside the file") && direct.contains("Line 2"),
            "direct past-EOF error: {direct}"
        );
        assert!(shell
            .status_label()
            .text()
            .contains("Go to Line: Line 2 is outside the file (1 lines)"));
        assert_eq!(view.viewer().first_line(), 0);

        // Reloading another giant single line must return success while its
        // bounded indexing continues in the background, and clear the old
        // navigation error.
        fs::write(&path, vec![b'Z'; 3 * 1024 * 1024]).unwrap();
        view.reload().unwrap();
        assert!(matches!(view.search_state(), LargeSearchState::Idle));
        assert!(
            !view.viewer().status_text().contains("outside the file"),
            "old navigation error must clear on successful reload: {}",
            view.viewer().status_text()
        );
        wait_until("reloaded giant line indexed and rendered", || {
            view.viewer().index_progress().complete
                && view.viewer().displayed_text().starts_with("ZZZZ")
        });
        pump();
        assert_eq!(view.viewer().first_line(), 0);
        assert_eq!(view.viewer().file_len(), 3 * 1024 * 1024);
        window.destroy();
    });
}

/// Append `source` to `target` the way `cat source >> target` does.
fn append_file(target: &Path, source: &Path) {
    let mut from = fs::File::open(source).unwrap();
    let mut to = fs::OpenOptions::new().append(true).open(target).unwrap();
    std::io::copy(&mut from, &mut to).unwrap();
}

fn append_buffer_text(tab: &Tab, text: &str) {
    let buffer = tab.engine().buffer();
    buffer.begin_user_action();
    buffer.insert(&mut buffer.end_iter(), text);
    buffer.end_user_action();
}

/// Regression (T091 fix-16): an ordinary editable tab whose file grows past
/// the viewer threshold (a live log that is appended to, rotated or replaced)
/// must not be read into the GTK buffer by the 150 ms file watcher. A clean
/// tab switches to the read-only large-file viewer; a dirty tab keeps its
/// text, reports the size without reading the disk version, blocks a plain
/// Save over the unread file, and can still Keep Local or Reload into the
/// viewer. Shrinking the file back resumes ordinary conflict handling.
#[test]
fn t091_live_watched_file_growing_past_viewer_threshold() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("watched-growth");
        let big = scratch.path("fixtures/big.log");
        drop(write_ascii_fixture(&big, 16 * 1024 * 1024, "grown"));
        let big_len = fs::metadata(&big).unwrap().len();
        let policy = PerformancePolicy {
            large_file_bytes: 4096,
            large_view_bytes: 4096,
            search_max_file_bytes: 1024 * 1024,
            window_bytes: 4096,
            ..PerformancePolicy::default()
        };
        let (window, shell, _performance) = new_live_shell(policy);
        let modes = shell.file_modes().expect("file-mode wiring installed");

        // Clean tab: `cat big >> app.log` while it is open.
        let clean = scratch.path("app.log");
        fs::write(&clean, b"line\n").unwrap();
        let clean_tab = shell.open_path(&clean).unwrap();
        pump();
        assert!(
            clean_tab.large_view().is_none(),
            "a 5-byte file is editable"
        );
        assert_eq!(clean_tab.engine().text(), "line\n");
        assert!(!clean_tab.is_dirty());
        clean_tab.split(SplitOrientation::Horizontal).unwrap();
        pump();
        assert!(clean_tab.is_split());
        let clean_id = clean_tab.id();
        let before_rss = resident_kib();
        append_file(&clean, &big);
        let grown_len = fs::metadata(&clean).unwrap().len();
        assert_eq!(grown_len, big_len + 5);
        modes.poll_watchers(&shell);
        assert!(clean_tab.large_view().is_none());
        assert_eq!(clean_tab.engine().text(), "line\n");
        assert!(!modes.has_prompt(clean_id));
        modes.poll_watchers(&shell);
        pump();
        let clean_tab = shell.tabs().tab(clean_id).expect("the same tab is kept");
        let view = clean_tab
            .large_view()
            .expect("the grown clean tab switches to the read-only viewer");
        assert!(!clean_tab.is_split());
        let visible_view = view.widget().upcast_ref::<gtk::Widget>();
        assert_eq!(clean_tab.page().first_child().as_ref(), Some(visible_view));
        assert_eq!(clean_tab.page().last_child().as_ref(), Some(visible_view));
        assert_eq!(view.viewer().file_len(), grown_len);
        assert_eq!(clean_tab.path().as_deref(), Some(clean.as_path()));
        assert!(
            clean_tab.engine().text().is_empty(),
            "the grown file is never loaded into the GTK buffer"
        );
        assert!(clean_tab.raw_baseline().is_none());
        assert!(!clean_tab.has_watcher());
        assert!(!modes.has_prompt(clean_id));
        assert!(shell.conflict_manager().pending(clean_id).is_none());
        assert!(shell.conflict_manager().baseline(clean_id).is_none());
        let status = shell.status_label().text();
        assert!(
            status.contains("read-only large-file viewer"),
            "clean growth status: {status}"
        );
        let after_rss = resident_kib();
        if before_rss > 0 && after_rss > 0 {
            assert!(
                after_rss.saturating_sub(before_rss) < grown_len / (2 * 1024),
                "switching a grown tab grew RSS by {} KiB for a {grown_len} byte file",
                after_rss.saturating_sub(before_rss)
            );
        }

        // Dirty tab: the file is replaced by a large one while edits are
        // unsaved.
        let dirty = scratch.path("dirty.log");
        fs::write(&dirty, b"base\n").unwrap();
        let tab = shell.open_path(&dirty).unwrap();
        pump();
        let id = tab.id();
        append_buffer_text(&tab, "local edit\n");
        assert!(tab.is_dirty());
        fs::copy(&big, &dirty).unwrap();
        modes.poll_watchers(&shell);
        pump();
        assert!(tab.large_view().is_none(), "unsaved text is never replaced");
        assert_eq!(tab.engine().text(), "base\nlocal edit\n");
        assert!(tab.is_dirty() && tab.engine().buffer().can_undo());
        assert_eq!(
            tab.raw_baseline().map(|bytes| bytes.len()),
            Some(5),
            "the save baseline still describes the version the buffer came from"
        );
        assert!(modes.has_prompt(id));
        let dialog = modes.prompt_dialog(id).expect("conflict dialog");
        assert!(
            dialog.detail_text().contains("large-file viewer limit"),
            "dialog detail: {}",
            dialog.detail_text()
        );
        assert!(dialog.reload_button().is_sensitive());
        assert!(dialog.external_text().is_empty(), "disk text is not loaded");
        {
            let manager = shell.conflict_manager();
            let conflict = manager.pending(id).expect("conflict retained");
            assert!(conflict.disk_too_large());
            assert_eq!(conflict.local, "base\nlocal edit\n");
            assert_eq!(manager.oversized_disk(id).unwrap().len, big_len);
        }
        assert!(shell
            .status_label()
            .text()
            .contains("grew past the large-file viewer limit"));

        // Reopening with another codec must also refuse the oversized version.
        window
            .activate_action("win.reopen-with-encoding", Some(&"utf-8".to_variant()))
            .unwrap();
        assert!(shell
            .status_label()
            .text()
            .contains("large-file viewer limit"));
        assert_eq!(tab.engine().text(), "base\nlocal edit\n");

        // Further growth on later ticks does not re-read or re-prompt.
        append_file(&dirty, &big);
        modes.poll_watchers(&shell);
        pump();
        assert_eq!(
            shell.conflict_manager().oversized_disk(id).unwrap().len,
            big_len,
            "reported once while the file stays above the threshold"
        );

        // A plain Save must not overwrite (or read) the unread large file.
        let on_disk = fs::metadata(&dirty).unwrap().len();
        assert!(!shell.save_tab(&tab, None));
        assert!(shell
            .status_label()
            .text()
            .contains("above the large-file viewer limit"));
        assert_eq!(fs::metadata(&dirty).unwrap().len(), on_disk);

        // Keep Local keeps the text without acknowledging (reading) the disk
        // version; Save stays blocked, Save As elsewhere still works.
        modes.resolve_conflict(id, ConflictChoice::KeepLocal);
        pump();
        assert!(!modes.has_prompt(id));
        assert!(shell.conflict_manager().pending(id).is_none());
        assert_eq!(tab.engine().text(), "base\nlocal edit\n");
        assert!(tab.is_dirty());
        assert_eq!(tab.raw_baseline().map(|bytes| bytes.len()), Some(5));
        assert!(!shell.save_tab(&tab, None));
        assert_eq!(fs::metadata(&dirty).unwrap().len(), on_disk);
        let elsewhere = scratch.path("kept-local.log");
        assert!(shell.save_tab(&tab, Some(&elsewhere)));
        assert_eq!(fs::read(&elsewhere).unwrap(), b"base\nlocal edit\n");
        assert_eq!(fs::metadata(&dirty).unwrap().len(), on_disk);
        window.destroy();

        // Shrinking back resumes ordinary comparison, and Reload on a
        // too-large conflict opens the viewer instead of reading the file.
        let (window, shell, _performance) = new_live_shell(PerformancePolicy {
            large_file_bytes: 4096,
            large_view_bytes: 4096,
            search_max_file_bytes: 1024 * 1024,
            window_bytes: 4096,
            ..PerformancePolicy::default()
        });
        let modes = shell.file_modes().expect("file-mode wiring installed");
        let rotated = scratch.path("rotated.log");
        fs::write(&rotated, b"first\n").unwrap();
        let tab = shell.open_path(&rotated).unwrap();
        pump();
        let id = tab.id();
        append_buffer_text(&tab, "mine\n");
        fs::copy(&big, &rotated).unwrap();
        modes.poll_watchers(&shell);
        pump();
        assert!(shell
            .conflict_manager()
            .pending(id)
            .unwrap()
            .disk_too_large());
        fs::write(&rotated, b"rotated small\n").unwrap();
        modes.poll_watchers(&shell);
        pump();
        {
            let manager = shell.conflict_manager();
            let conflict = manager.pending(id).expect("readable conflict");
            assert!(!conflict.disk_too_large());
            assert_eq!(conflict.disk.as_ref().unwrap().text, "rotated small\n");
            assert!(manager.oversized_disk(id).is_none());
        }
        assert!(modes
            .prompt_dialog(id)
            .unwrap()
            .reload_button()
            .is_sensitive());
        modes.resolve_conflict(id, ConflictChoice::ReloadDisk);
        pump();
        assert_eq!(tab.engine().text(), "rotated small\n");
        assert!(!tab.is_dirty());
        assert!(tab.large_view().is_none());

        append_buffer_text(&tab, "edited again\n");
        tab.split(SplitOrientation::Vertical).unwrap();
        pump();
        fs::copy(&big, &rotated).unwrap();
        modes.poll_watchers(&shell);
        pump();
        assert!(shell
            .conflict_manager()
            .pending(id)
            .unwrap()
            .disk_too_large());
        assert_eq!(tab.engine().text(), "rotated small\nedited again\n");
        modes.resolve_conflict(id, ConflictChoice::ReloadDisk);
        pump();
        let tab = shell.tabs().tab(id).expect("tab kept");
        let view = tab
            .large_view()
            .expect("Reload on a too-large conflict opens the read-only viewer");
        assert!(!tab.is_split());
        let visible_view = view.widget().upcast_ref::<gtk::Widget>();
        assert_eq!(tab.page().first_child().as_ref(), Some(visible_view));
        assert_eq!(tab.page().last_child().as_ref(), Some(visible_view));
        assert_eq!(view.viewer().file_len(), big_len);
        assert!(tab.engine().text().is_empty());
        assert!(!modes.has_prompt(id));
        assert!(shell.conflict_manager().pending(id).is_none());
        assert!(shell
            .status_label()
            .text()
            .contains("read-only large-file viewer"));

        // Ordinary small files still open editable after the switch.
        let small = scratch.path("small-after.txt");
        fs::write(&small, b"small\n").unwrap();
        let small_tab = shell.open_path(&small).unwrap();
        pump();
        assert!(small_tab.large_view().is_none());
        assert_eq!(small_tab.engine().text(), "small\n");
        assert!(small_tab.engine().view().is_editable());
        window.destroy();
    });
}

#[test]
fn t091_save_confirmation_keeps_dirty_text_if_the_file_changes_again() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("raced-save-confirmation");
        let path = scratch.path("note.txt");
        fs::write(&path, b"original\n").unwrap();
        let (window, shell, _performance) = new_live_shell(PerformancePolicy::default());
        let tab = shell.open_path(&path).unwrap();
        append_buffer_text(&tab, "saved edit\n");
        let intended = "original\nsaved edit\n";
        fs::write(&path, intended).unwrap();
        fs::write(&path, b"changed again\n").unwrap();
        assert!(!tab.commit_saved(
            &path,
            intended,
            tab.document_encoding().save_encoding(),
            tab.file_state().format(),
            intended.as_bytes(),
            true,
        ));
        assert_eq!(tab.engine().text(), intended);
        assert!(tab.is_dirty());
        assert_eq!(tab.raw_baseline().as_deref(), Some(&b"original\n"[..]));
        shell.file_modes().unwrap().poll_watchers(&shell);
        let manager = shell.conflict_manager();
        let conflict = manager.pending(tab.id()).unwrap();
        assert_eq!(conflict.local, intended);
        assert_eq!(conflict.disk.as_ref().unwrap().text, "changed again\n");
        assert_eq!(fs::read(&path).unwrap(), b"changed again\n");
        drop(manager);
        window.destroy();
    });
}

/// Regression (T091 fix-21): a small UTF-8 file whose decoded text contains
/// U+0000 (`head`, NUL, `tail`, newline: 10 bytes) used to reach an editable
/// GtkTextBuffer, where GTK rejects the insert and leaves the buffer empty;
/// Ctrl+S then overwrote the original with zero bytes. The editable sync path
/// rejects it with a clear status, preserves the active tab and leaves the
/// original bytes untouched across a real Save.
#[test]
fn t091_live_short_nul_file_rejected_save_preserves_original() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("short-nul-save");
        let fixture = scratch.path("short-nul.txt");
        let original = b"head\0tail\n";
        assert_eq!(original.len(), 10);
        fs::write(&fixture, original).unwrap();
        let active_path = scratch.path("active.txt");
        fs::write(&active_path, b"active content\n").unwrap();

        let (window, shell, _performance) = new_live_shell(PerformancePolicy::default());
        let active_tab = shell.open_path(&active_path).unwrap();
        pump();
        let active_id = active_tab.id();
        assert_eq!(active_tab.engine().text(), "active content\n");

        let result = shell.open_path(&fixture);
        assert!(
            result.is_err(),
            "a decoded U+0000 file must be rejected from the editable path"
        );
        pump();
        let status = shell.status_label().text();
        assert!(status.contains("Could not open"), "status: {status}");
        assert!(
            status.contains("NUL") || status.contains("U+0000"),
            "status must explain the NUL rejection: {status}"
        );
        assert_eq!(shell.tabs().len(), 1);
        assert_eq!(shell.current().map(|tab| tab.id()), Some(active_id));
        assert_eq!(shell.current().unwrap().engine().text(), "active content\n");
        assert_eq!(fs::read(&fixture).unwrap(), original);

        // Real Save action (Ctrl+S): even while the rejected file sits on
        // disk, saving the active tab cannot rewrite or truncate it.
        window.activate_action("win.save", None).unwrap();
        pump();
        assert_eq!(fs::read(&fixture).unwrap(), original);
        assert_eq!(shell.current().map(|tab| tab.id()), Some(active_id));
        assert_eq!(shell.current().unwrap().engine().text(), "active content\n");

        // Reopen with Encoding must reject decoded U+0000 too, preserving both
        // the current buffer and the file bytes.
        let reopen_path = scratch.path("reopen-nul.txt");
        fs::write(&reopen_path, b"original editable\n").unwrap();
        let reopen_tab = shell.open_path(&reopen_path).unwrap();
        pump();
        let reopen_id = reopen_tab.id();
        fs::write(&reopen_path, original).unwrap();
        window
            .activate_action("win.reopen-with-encoding", Some(&"utf-8".to_variant()))
            .unwrap();
        pump();
        assert!(shell.status_label().text().contains("NUL"));
        assert_eq!(shell.current().map(|tab| tab.id()), Some(reopen_id));
        assert_eq!(
            shell.current().unwrap().engine().text(),
            "original editable\n"
        );
        assert_eq!(fs::read(&reopen_path).unwrap(), original);
        assert_eq!(fs::read(&fixture).unwrap(), original);
        window.destroy();
    });
}

/// Regression (T091 fix-21): the asynchronous ordinary open path rejects a
/// decoded U+0000 file after the worker decodes it, removes only its own
/// placeholder and preserves the existing active tab and file bytes.
#[test]
fn t091_live_async_nul_open_rejected_without_destroying_tabs() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("async-nul");
        let fixture = scratch.path("large-nul.txt");
        let mut original = b"head\0tail\n".to_vec();
        original.resize(
            (rustpad_app::shell::SYNC_OPEN_MAX_BYTES as usize) + 64 * 1024,
            b'a',
        );
        fs::write(&fixture, &original).unwrap();
        let active_path = scratch.path("active.txt");
        fs::write(&active_path, b"keep active\n").unwrap();

        let policy = PerformancePolicy {
            async_open: rustpad_storage::async_open::AsyncOpenLimits {
                chunk_bytes: 4096,
                progress_step_bytes: 4096,
                progress_capacity: 64,
                ..rustpad_storage::async_open::AsyncOpenLimits::default()
            },
            ..PerformancePolicy::default()
        };
        let (window, shell, performance) = new_live_shell(policy);
        let active_tab = shell.open_path(&active_path).unwrap();
        pump();
        let active_id = active_tab.id();

        let target = shell.open_path_routed(&fixture, None).unwrap();
        let target_id = target.id();
        wait_until("async NUL open rejected", || {
            shell.tabs().tab(target_id).is_none()
                && shell.status_label().text().contains("NUL")
                && performance.async_open_service().stats().workers == 0
                && performance.async_open_service().stats().ready_results == 0
                && !performance.jobs_ui().is_active()
        });
        pump();
        assert_eq!(shell.tabs().len(), 1);
        assert_eq!(shell.current().map(|tab| tab.id()), Some(active_id));
        assert_eq!(shell.current().unwrap().engine().text(), "keep active\n");
        assert_eq!(fs::read(&fixture).unwrap(), original);
        assert!(shell.status_label().text().contains("U+0000"));
        window.destroy();
    });
}

/// Regression (T091 fix-21): watched external reloads and conflict dialogs
/// never load decoded U+0000 text into the editable buffer. A dirty tab keeps
/// its unsaved text and undo history, the disk copy is reported unreadable,
/// Reload is refused, and a subsequent Save cannot overwrite the original.
#[test]
fn t091_live_watched_nul_conflict_keeps_unsaved_text_and_original() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("watched-nul");
        let fixture = scratch.path("watched-nul.txt");
        let original_disk = b"head\0tail\n";
        fs::write(&fixture, b"base\n").unwrap();
        let (window, shell, _performance) = new_live_shell(PerformancePolicy::default());
        let tab = shell.open_path(&fixture).unwrap();
        pump();
        let id = tab.id();
        append_buffer_text(&tab, "unsaved local edit\n");
        assert_eq!(tab.engine().text(), "base\nunsaved local edit\n");
        assert!(tab.is_dirty());
        assert!(tab.engine().buffer().can_undo());

        fs::write(&fixture, original_disk).unwrap();
        let modes = shell.file_modes().expect("file modes installed");
        modes.poll_watchers(&shell);
        pump();

        assert_eq!(tab.engine().text(), "base\nunsaved local edit\n");
        assert!(tab.is_dirty());
        assert!(tab.engine().buffer().can_undo());
        assert!(
            modes.has_prompt(id),
            "the external NUL version is a conflict"
        );
        {
            let manager = shell.conflict_manager();
            let conflict = manager.pending(id).expect("conflict retained");
            assert_eq!(conflict.local, "base\nunsaved local edit\n");
            assert!(conflict.disk.is_none(), "NUL disk text was not loaded");
            assert!(
                conflict
                    .disk_error
                    .as_deref()
                    .is_some_and(|message| message.contains("NUL")),
                "conflict error: {:?}",
                conflict.disk_error
            );
        }
        let dialog = modes.prompt_dialog(id).expect("conflict dialog");
        assert!(dialog.external_text().is_empty());
        assert!(
            dialog.detail_text().contains("NUL") || dialog.detail_text().contains("U+0000"),
            "dialog detail: {}",
            dialog.detail_text()
        );
        assert!(!dialog.reload_button().is_sensitive());
        assert_eq!(fs::read(&fixture).unwrap(), original_disk);

        // Even if Reload is invoked directly, the buffer and disk stay intact.
        shell.resolve_conflict(id, ConflictChoice::ReloadDisk);
        pump();
        assert_eq!(tab.engine().text(), "base\nunsaved local edit\n");
        assert_eq!(fs::read(&fixture).unwrap(), original_disk);

        // While the conflict is pending, a plain Save cannot replace the
        // changed NUL file behind the old baseline.
        shell.save_current();
        pump();
        assert_eq!(fs::read(&fixture).unwrap(), original_disk);
        assert_eq!(tab.engine().text(), "base\nunsaved local edit\n");

        // Keep Local keeps the unsaved text; the next deliberate Save is then
        // allowed to replace the acknowledged disk version.
        shell.resolve_conflict(id, ConflictChoice::KeepLocal);
        pump();
        assert!(!modes.has_prompt(id));
        assert_eq!(tab.engine().text(), "base\nunsaved local edit\n");
        assert!(tab.is_dirty());
        assert_eq!(fs::read(&fixture).unwrap(), original_disk);

        // A clean tab also refuses the automatic reload and keeps its buffer
        // instead of loading decoded NUL text.
        let clean_path = scratch.path("clean-watch.txt");
        fs::write(&clean_path, b"clean base\n").unwrap();
        let clean_tab = shell.open_path(&clean_path).unwrap();
        pump();
        let clean_id = clean_tab.id();
        fs::write(&clean_path, original_disk).unwrap();
        modes.poll_watchers(&shell);
        pump();
        assert_eq!(clean_tab.engine().text(), "clean base\n");
        assert!(modes.has_prompt(clean_id));
        assert!(shell
            .conflict_manager()
            .pending(clean_id)
            .is_some_and(|conflict| conflict.disk.is_none()));
        assert_eq!(fs::read(&clean_path).unwrap(), original_disk);
        window.destroy();
    });
}

/// Regression (T091 fix-21): U+0000 is checked in decoded text, not raw
/// bytes. UTF-16LE data with zero bytes for ASCII characters remains editable,
/// while an actual decoded NUL code point is rejected.
#[test]
fn t091_live_utf16_zero_bytes_are_not_decoded_nul() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("utf16-nul");
        let text = "head tail\n";
        let utf16_path = scratch.path("ascii-utf16le.txt");
        let utf16_bytes = rustpad_storage::codec::Encoding::Utf16LeBom
            .encode_checked(text)
            .unwrap();
        assert!(utf16_bytes.contains(&0u8));
        fs::write(&utf16_path, &utf16_bytes).unwrap();

        let nul_path = scratch.path("nul-utf16le.txt");
        let nul_text = "head\0tail\n";
        let nul_bytes = rustpad_storage::codec::Encoding::Utf16LeBom
            .encode_checked(nul_text)
            .unwrap();
        fs::write(&nul_path, &nul_bytes).unwrap();

        let (window, shell, _performance) = new_live_shell(PerformancePolicy::default());
        let tab = shell.open_path(&utf16_path).unwrap();
        pump();
        assert_eq!(tab.engine().text(), text);
        assert!(tab.engine().view().is_editable());

        let rejected = shell.open_path(&nul_path);
        assert!(rejected.is_err(), "a decoded U+0000 code point is rejected");
        pump();
        assert!(shell.status_label().text().contains("NUL"));
        assert_eq!(shell.current().map(|tab| tab.id()), Some(tab.id()));
        assert_eq!(tab.engine().text(), text);
        assert_eq!(fs::read(&nul_path).unwrap(), nul_bytes);
        window.destroy();
    });
}
