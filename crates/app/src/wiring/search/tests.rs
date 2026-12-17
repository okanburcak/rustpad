//! T049 acceptance: drive the real shell, shortcuts, dialog, results panel
//! and confirmation window.

use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::prelude::*;
use rustpad_search::SearchTarget;

use super::*;
use crate::find_dialog::{Key, Mods};
use crate::ports::gtk_thread;
use crate::replace_preview::{ExclusionReason, TargetFingerprint};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t049-ui-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, text).unwrap();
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

fn new_shell() -> (gtk::Window, Rc<Shell>, Rc<SearchWiring>) {
    let window = gtk::Window::new();
    let shell = Shell::new(&window);
    crate::wiring::core::install_wiring(&shell);
    shell.present();
    pump();
    let search = shell.search().expect("install_wiring installs search");
    (window, shell, search)
}

fn status(search: &SearchWiring) -> String {
    search.dialog().status_label().text().to_string()
}

fn tagged_ranges(
    buffer: &gtk::TextBuffer,
    tag: &gtk::TextTag,
    text: &str,
) -> Vec<std::ops::Range<usize>> {
    let char_to_byte = |char_index: usize| {
        text.char_indices()
            .map(|(byte, _)| byte)
            .chain(std::iter::once(text.len()))
            .nth(char_index)
            .unwrap_or(text.len())
    };
    let mut ranges = Vec::new();
    let mut current: Option<std::ops::Range<usize>> = None;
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

#[test]
fn t049_search_shortcuts_are_bound_and_f3_keeps_editor_focus() {
    gtk_thread::run(|| {
        let (window, shell, search) = new_shell();
        for action in [FIND, FIND_NEXT, FIND_PREVIOUS, REPLACE, FIND_IN_FILES] {
            assert!(shell.actions().lookup_action(action).is_some(), "{action}");
        }
        let tab = shell.current().unwrap();
        let engine = tab.engine();
        engine.load("one two one");

        // F3 with no query opens the dialog instead of searching.
        assert!(press(&shell, "F3"));
        pump();
        assert!(search.dialog().widget().is_visible());
        assert_eq!(search.dialog().focused_field(), Field::Query);
        search.dialog().query_entry().set_text("one");
        assert!(search.dialog().press(Key::Escape, Mods::NONE));
        pump();
        assert!(!search.dialog().widget().is_visible());
        assert!(engine.view().is_focus(), "Escape returns to the editor");

        // F3 / Shift+F3 from the editor: the dialog stays hidden.
        assert!(press(&shell, "F3"));
        pump();
        assert_eq!(engine.selection(), Some(0..3));
        assert!(press(&shell, "F3"));
        pump();
        assert_eq!(engine.selection(), Some(8..11));
        assert!(press(&shell, "<Shift>F3"));
        pump();
        assert_eq!(engine.selection(), Some(0..3));
        assert!(!search.dialog().widget().is_visible());
        assert!(engine.view().is_focus());
        assert_eq!(shell.status_label().text().as_str(), "Match 1 of 2");

        // Ctrl+H focuses the replacement; Ctrl+Shift+F switches to folders.
        assert!(press(&shell, "<Control>h"));
        pump();
        assert_eq!(search.dialog().focused_field(), Field::Replacement);
        assert!(press(&shell, "<Control><Shift>f"));
        pump();
        assert_eq!(search.dialog().model().scope_kind(), ScopeKind::Folder);
        assert!(search.dialog().model().folder().is_some());
        // Bookmarks keep Ctrl+F3.
        assert_eq!(
            shell.registry().resolve("<Control>F3").unwrap().action,
            "next-bookmark"
        );
        window.destroy();
    });
}

#[test]
fn t049_selection_search_and_regex_replacement_from_the_ui() {
    gtk_thread::run(|| {
        let (window, shell, search) = new_shell();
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
        assert_eq!(status(&search), "Match 2 of 2");

        // Ctrl+H while the found match is selected keeps the selection scope.
        assert!(press(&shell, "<Control>h"));
        pump();
        assert_eq!(dialog.focused_field(), Field::Replacement);
        assert_eq!(dialog.model().scope_kind(), ScopeKind::Selection);
        dialog.regex_check().set_active(true);
        dialog.query_entry().set_text(r"(\w)@(\w)");
        dialog.replace_entry().set_text("$2-$1");
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        assert_eq!(engine.text(), "id a@b\ny-x one\nd-c two\nlast e@f\n");
        assert_eq!(status(&search), "Replaced 2 occurrences");
        assert_eq!(engine.selection(), Some(start..end), "scope stays selected");

        // An invalid replacement edits nothing and marks the field.
        dialog.replace_entry().set_text("$9");
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        assert!(dialog.replace_entry().has_css_class("error"));
        assert_eq!(engine.text(), "id a@b\ny-x one\nd-c two\nlast e@f\n");

        // Escape: focus and the selected match return to the editor.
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

#[test]
fn t049_open_tab_search_reveals_the_right_tab_and_selection() {
    gtk_thread::run(|| {
        let (window, shell, search) = new_shell();
        let first = shell.current().unwrap();
        first.engine().load("alpha needle\nneedle end");
        shell.registry().dispatch("new-tab");
        let second = shell.current().unwrap();
        second.engine().load("other needle");
        assert_ne!(first.id(), second.id());

        assert!(press(&shell, "<Control>f"));
        pump();
        let dialog = search.dialog().clone();
        dialog.query_entry().set_text("needle");
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::OpenTabs.index() as u32);
        dialog.action_button(FindAction::FindAll).emit_clicked();
        wait_until("open-tab results", || status(&search) == "3 matches");
        let panel = search.panel().clone();
        assert!(panel.widget().is_visible());
        assert_eq!(panel.group_titles().len(), 2);

        let rows = |version| {
            panel.with_model(|model| {
                model
                    .rows()
                    .iter()
                    .filter(|row| row.hit.target == SearchTarget::Document(version))
                    .map(|row| row.id)
                    .collect::<Vec<_>>()
            })
        };
        let first_rows = rows(first.engine().version());
        let second_rows = rows(second.engine().version());
        assert_eq!((first_rows.len(), second_rows.len()), (2, 1));

        // Second tab is current; jumping to the first tab's second match.
        panel.activate(first_rows[1]).unwrap();
        pump();
        assert_eq!(shell.current().unwrap().id(), first.id());
        let at = "alpha needle\n".len();
        assert_eq!(first.engine().selection(), Some(at..at + 6));
        assert!(first.engine().view().is_focus());

        // A tab edited after the search is stale: nothing is revealed.
        second.engine().load("changed");
        assert!(panel.activate(second_rows[0]).is_err());
        assert!(panel.row_is_marked_stale(second_rows[0]));
        pump();
        assert_eq!(shell.current().unwrap().id(), first.id());

        // Escape restores the tab and selection of the last jump.
        shell.show_tab(&second);
        pump();
        assert!(dialog.press_in(Field::Query, Key::Escape, Mods::NONE));
        pump();
        assert_eq!(shell.current().unwrap().id(), first.id());
        assert_eq!(first.engine().selection(), Some(at..at + 6));
        assert!(first.engine().view().is_focus());

        // Replace All across open tabs: one undo unit per tab.
        second.engine().load("needle needle");
        assert!(press(&shell, "<Control>h"));
        pump();
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::OpenTabs.index() as u32);
        dialog.replace_entry().set_text("pin");
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        wait_until("open-tab replacement preview", || {
            search.tabs_confirmation().is_some()
        });
        let confirmation = search.tabs_confirmation().unwrap();
        assert_eq!(confirmation.preview().tabs.len(), 2);
        confirmation.confirm_button().emit_clicked();
        pump();
        assert_eq!(status(&search), "Replaced 4 occurrences");
        assert_eq!(first.engine().text(), "alpha pin\npin end");
        assert_eq!(second.engine().text(), "pin pin");
        assert!(first.engine().undo());
        assert_eq!(first.engine().text(), "alpha needle\nneedle end");
        assert_eq!(second.engine().text(), "pin pin");
        window.destroy();
    });
}

#[derive(Default)]
struct RecordingWriter {
    calls: RefCell<Vec<Vec<(PathBuf, TargetFingerprint)>>>,
}

impl FolderWriter for RecordingWriter {
    fn write(&self, preview: &ReplacePreview) -> Vec<FileWriteReport> {
        let selected: Vec<_> = preview
            .selected_files()
            .map(|file| (file.path().to_path_buf(), file.fingerprint()))
            .collect();
        let reports = preview
            .selected_files()
            .map(|file| FileWriteReport {
                path: file.path().to_path_buf(),
                status: FileWriteStatus::Written {
                    replacements: file.replacement_count(),
                    backup: None,
                },
            })
            .collect();
        self.calls.borrow_mut().push(selected);
        reports
    }
}

fn run_folder_replace(search: &SearchWiring) -> Rc<FolderConfirmation> {
    search
        .dialog()
        .action_button(FindAction::ReplaceAll)
        .emit_clicked();
    wait_until("the confirmation", || search.confirmation().is_some());
    search.confirmation().unwrap()
}

#[test]
fn t049_find_in_files_and_confirmed_folder_replace() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("folder");
        let backups = Scratch::new("backups");
        let a = scratch.file("a.txt", "one needle\n");
        let b = scratch.file("sub/b.txt", "needle needle\n");
        scratch.file("c.txt", "nothing here\n");

        let (window, shell, _) = new_shell();
        let writer = Rc::new(RecordingWriter::default());
        let search = install_search_with(&shell, writer.clone());
        assert!(Rc::ptr_eq(&search, &shell.search().unwrap()));
        let dialog = search.dialog().clone();

        assert!(press(&shell, "<Control><Shift>f"));
        pump();
        assert_eq!(dialog.model().scope_kind(), ScopeKind::Folder);
        dialog
            .folder_entry()
            .set_text(&scratch.0.display().to_string());
        dialog.query_entry().set_text("needle");
        dialog.action_button(FindAction::FindAll).emit_clicked();
        wait_until("folder results", || status(&search) == "3 matches");
        let panel = search.panel().clone();
        assert_eq!(panel.group_titles().len(), 2);

        // Jump into a.txt: it opens in a tab with the match selected.
        let row = panel.with_model(|model| {
            model
                .rows()
                .iter()
                .find(|row| row.hit.target == SearchTarget::File(a.clone()))
                .unwrap()
                .id
        });
        panel.activate(row).unwrap();
        pump();
        let tab = shell.current().unwrap();
        assert_eq!(tab.path().as_deref(), Some(a.as_path()));
        assert_eq!(tab.engine().selection(), Some(4..10));
        assert!(tab.engine().view().is_focus());

        // Replace All: preview off the GTK thread, then per-file choice.
        dialog.replace_entry().set_text("pin");
        let confirmation = run_folder_replace(&search);
        assert_eq!(confirmation.paths(), [a.clone(), b.clone()]);
        confirmation.check(&b).unwrap().set_active(false);
        assert!(confirmation.confirm_button().is_sensitive());
        confirmation.confirm_button().emit_clicked();
        pump();
        assert!(search.confirmation().is_none());
        assert_eq!(
            *writer.calls.borrow(),
            [vec![(a.clone(), TargetFingerprint::read(&a).unwrap())]],
            "the writer gets exactly the confirmed paths and fingerprints"
        );
        assert_eq!(status(&search), "Replaced 1 occurrence");
        assert_eq!(fs::read_to_string(&b).unwrap(), "needle needle\n");

        // Cancelling the confirmation writes nothing.
        let confirmation = run_folder_replace(&search);
        confirmation.cancel_button().emit_clicked();
        pump();
        assert_eq!(writer.calls.borrow().len(), 1);
        assert_eq!(status(&search), "Search cancelled");

        // Real writer: the dirty open tab is excluded, b.txt is written.
        search.set_writer(Rc::new(BackupWriter::new(&backups.0)));
        let buffer = tab.engine().buffer();
        buffer.begin_user_action();
        buffer.insert(&mut buffer.end_iter(), "draft");
        buffer.end_user_action();
        assert!(tab.is_dirty());
        let confirmation = run_folder_replace(&search);
        assert_eq!(confirmation.paths().as_slice(), std::slice::from_ref(&b));
        assert!(confirmation
            .preview()
            .excluded()
            .iter()
            .any(|excluded| excluded.path == a));
        confirmation.confirm_button().emit_clicked();
        pump();
        assert_eq!(fs::read_to_string(&b).unwrap(), "pin pin\n");
        assert_eq!(fs::read_to_string(&a).unwrap(), "one needle\n");
        let reports = search.last_write_reports();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].written(), Some(2));
        assert_eq!(
            tab.engine().text(),
            "one needle\ndraft",
            "unsaved text kept"
        );
        assert!(shell.tabs().notebook().is_sensitive());
        window.destroy();
    });
}

