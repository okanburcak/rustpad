//! RustPad v0.3 release acceptance tests (T051).
//!
//! Each test drives the real GTK shell, its registered shortcuts, the Find
//! dialog, the results panel, the confirmation windows, and real storage in a
//! temporary folder. All GTK work runs on the shared GTK thread.

use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::prelude::*;
use rustpad_app::find_dialog::{Field, FindAction, Key, Mods, ScopeKind};
use rustpad_app::shell::{MenuSlot, Shell};
use rustpad_app::wiring::core::install_wiring;
use rustpad_app::wiring::search::{
    FileWriteReport, FileWriteStatus, SEARCH_BOOKMARK_LINES, SEARCH_CLEAR_MARKS, SEARCH_MARK_ALL,
};
use rustpad_editor::{gtk_thread, EditorEngine};
use rustpad_search::replace_files::{restore_all, BackupManifest, RestoreStatus};
use rustpad_search::SearchTarget;
use rustpad_storage::Encoding;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t051-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }

    fn write(&self, relative: &str, bytes: impl AsRef<[u8]>) -> PathBuf {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, bytes).unwrap();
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
    for _ in 0..5 {
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let context = glib::MainContext::default();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Activate the shell shortcut registered for `accel`, as a key press would.
fn press(shell: &Shell, accel: &str) -> bool {
    let wanted = gtk::ShortcutTrigger::parse_string(accel)
        .unwrap_or_else(|| panic!("bad accel {accel}"))
        .to_str();
    let controller = shell.shortcuts();
    let shortcut = (0..controller.n_items())
        .filter_map(|i| controller.item(i)?.downcast::<gtk::Shortcut>().ok())
        .find(|s| s.trigger().is_some_and(|t| t.to_str() == wanted))
        .unwrap_or_else(|| panic!("no shortcut for {accel}"));
    shortcut
        .action()
        .unwrap()
        .activate(gtk::ShortcutActionFlags::empty(), shell.window(), None)
}

fn new_shell() -> (gtk::Window, std::rc::Rc<Shell>) {
    let window = gtk::Window::new();
    let shell = Shell::new(&window);
    install_wiring(&shell);
    shell.present();
    pump();
    (window, shell)
}

fn dialog_status(search: &rustpad_app::wiring::search::SearchWiring) -> String {
    search.dialog().status_label().text().to_string()
}

fn report_for<'a>(reports: &'a [FileWriteReport], path: &Path) -> &'a FileWriteReport {
    reports
        .iter()
        .find(|report| report.path.as_path() == path)
        .unwrap_or_else(|| panic!("no report for {}", path.display()))
}

fn tagged_ranges(buffer: &gtk::TextBuffer, tag: &gtk::TextTag, text: &str) -> Vec<Range<usize>> {
    let char_to_byte = |char_index: usize| {
        text.char_indices()
            .map(|(byte, _)| byte)
            .chain(std::iter::once(text.len()))
            .nth(char_index)
            .unwrap_or(text.len())
    };
    let mut ranges = Vec::new();
    let mut current: Option<Range<usize>> = None;
    for (index, _) in text.char_indices().enumerate() {
        let marked = buffer.iter_at_offset(index as i32).has_tag(tag);
        match (&mut current, marked) {
            (Some(range), true) => range.end = char_to_byte(index + 1),
            (Some(range), false) => {
                ranges.push(range.clone());
                current = None;
            }
            (None, true) => {
                current = Some(char_to_byte(index)..char_to_byte(index + 1));
            }
            (None, false) => {}
        }
    }
    if let Some(range) = current {
        ranges.push(range);
    }
    ranges
}

// ---------------------------------------------------------------------------
// T051: selection scope, literal navigation and regex replace
// ---------------------------------------------------------------------------

#[test]
fn t051_live_selection_and_regex() {
    gtk_thread::run(|| {
        let (window, shell) = new_shell();
        let search = shell.search().expect("search wiring installed");
        let tab = shell.current().unwrap();
        let engine = tab.engine();
        let text = "id a@b\nx@y one\nc@d two\nlast e@f\n";
        engine.load(text);
        let start = text.find("x@y").unwrap();
        let end = text.find("last").unwrap();
        engine.select(start..end).unwrap();

        assert!(press(&shell, "<Control>f"));
        pump();
        let dialog = search.dialog().clone();
        assert!(dialog.widget().is_visible());
        assert_eq!(dialog.focused_field(), Field::Query);
        assert_eq!(
            dialog.model().scope_kind(),
            ScopeKind::Selection,
            "a multi-line selection becomes the scope"
        );
        dialog.query_entry().set_text("@");

        let first_at = start + 1;
        let second_at = text.find("c@d").unwrap() + 1;
        assert!(press(&shell, "F3"));
        assert_eq!(engine.selection(), Some(first_at..first_at + 1));
        assert!(press(&shell, "F3"));
        assert_eq!(engine.selection(), Some(second_at..second_at + 1));
        assert!(press(&shell, "F3"));
        assert_eq!(
            engine.selection(),
            Some(first_at..first_at + 1),
            "wraps inside the selection, never to a@b or e@f"
        );
        assert!(press(&shell, "<Shift>F3"));
        assert_eq!(engine.selection(), Some(second_at..second_at + 1));
        assert_eq!(dialog_status(&search), "Match 2 of 2");

        // Ctrl+H keeps the selection scope and applies one regex Replace All.
        assert!(press(&shell, "<Control>h"));
        pump();
        assert_eq!(dialog.focused_field(), Field::Replacement);
        assert_eq!(dialog.model().scope_kind(), ScopeKind::Selection);
        dialog.regex_check().set_active(true);
        dialog.query_entry().set_text(r"(\w)@(\w)");
        dialog.replace_entry().set_text("$2-$1");
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        assert_eq!(engine.text(), "id a@b\ny-x one\nd-c two\nlast e@f\n");
        assert_eq!(dialog_status(&search), "Replaced 2 occurrences");
        assert_eq!(engine.selection(), Some(start..end), "scope stays selected");

        // An invalid replacement edits nothing and marks the field.
        dialog.replace_entry().set_text("$9");
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        assert!(dialog.replace_entry().has_css_class("error"));
        assert_eq!(engine.text(), "id a@b\ny-x one\nd-c two\nlast e@f\n");

        // An invalid regex is reported without editing and without changing
        // the remembered valid query when the field is corrected.
        dialog.query_entry().set_text(r"(\w");
        dialog.action_button(FindAction::FindAll).emit_clicked();
        assert!(dialog.query_entry().has_css_class("error"));
        assert!(dialog_status(&search).starts_with("Invalid regular expression"));
        dialog.query_entry().set_text(r"(\w)@(\w)");
        dialog.replace_entry().set_text("$2-$1");
        assert!(!dialog.query_entry().has_css_class("error"));

        // Escape returns focus and the selection scope to the editor.
        dialog.query_entry().grab_focus();
        pump();
        assert!(dialog.press(Key::Escape, Mods::NONE));
        pump();
        assert!(!dialog.widget().is_visible());
        assert!(engine.view().is_focus());
        assert_eq!(engine.selection(), Some(start..end));

        // The whole Replace All is one undo step.
        window.activate_action("win.undo", None).unwrap();
        assert_eq!(engine.text(), text);
        window.destroy();
    });
}

// ---------------------------------------------------------------------------
// T051: open-tab snapshots include modified buffers and detect staleness
// ---------------------------------------------------------------------------