#[test]
fn t049_cancelled_folder_search_does_not_reach_the_next_panel() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("cancel");
        for i in 0..40 {
            scratch.file(&format!("f{i:02}.txt"), &"needle\n".repeat(50));
        }
        scratch.file("tab.txt", "needle in a tab\n");
        let (window, shell, search) = new_shell();
        let dialog = search.dialog().clone();
        assert!(press(&shell, "<Control><Shift>f"));
        pump();
        dialog
            .folder_entry()
            .set_text(&scratch.0.display().to_string());
        dialog.query_entry().set_text("needle");
        dialog.action_button(FindAction::FindAll).emit_clicked();
        // Cancel right away, then search open tabs instead.
        search.panel().cancel();
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::OpenTabs.index() as u32);
        shell.current().unwrap().engine().load("one needle");
        dialog.action_button(FindAction::FindAll).emit_clicked();
        wait_until("open-tab results", || status(&search) == "1 match");
        // Give any late folder events a chance to arrive.
        std::thread::sleep(Duration::from_millis(100));
        pump();
        search.panel().with_model(|model| {
            assert_eq!(model.rows().len(), 1);
            assert!(matches!(
                model.rows()[0].hit.target,
                SearchTarget::Document(_)
            ));
        });
        assert_eq!(status(&search), "1 match");
        window.destroy();
    });
}

#[test]
fn t051_folder_replace_checks_and_reloads_every_tab_for_the_same_path() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("duplicate-tabs");
        let backups = Scratch::new("duplicate-backups");
        let file = scratch.file("f.txt", "old\n");
        let (window, shell, _) = new_shell();
        let search = shell.search().expect("search wiring installed");
        search.set_backup_root(&backups.0);
        assert!(press(&shell, "<Control><Shift>f"));
        pump();
        let dialog = search.dialog().clone();
        dialog
            .folder_entry()
            .set_text(&scratch.0.display().to_string());
        dialog.query_entry().set_text("old");
        dialog.replace_entry().set_text("new");

        let first = shell.open_path(&file).unwrap();
        let second = shell.open_path(&file).unwrap();
        assert_ne!(first.id(), second.id());
        assert_eq!(second.path().as_deref(), Some(file.as_path()));

        // A dirty second tab excludes the target even though the first tab is
        // clean.
        {
            let buffer = second.engine().buffer();
            buffer.begin_user_action();
            buffer.insert(&mut buffer.end_iter(), "draft");
            buffer.end_user_action();
        }
        assert!(second.is_dirty());
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        wait_until("excluded preview", || {
            shell.status_label().text().contains("excluded")
        });
        assert!(search.confirmation().is_none());
        assert_eq!(fs::read_to_string(&file).unwrap(), "old\n");
        assert_eq!(second.engine().text(), "old\ndraft");

        // With both tabs clean, the replacement succeeds and both tabs reload.
        second.engine().load("old\n");
        assert!(!second.is_dirty());
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        wait_until("folder confirmation", || search.confirmation().is_some());
        let confirmation = search.confirmation().unwrap();
        assert_eq!(confirmation.paths().as_slice(), std::slice::from_ref(&file));
        confirmation.confirm_button().emit_clicked();
        pump();
        assert_eq!(fs::read_to_string(&file).unwrap(), "new\n");
        assert_eq!(first.engine().text(), "new\n");
        assert_eq!(second.engine().text(), "new\n");
        assert_eq!(status(&search), "Replaced 1 occurrence");
        window.destroy();
    });
}