#[test]
fn t051_live_open_tab_snapshots() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("open-tabs");
        let notes = scratch.write("notes.txt", "disk only\n");
        let other = scratch.write("sub/other.txt", "other needle\n");
        let (window, shell) = new_shell();
        let search = shell.search().expect("search wiring installed");

        let saved = shell.open_path(&notes).unwrap();
        {
            let buffer = saved.engine().buffer();
            buffer.begin_user_action();
            buffer.insert(&mut buffer.end_iter(), "modified needle\n");
            buffer.end_user_action();
        }
        assert!(saved.is_dirty());
        assert_eq!(fs::read_to_string(&notes).unwrap(), "disk only\n");

        shell.registry().dispatch("new-tab");
        pump();
        let second = shell.current().unwrap();
        second.engine().load("unnamed needle needle");

        let third = shell.open_path(&other).unwrap();
        assert_eq!(third.engine().text(), "other needle\n");

        assert!(press(&shell, "<Control>f"));
        pump();
        let dialog = search.dialog().clone();
        dialog.query_entry().set_text("needle");
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::OpenTabs.index() as u32);
        dialog.action_button(FindAction::FindAll).emit_clicked();
        wait_until("open-tab results", || dialog_status(&search) == "4 matches");
        let panel = search.panel().clone();
        assert!(panel.widget().is_visible());
        assert_eq!(panel.group_titles().len(), 3);

        // The modified saved tab was searched from its buffer, not from disk.
        let saved_version = saved.engine().version();
        let rows = panel.with_model(|model| {
            model
                .rows()
                .iter()
                .filter(|row| row.hit.target == SearchTarget::Document(saved_version))
                .map(|row| (row.id, row.hit.clone()))
                .collect::<Vec<_>>()
        });
        assert_eq!(rows.len(), 1);
        assert_eq!(
            &saved.engine().text()[rows[0].1.range.clone()],
            "needle",
            "the unsaved buffer text is the searched snapshot"
        );
        assert_eq!(rows[0].1.line, 2);

        // Activating the hit switches to that document and selects the range.
        panel.activate(rows[0].0).unwrap();
        pump();
        assert_eq!(shell.current().unwrap().id(), saved.id());
        assert_eq!(saved.engine().selection(), Some(rows[0].1.range.clone()));

        // Editing the tab after the search makes the row stale: never reveal.
        saved.engine().load("changed content needle");
        assert!(panel.activate(rows[0].0).is_err());
        assert!(panel.row_is_marked_stale(rows[0].0));
        pump();
        assert_eq!(
            shell.current().unwrap().id(),
            saved.id(),
            "stale result does not redirect to another tab"
        );

        // A search in document scope still works after the panel search.
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::Document.index() as u32);
        dialog.query_entry().set_text("needle");
        dialog.action_button(FindAction::FindAll).emit_clicked();
        wait_until("document results", || dialog_status(&search) == "1 match");
        assert_eq!(panel.group_titles().len(), 1);
        window.destroy();
    });
}

// ---------------------------------------------------------------------------
// T051: open-tab Replace All goes through the T044 preview/approval model
// ---------------------------------------------------------------------------

#[test]
fn t051_live_open_tab_replacement_preview() {
    gtk_thread::run(|| {
        let (window, shell) = new_shell();
        let search = shell.search().expect("search wiring installed");

        let first = shell.current().unwrap();
        first.engine().load("needle one needle");
        shell.registry().dispatch("new-tab");
        pump();
        let second = shell.current().unwrap();
        second.engine().load("needle two");
        shell.registry().dispatch("new-tab");
        pump();
        let third = shell.current().unwrap();
        third.engine().load("needle three needle");

        assert!(press(&shell, "<Control>h"));
        pump();
        let dialog = search.dialog().clone();
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::OpenTabs.index() as u32);
        dialog.query_entry().set_text("needle");
        dialog.replace_entry().set_text("pin");
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        wait_until("open-tab replacement preview", || {
            search.tabs_confirmation().is_some()
        });
        let confirmation = search.tabs_confirmation().unwrap();
        assert_eq!(confirmation.preview().tabs.len(), 3);
        assert_eq!(confirmation.preview().total_edits(), 5);
        assert!(confirmation.checkbox(third.id()).is_some());

        // Cancelling changes no buffer.
        confirmation.cancel_button().emit_clicked();
        pump();
        assert!(search.tabs_confirmation().is_none());
        assert_eq!(first.engine().text(), "needle one needle");
        assert_eq!(second.engine().text(), "needle two");
        assert_eq!(third.engine().text(), "needle three needle");
        assert_eq!(dialog_status(&search), "Search cancelled");

        // Approve only first and second tabs.
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        wait_until("open-tab replacement preview", || {
            search.tabs_confirmation().is_some()
        });
        let confirmation = search.tabs_confirmation().unwrap();
        confirmation.checkbox(third.id()).unwrap().set_active(false);
        assert_eq!(
            confirmation.selected_documents(),
            vec![first.id(), second.id()]
        );
        confirmation.confirm_button().emit_clicked();
        pump();
        assert_eq!(first.engine().text(), "pin one pin");
        assert_eq!(second.engine().text(), "pin two");
        assert_eq!(
            third.engine().text(),
            "needle three needle",
            "unselected tab is untouched"
        );
        assert_eq!(dialog_status(&search), "Replaced 3 occurrences");

        // Each modified tab undoes independently with one native undo step.
        shell.show_tab(&first);
        pump();
        window.activate_action("win.undo", None).unwrap();
        pump();
        assert_eq!(first.engine().text(), "needle one needle");
        assert_eq!(second.engine().text(), "pin two");
        assert_eq!(third.engine().text(), "needle three needle");

        shell.show_tab(&second);
        pump();
        window.activate_action("win.undo", None).unwrap();
        pump();
        assert_eq!(second.engine().text(), "needle two");
        assert_eq!(third.engine().text(), "needle three needle");
        window.destroy();
    });
}