#[test]
fn t051_folder_preview_reports_walker_skipped_files() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("walker-skips");
        let good = scratch.file("a.txt", "old\n");
        let binary = scratch.0.join("blob.bin");
        fs::write(&binary, b"old\0binary").unwrap();
        let invalid = scratch.0.join("bad.txt");
        fs::write(&invalid, b"old \xFF\n").unwrap();
        let (window, shell, _) = new_shell();
        let search = shell.search().expect("search wiring installed");
        assert!(press(&shell, "<Control><Shift>f"));
        pump();
        let dialog = search.dialog().clone();
        dialog
            .folder_entry()
            .set_text(&scratch.0.display().to_string());
        dialog.query_entry().set_text("old");
        dialog.replace_entry().set_text("new");
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        wait_until("folder confirmation", || search.confirmation().is_some());
        let confirmation = search.confirmation().unwrap();
        let preview = confirmation.preview();
        assert_eq!(preview.files().len(), 1);
        assert_eq!(preview.files()[0].path(), good.as_path());
        let reason = |path: &std::path::Path| {
            preview
                .excluded()
                .iter()
                .find(|entry| entry.path == path)
                .map(|entry| entry.reason.clone())
        };
        assert_eq!(reason(&binary), Some(ExclusionReason::Binary));
        assert!(matches!(
            reason(&invalid),
            Some(ExclusionReason::UnsupportedEncoding(_))
        ));
        confirmation.cancel_button().emit_clicked();
        pump();
        window.destroy();
    });
}

#[test]
fn t051_single_match_f3_and_shift_f3_wrap_to_itself() {
    gtk_thread::run(|| {
        let (window, shell, search) = new_shell();
        let tab = shell.current().unwrap();
        let engine = tab.engine();
        engine.load("x needle y");

        assert!(press(&shell, "<Control>f"));
        pump();
        let dialog = search.dialog().clone();
        dialog.query_entry().set_text("needle");

        // The first match becomes selected, then repeated F3 / Shift+F3 wrap
        // back to the same single match instead of reporting "No matches".
        assert!(press(&shell, "F3"));
        assert_eq!(engine.selection(), Some(2..8));
        assert_eq!(status(&search), "Match 1 of 1");
        assert!(press(&shell, "F3"));
        assert_eq!(engine.selection(), Some(2..8));
        assert_eq!(status(&search), "Match 1 of 1");
        assert!(press(&shell, "<Shift>F3"));
        assert_eq!(engine.selection(), Some(2..8));
        assert_eq!(status(&search), "Match 1 of 1");

        // Closing the dialog and pressing F3 from the editor behaves the same.
        dialog.query_entry().grab_focus();
        assert!(dialog.press(Key::Escape, Mods::NONE));
        pump();
        assert!(press(&shell, "F3"));
        pump();
        assert_eq!(engine.selection(), Some(2..8));
        assert_eq!(status(&search), "Match 1 of 1");

        // A single zero-width regex match wraps to itself too.
        engine.load("abc");
        dialog.update(|model| model.set_regex(true));
        dialog.query_entry().set_text("^");
        assert!(press(&shell, "F3"));
        assert_eq!(status(&search), "Match 1 of 1");
        assert!(press(&shell, "F3"));
        assert_eq!(status(&search), "Match 1 of 1");
        window.destroy();
    });
}