// ---------------------------------------------------------------------------
// T051: Find in Files over nested folders, skips and error reporting
// ---------------------------------------------------------------------------

#[test]
fn t051_live_find_in_files() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("find-files");
        let root = scratch.path("project");
        scratch.write("project/a.txt", "needle one\n");
        let b = scratch.write("project/nested/b.txt", "two needle\nneedle again\n");
        scratch.write("project/nested/deeper/c.txt", "nothing here\n");
        scratch.write("project/bin.dat", b"needle\0binary");

        let (window, shell) = new_shell();
        let search = shell.search().expect("search wiring installed");
        assert!(press(&shell, "<Control><Shift>f"));
        pump();
        let dialog = search.dialog().clone();
        assert_eq!(dialog.model().scope_kind(), ScopeKind::Folder);
        dialog.folder_entry().set_text(&root.display().to_string());
        dialog.query_entry().set_text("needle");
        dialog.action_button(FindAction::FindAll).emit_clicked();
        wait_until("folder results", || dialog_status(&search) == "3 matches");
        let panel = search.panel().clone();
        assert!(panel.widget().is_visible());
        assert_eq!(panel.group_titles().len(), 2);
        assert!(
            shell
                .status_label()
                .text()
                .contains("could not be searched"),
            "skipped binary file is reported: {}",
            shell.status_label().text()
        );

        // Jump into the nested file and select the exact range.
        let row = panel.with_model(|model| {
            model
                .rows()
                .iter()
                .find(|row| row.hit.target == SearchTarget::File(b.clone()))
                .unwrap()
                .id
        });
        panel.activate(row).unwrap();
        pump();
        let tab = shell.current().unwrap();
        assert_eq!(tab.path().as_deref(), Some(b.as_path()));
        let range = tab.engine().selection().expect("hit selected");
        assert_eq!(&tab.engine().text()[range], "needle");

        // Invalid regex is reported on the query field and edits nothing.
        dialog.regex_check().set_active(true);
        dialog.query_entry().set_text("(needle");
        dialog.action_button(FindAction::FindAll).emit_clicked();
        wait_until("invalid regex status", || {
            dialog_status(&search).starts_with("Invalid regular expression")
        });
        assert!(dialog.query_entry().has_css_class("error"));
        assert!(dialog.status_label().has_css_class("error"));

        // A missing folder scope is reported as unavailable.
        dialog.regex_check().set_active(false);
        dialog.query_entry().set_text("needle");
        dialog
            .folder_entry()
            .set_text("/definitely/not/here/rustpad-t051");
        dialog.action_button(FindAction::FindAll).emit_clicked();
        pump();
        assert!(dialog.status_label().has_css_class("error"));
        assert_eq!(dialog_status(&search), "The folder scope is not available");
        window.destroy();
    });
}

// ---------------------------------------------------------------------------
// T051: folder Regex preview, cancel, chosen files, stale skips and backups
// ---------------------------------------------------------------------------

#[test]
fn t051_live_folder_replace_safety() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("folder-replace");
        let root = scratch.path("project");
        let a = scratch.write("project/a.txt", b"old 1\r\nold 2\r\n");
        let b = scratch.write("project/nested/b.txt", Encoding::Utf8Bom.encode("old 3\n"));
        let c = scratch.write("project/c.txt", b"old 4\n");
        let changed = scratch.write("project/changed.txt", b"old 5\n");
        let tab_file = scratch.write("project/tab.txt", b"old 6\n");
        let revision_file = scratch.write("project/revision.txt", b"old 7\n");
        let backup_root = scratch.path("state-backups");

        let (window, shell) = new_shell();
        let search = shell.search().expect("search wiring installed");
        search.set_backup_root(backup_root.clone());
        let tab = shell.open_path(&tab_file).unwrap();
        let revision_tab = shell.open_path(&revision_file).unwrap();
        assert!(!tab.is_dirty());
        assert!(!revision_tab.is_dirty());

        assert!(press(&shell, "<Control><Shift>f"));
        pump();
        let dialog = search.dialog().clone();
        dialog.folder_entry().set_text(&root.display().to_string());
        dialog.regex_check().set_active(true);
        dialog.query_entry().set_text(r"old (\d+)");
        dialog.replace_entry().set_text("new $1");
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        wait_until("folder replacement preview", || {
            search.confirmation().is_some()
        });
        let confirmation = search.confirmation().unwrap();
        assert_eq!(confirmation.paths().len(), 6);
        let preview = confirmation.preview();
        let preview_a = preview
            .files()
            .iter()
            .find(|file| file.path() == a.as_path())
            .expect("a.txt in preview");
        assert_eq!(preview_a.edits().len(), 2);
        assert_eq!(preview_a.edits()[0].replacement, "new 1");
        assert_eq!(preview_a.edits()[1].replacement, "new 2");

        // Cancel the preview: no file, backup, or report is created.
        confirmation.cancel_button().emit_clicked();
        pump();
        assert!(search.confirmation().is_none());
        assert_eq!(fs::read(&a).unwrap(), b"old 1\r\nold 2\r\n");
        assert_eq!(fs::read(&b).unwrap(), Encoding::Utf8Bom.encode("old 3\n"));
        assert!(search.last_write_reports().is_empty());
        assert!(!backup_root.exists());
        assert_eq!(dialog_status(&search), "Search cancelled");

        // Run the preview again, deselect c.txt, and make two selected targets
        // stale (one on disk, one in a live dirty tab).
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        wait_until("folder replacement preview", || {
            search.confirmation().is_some()
        });
        let confirmation = search.confirmation().unwrap();
        confirmation.check(&c).unwrap().set_active(false);
        fs::write(&changed, b"old 5 edited\n").unwrap();
        {
            let buffer = tab.engine().buffer();
            buffer.begin_user_action();
            buffer.insert(&mut buffer.end_iter(), "draft");
            buffer.end_user_action();
        }
        assert!(tab.is_dirty());
        // A clean tab whose revision changed after the preview is stale even
        // though its disk bytes are untouched.
        revision_tab.engine().load("revision buffer changed\n");
        assert!(!revision_tab.is_dirty());
        confirmation.confirm_button().emit_clicked();
        pump();

        // Selected files: a, b, changed, tab, revision; c was deselected.
        assert_eq!(fs::read(&a).unwrap(), b"new 1\r\nnew 2\r\n");
        assert_eq!(fs::read(&b).unwrap(), Encoding::Utf8Bom.encode("new 3\n"));
        assert_eq!(fs::read(&c).unwrap(), b"old 4\n");
        assert_eq!(fs::read(&changed).unwrap(), b"old 5 edited\n");
        assert_eq!(fs::read(&revision_file).unwrap(), b"old 7\n");
        assert_eq!(tab.engine().text(), "old 6\ndraft");
        assert_eq!(revision_tab.engine().text(), "revision buffer changed\n");
        assert_eq!(
            dialog_status(&search),
            "Replaced 3 occurrences",
            "a.txt has two replacements, b.txt one; the stale files are skipped"
        );

        let reports = search.last_write_reports();
        assert_eq!(reports.len(), 5, "only selected files are reported");
        match &report_for(&reports, &a).status {
            FileWriteStatus::Written {
                replacements: 2,
                backup: Some(backup),
            } => {
                assert!(backup.starts_with(&backup_root));
                assert_eq!(fs::read(backup).unwrap(), b"old 1\r\nold 2\r\n");
            }
            other => panic!("a.txt status: {other:?}"),
        }
        match &report_for(&reports, &b).status {
            FileWriteStatus::Written {
                replacements: 1,
                backup: Some(backup),
            } => {
                assert_eq!(
                    fs::read(backup).unwrap(),
                    Encoding::Utf8Bom.encode("old 3\n")
                );
            }
            other => panic!("b.txt status: {other:?}"),
        }
        match &report_for(&reports, &changed).status {
            FileWriteStatus::Skipped(reason) => {
                assert!(reason.to_lowercase().contains("changed"), "{reason}");
            }
            other => panic!("changed.txt status: {other:?}"),
        }
        match &report_for(&reports, &tab_file).status {
            FileWriteStatus::Skipped(reason) => {
                assert!(reason.to_lowercase().contains("unsaved"), "{reason}");
            }
            other => panic!("tab.txt status: {other:?}"),
        }
        match &report_for(&reports, &revision_file).status {
            FileWriteStatus::Skipped(reason) => {
                assert!(reason.to_lowercase().contains("changed"), "{reason}");
            }
            other => panic!("revision.txt status: {other:?}"),
        }

        // Backup location is private, persistent and reported in the status.
        let backup_dir = search.last_backup_dir().expect("backup directory");
        assert!(backup_dir.starts_with(&backup_root));
        assert!(fs::read_dir(&backup_dir)
            .unwrap()
            .any(|entry| { entry.unwrap().file_name().to_string_lossy() == "manifest.tsv" }));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(backup_root.as_path()), 0o700);
            assert_eq!(mode(backup_dir.as_path()), 0o700);
        }
        let shell_status = shell.status_label().text().to_string();
        assert!(
            shell_status.contains("Replaced 3 occurrence(s) in 2 file(s)"),
            "{shell_status}"
        );
        assert!(
            shell_status.contains(&backup_dir.display().to_string()),
            "backup location reported: {shell_status}"
        );
        assert!(shell_status.contains(&changed.display().to_string()));
        assert!(shell_status.contains(&tab_file.display().to_string()));
        assert!(shell_status.contains(&revision_file.display().to_string()));

        // Recovery: the manifest lists both replaced files and restores the
        // exact original bytes (including CRLF and BOM).
        let manifest = BackupManifest::load(&backup_dir).unwrap();
        assert_eq!(manifest.entries.len(), 2);
        let restored = restore_all(&manifest, false);
        assert_eq!(restored.len(), 2);
        assert!(restored
            .iter()
            .all(|outcome| outcome.status == RestoreStatus::Restored));
        assert_eq!(fs::read(&a).unwrap(), b"old 1\r\nold 2\r\n");
        assert_eq!(fs::read(&b).unwrap(), Encoding::Utf8Bom.encode("old 3\n"));
        assert_eq!(fs::read(&c).unwrap(), b"old 4\n");
        assert_eq!(fs::read(&changed).unwrap(), b"old 5 edited\n");
        assert_eq!(fs::read(&revision_file).unwrap(), b"old 7\n");
        assert_eq!(tab.engine().text(), "old 6\ndraft");
        assert_eq!(revision_tab.engine().text(), "revision buffer changed\n");
        window.destroy();
    });
}