#[test]
fn t051_search_marks_actions_highlight_and_bookmark_in_shell() {
    gtk_thread::run(|| {
        let (window, shell, search) = new_shell();
        let tab = shell.current().unwrap();
        let engine = tab.engine();
        let text = "needle one\nnone\nneedle needle\n";
        engine.load(text);

        for action in [SEARCH_MARK_ALL, SEARCH_BOOKMARK_LINES, SEARCH_CLEAR_MARKS] {
            assert!(shell.registry().spec(action).is_some(), "{action} spec");
            assert_eq!(
                shell.registry().spec(action).unwrap().menu,
                crate::shell::MenuSlot::Edit
            );
            assert!(shell.actions().lookup_action(action).is_some(), "{action}");
            assert!(shell.registry().has_handler(action), "{action} handler");
        }

        assert!(press(&shell, "<Control>f"));
        pump();
        let dialog = search.dialog().clone();
        dialog.query_entry().set_text("needle");
        dialog.action_button(FindAction::FindAll).emit_clicked();
        assert_eq!(status(&search), "3 matches");

        let marks = tab.search_marks().expect("per-tab search marks");
        assert_eq!(marks.match_count(), 3);
        let buffer: gtk::TextBuffer = engine.buffer().clone().upcast();
        assert_eq!(
            tagged_ranges(&buffer, marks.match_tag(), text),
            vec![0..6, 16..22, 23..29]
        );

        // Bookmark Matching Lines creates one search bookmark per matching
        // line, while Mark All keeps highlights and Clear removes both.
        assert!(shell.registry().dispatch(SEARCH_BOOKMARK_LINES));
        assert_eq!(marks.search_bookmark_lines(), vec![0, 2]);
        assert!(
            shell.status_label().text().contains("Bookmarked 2"),
            "{}",
            shell.status_label().text()
        );
        assert!(shell.registry().dispatch(SEARCH_MARK_ALL));
        assert_eq!(
            tagged_ranges(&buffer, marks.match_tag(), text),
            vec![0..6, 16..22, 23..29]
        );

        // Editing the buffer refreshes overlays and shifts search bookmarks.
        buffer.begin_user_action();
        buffer.insert(&mut buffer.start_iter(), "new\n");
        buffer.end_user_action();
        let edited = engine.text();
        assert_eq!(marks.search_bookmark_lines(), vec![1, 3]);
        assert_eq!(
            tagged_ranges(&buffer, marks.match_tag(), &edited),
            vec![4..10, 20..26, 27..33]
        );

        // Changing the dialog query refreshes the highlights.
        dialog.query_entry().set_text("none");
        assert_eq!(marks.match_count(), 1);
        assert_eq!(
            tagged_ranges(&buffer, marks.match_tag(), &edited),
            vec![15..19]
        );

        // Leaving document scope clears the in-buffer highlights.
        dialog.query_entry().set_text("needle");
        assert_eq!(marks.match_count(), 3);
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::OpenTabs.index() as u32);
        assert_eq!(marks.match_count(), 0);
        assert!(tagged_ranges(&buffer, marks.match_tag(), &edited).is_empty());
        dialog
            .scope_dropdown()
            .set_selected(ScopeKind::Document.index() as u32);
        assert_eq!(marks.match_count(), 3);

        // Clear Search Marks removes overlays and search bookmarks.
        assert!(shell.registry().dispatch(SEARCH_CLEAR_MARKS));
        assert!(marks.search_bookmark_lines().is_empty());
        assert_eq!(marks.match_count(), 0);
        assert!(tagged_ranges(&buffer, marks.match_tag(), &edited).is_empty());
        assert_eq!(engine.text(), edited, "marks never edit text");
        window.destroy();
    });
}

#[test]
fn t066_folder_replace_reload_keeps_explicit_encoding() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("reload-encoding");
        let path = scratch.file("ascii.txt", "old text\n");
        let (window, shell, _) = new_shell();
        let encoding = rustpad_storage::codec::Encoding::Windows1254;
        let tab = shell
            .open_path_with_encoding(&path, Some(encoding))
            .unwrap();
        assert_eq!(
            tab.document_encoding().decoded_as(),
            rustpad_storage::codec::Encoding::Windows1254
        );

        // The folder writer rewrote the clean ASCII-compatible file as UTF-8
        // (byte-identical for ASCII). Reloading must keep the tab's explicit
        // Windows-1254 codec instead of re-detecting UTF-8.
        fs::write(&path, b"pin text\n").unwrap();
        reload_written(
            &shell,
            &[FileWriteReport {
                path: path.clone(),
                status: FileWriteStatus::Written {
                    replacements: 1,
                    backup: None,
                },
            }],
        );
        assert_eq!(tab.engine().text(), "pin text\n");
        assert!(!tab.is_dirty());
        assert_eq!(
            tab.document_encoding().decoded_as(),
            rustpad_storage::codec::Encoding::Windows1254
        );
        assert_eq!(
            tab.document_encoding().save_encoding(),
            rustpad_storage::codec::Encoding::Windows1254
        );

        // A later edit with a Turkish character saves as Windows-1254.
        let buffer = tab.engine().buffer();
        buffer.begin_user_action();
        buffer.insert(&mut buffer.end_iter(), "ğ\n");
        buffer.end_user_action();
        shell.save_current();
        assert_eq!(
            fs::read(&path).unwrap(),
            encoding.encode_checked("pin text\nğ\n").unwrap()
        );
        window.destroy();
    });
}