// ---------------------------------------------------------------------------
// T051: single-match F3/Shift+F3 wraps and search marks are wired in the shell
// ---------------------------------------------------------------------------

#[test]
fn t051_live_single_match_wraparound() {
    gtk_thread::run(|| {
        let (window, shell) = new_shell();
        let search = shell.search().expect("search wiring installed");
        let tab = shell.current().unwrap();
        let engine = tab.engine();
        engine.load("x needle y");

        assert!(press(&shell, "<Control>f"));
        pump();
        let dialog = search.dialog().clone();
        dialog.query_entry().set_text("needle");

        assert!(press(&shell, "F3"));
        assert_eq!(engine.selection(), Some(2..8));
        assert_eq!(dialog_status(&search), "Match 1 of 1");
        assert!(press(&shell, "F3"));
        assert_eq!(engine.selection(), Some(2..8));
        assert_eq!(dialog_status(&search), "Match 1 of 1");
        assert!(press(&shell, "<Shift>F3"));
        assert_eq!(engine.selection(), Some(2..8));
        assert_eq!(dialog_status(&search), "Match 1 of 1");

        // F3 from the editor after closing the dialog also wraps.
        dialog.query_entry().grab_focus();
        assert!(dialog.press(Key::Escape, Mods::NONE));
        pump();
        assert!(press(&shell, "F3"));
        pump();
        assert_eq!(engine.selection(), Some(2..8));
        assert_eq!(shell.status_label().text().as_str(), "Match 1 of 1");

        // A single zero-width regex match wraps to itself in both directions.
        engine.load("abc");
        dialog.update(|model| model.set_regex(true));
        dialog.query_entry().set_text("^");
        assert!(press(&shell, "F3"));
        assert_eq!(dialog_status(&search), "Match 1 of 1");
        assert!(press(&shell, "F3"));
        assert_eq!(dialog_status(&search), "Match 1 of 1");
        assert!(press(&shell, "<Shift>F3"));
        assert_eq!(dialog_status(&search), "Match 1 of 1");
        window.destroy();
    });
}

#[test]
fn t051_live_search_marks_actions() {
    gtk_thread::run(|| {
        let (window, shell) = new_shell();
        let search = shell.search().expect("search wiring installed");
        let tab = shell.current().unwrap();
        let engine = tab.engine();
        let text = "needle one\nnone\nneedle needle\n";
        engine.load(text);

        for action in [SEARCH_MARK_ALL, SEARCH_BOOKMARK_LINES, SEARCH_CLEAR_MARKS] {
            let spec = shell
                .registry()
                .spec(action)
                .unwrap_or_else(|| panic!("missing {action}"));
            assert_eq!(spec.menu, MenuSlot::Edit);
            assert!(shell.actions().lookup_action(action).is_some(), "{action}");
            assert!(shell.registry().has_handler(action), "{action}");
        }

        assert!(press(&shell, "<Control>f"));
        pump();
        let dialog = search.dialog().clone();
        dialog.query_entry().set_text("needle");
        dialog.action_button(FindAction::FindAll).emit_clicked();
        assert_eq!(dialog_status(&search), "3 matches");

        let marks = tab.search_marks().expect("per-tab search marks");
        assert_eq!(marks.match_count(), 3);
        let buffer: gtk::TextBuffer = engine.buffer().clone().upcast();
        assert_eq!(
            tagged_ranges(&buffer, marks.match_tag(), text),
            vec![0..6, 16..22, 23..29]
        );

        window
            .activate_action("win.search-bookmark-lines", None)
            .unwrap();
        assert_eq!(marks.search_bookmark_lines(), vec![0, 2]);
        window.activate_action("win.search-mark-all", None).unwrap();
        assert_eq!(
            tagged_ranges(&buffer, marks.match_tag(), text),
            vec![0..6, 16..22, 23..29]
        );

        // Buffer edits refresh overlays and shift search-created bookmarks.
        buffer.begin_user_action();
        buffer.insert(&mut buffer.start_iter(), "new\n");
        buffer.end_user_action();
        let edited = engine.text();
        assert_eq!(marks.search_bookmark_lines(), vec![1, 3]);
        assert_eq!(
            tagged_ranges(&buffer, marks.match_tag(), &edited),
            vec![4..10, 20..26, 27..33]
        );

        // Changing the query refreshes the overlays; leaving document scope
        // clears them; returning to document scope recomputes them.
        dialog.query_entry().set_text("none");
        assert_eq!(
            tagged_ranges(&buffer, marks.match_tag(), &edited),
            vec![15..19]
        );
        dialog.query_entry().set_text("needle");
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::OpenTabs.index() as u32);
        assert!(tagged_ranges(&buffer, marks.match_tag(), &edited).is_empty());
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::Document.index() as u32);
        assert_eq!(marks.match_count(), 3);

        // Clear Search Marks removes both overlays and search bookmarks.
        window
            .activate_action("win.search-clear-marks", None)
            .unwrap();
        assert!(marks.search_bookmark_lines().is_empty());
        assert_eq!(marks.match_count(), 0);
        assert!(tagged_ranges(&buffer, marks.match_tag(), &edited).is_empty());
        assert_eq!(engine.text(), edited, "search marks never edit text");
        window.destroy();
    });
}