#[test]
fn t066_folder_replace_preserves_explicit_windows1254_encoding() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("folder-real-encoding");
        let backups = Scratch::new("folder-real-encoding-backups");
        let path = scratch.file("ascii.txt", "old text\n");
        let (window, shell, search) = new_shell();
        search.set_backup_root(&backups.0);
        let encoding = rustpad_storage::codec::Encoding::Windows1254;
        let tab = shell
            .open_path_with_encoding(&path, Some(encoding))
            .unwrap();
        assert_eq!(tab.document_encoding().decoded_as(), encoding);

        assert!(press(&shell, "<Control><Shift>f"));
        pump();
        let dialog = search.dialog().clone();
        dialog
            .folder_entry()
            .set_text(&scratch.0.display().to_string());
        dialog.query_entry().set_text("old");
        dialog.replace_entry().set_text("ğ");
        let confirmation = run_folder_replace(&search);
        assert_eq!(confirmation.paths().as_slice(), std::slice::from_ref(&path));
        assert_eq!(
            confirmation.preview().file(&path).unwrap().encoding(),
            encoding
        );
        confirmation.confirm_button().emit_clicked();
        pump();

        // The real production writer must emit Windows-1254 bytes, not the
        // UTF-8 bytes that reload would misread as "ÄŸ".
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes, encoding.encode_checked("ğ text\n").unwrap());
        assert_eq!(bytes, [0xF0, b' ', b't', b'e', b'x', b't', b'\n']);
        assert_eq!(tab.engine().text(), "ğ text\n");
        assert_eq!(tab.document_encoding().decoded_as(), encoding);
        assert_eq!(tab.document_encoding().save_encoding(), encoding);
        assert!(!tab.is_dirty());
        let reports = search.last_write_reports();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].written(), Some(1));
        window.destroy();
    });
}

#[test]
fn t066_folder_replace_skips_codec_changed_after_preview() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("folder-codec-change");
        let backups = Scratch::new("folder-codec-change-backups");
        let path = scratch.file("ascii.txt", "old text\n");
        let (window, shell, search) = new_shell();
        search.set_backup_root(&backups.0);
        let tab = shell.open_path(&path).unwrap();
        assert_eq!(
            tab.document_encoding().decoded_as(),
            rustpad_storage::codec::Encoding::Utf8
        );

        assert!(press(&shell, "<Control><Shift>f"));
        pump();
        let dialog = search.dialog().clone();
        dialog
            .folder_entry()
            .set_text(&scratch.0.display().to_string());
        dialog.query_entry().set_text("old");
        dialog.replace_entry().set_text("ğ");
        let confirmation = run_folder_replace(&search);
        assert_eq!(confirmation.paths().as_slice(), std::slice::from_ref(&path));

        // Reopen the clean ASCII document as Windows-1254 after the preview;
        // the preview planned UTF-8, so confirming must skip the target and
        // leave its original bytes intact.
        crate::wiring::session::apply_for_tab(
            &shell,
            &tab,
            crate::encoding::EncodingCommand::ReopenWith(
                rustpad_storage::codec::Encoding::Windows1254,
            ),
        );
        assert_eq!(
            tab.document_encoding().decoded_as(),
            rustpad_storage::codec::Encoding::Windows1254
        );
        confirmation.confirm_button().emit_clicked();
        pump();

        assert_eq!(fs::read(&path).unwrap(), b"old text\n");
        assert_eq!(tab.engine().text(), "old text\n");
        assert!(!tab.is_dirty());
        let reports = search.last_write_reports();
        assert_eq!(reports.len(), 1);
        match &reports[0].status {
            FileWriteStatus::Skipped(reason) => {
                assert!(reason.to_lowercase().contains("encoding"), "{reason}");
            }
            other => panic!("expected a codec skip, got {other:?}"),
        }
        window.destroy();
    });
}