/// Retain the earlier release test name as an alias for the same coverage.
#[test]
fn t051_live_search_marks() {
    t051_live_search_marks_actions();
}

/// Selection-scoped Find All, Mark All and Bookmark Matching Lines highlight
/// and bookmark only matches inside the anchored selection, also after edits.
#[test]
fn t051_live_selection_scoped_search_marks() {
    gtk_thread::run(|| {
        let (window, shell) = new_shell();
        let search = shell.search().expect("search wiring installed");
        let tab = shell.current().unwrap();
        let engine = tab.engine();
        let text = "tok one\ntok two\ntok three\n";
        engine.load(text);
        let manual = rustpad_app::wiring::editing::live_bookmarks_for(engine)
            .expect("manual bookmark controller");
        assert!(manual.toggle(0));

        // Select only the middle line and choose the Selection scope.
        let middle = text.find("tok two").unwrap();
        engine.select(middle..middle + "tok two".len()).unwrap();
        assert!(press(&shell, "<Control>f"));
        pump();
        let dialog = search.dialog().clone();
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::Selection.index() as u32);
        assert_eq!(dialog.model().scope_kind(), ScopeKind::Selection);
        dialog.query_entry().set_text("tok");
        dialog.action_button(FindAction::FindAll).emit_clicked();

        let marks = tab.search_marks().expect("per-tab search marks");
        let buffer: gtk::TextBuffer = engine.buffer().clone().upcast();
        assert_eq!(marks.matches(), vec![middle..middle + 3]);
        assert_eq!(
            tagged_ranges(&buffer, marks.match_tag(), text),
            vec![middle..middle + 3],
            "lines 0 and 2 are outside the selection and never highlighted"
        );

        assert!(shell.registry().dispatch(SEARCH_MARK_ALL));
        assert_eq!(
            tagged_ranges(&buffer, marks.match_tag(), text),
            vec![middle..middle + 3]
        );
        window
            .activate_action("win.search-bookmark-lines", None)
            .unwrap();
        assert_eq!(marks.search_bookmark_lines(), vec![1]);
        assert!(!marks.has_search_bookmark(0));
        assert!(!marks.has_search_bookmark(2));
        assert_eq!(
            manual.controller().bookmarks().all(),
            vec![0],
            "the manual bookmark stays separate"
        );

        // An edit before the selection moves the anchored scope with it.
        buffer.begin_user_action();
        buffer.insert(&mut buffer.start_iter(), "tok ");
        buffer.end_user_action();
        let edited = engine.text();
        let shifted = middle + 4;
        assert_eq!(marks.matches(), vec![shifted..shifted + 3]);
        assert_eq!(
            tagged_ranges(&buffer, marks.match_tag(), &edited),
            vec![shifted..shifted + 3]
        );
        assert!(shell.registry().dispatch(SEARCH_BOOKMARK_LINES));
        assert_eq!(marks.search_bookmark_lines(), vec![1]);
        assert_eq!(manual.controller().bookmarks().all(), vec![0]);

        // Document scope still highlights every match.
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::Document.index() as u32);
        assert_eq!(marks.match_count(), 4);
        assert!(shell.registry().dispatch(SEARCH_CLEAR_MARKS));
        assert!(marks.search_bookmark_lines().is_empty());
        assert_eq!(manual.controller().bookmarks().all(), vec![0]);
        assert_eq!(engine.text(), edited, "search marks never edit text");
        window.destroy();
    });
}
