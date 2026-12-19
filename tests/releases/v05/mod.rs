// RustPad v0.5 developer-tools release acceptance tests (T078).
//
// These tests drive the real GTK window and its Tools menu/actions on
// synthetic offline data. They exercise every shipped tool, the shared
// conflict/tab diff model, read-only and undo behaviour, focus, shortcut
// uniqueness, unchanged default highlighting/formatting and the absence of
// unexpected file writes.

use std::cell::Cell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::prelude::*;
use rustpad_app::launch::main_window_at;
use rustpad_app::shell::{Shell, Tab};
use rustpad_contracts::Language;
use rustpad_editor::{gtk_thread, EditorEngine};
use sourceview5::prelude::BufferExt;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t078-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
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
    for _ in 0..8 {
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(6));
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let context = glib::MainContext::default();
    let deadline = Instant::now() + Duration::from_secs(12);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn live_shell(profile: &Path) -> (gtk::Window, Rc<Shell>) {
    let window = gtk::Window::new();
    let shell = main_window_at(&window, Some(profile));
    shell.present();
    pump();
    (window, shell)
}

fn activate(window: &gtk::Window, action: &str) {
    window.activate_action(action, None).unwrap();
    pump();
}

fn activate_target(window: &gtk::Window, action: &str, target: &str) {
    window
        .activate_action(action, Some(&target.to_variant()))
        .unwrap();
    pump();
}

fn select_needle(tab: &Tab, text: &str, needle: &str) -> std::ops::Range<usize> {
    let start = text.find(needle).expect("needle in text");
    let range = start..start + needle.len();
    tab.engine().select(range.clone()).unwrap();
    range
}

fn append_user_edit(tab: &Tab, text: &str) {
    let buffer = tab.engine().buffer();
    buffer.begin_user_action();
    buffer.insert(&mut buffer.end_iter(), text);
    buffer.end_user_action();
    tab.engine().buffer().set_modified(true);
}

fn collect_menu(model: &gtk::gio::MenuModel, out: &mut Vec<(String, Option<String>, String)>) {
    for index in 0..model.n_items() {
        let action = model
            .item_attribute_value(index, "action", None)
            .and_then(|value| value.str().map(str::to_owned));
        let target = model
            .item_attribute_value(index, "target", None)
            .and_then(|value| value.str().map(str::to_owned));
        let label = model
            .item_attribute_value(index, "label", None)
            .and_then(|value| value.str().map(str::to_owned))
            .unwrap_or_default();
        if let Some(action) = action {
            out.push((action, target, label));
        }
        for link in ["submenu", "section"] {
            if let Some(child) = model.item_link(index, link) {
                collect_menu(&child, out);
            }
        }
    }
}

fn find_submenu(model: &gtk::gio::MenuModel, wanted: &str) -> Option<gtk::gio::MenuModel> {
    for index in 0..model.n_items() {
        let label = model
            .item_attribute_value(index, "label", None)
            .and_then(|value| value.str().map(str::to_owned))
            .unwrap_or_default();
        let submenu = model.item_link(index, "submenu");
        if label.replace('_', "") == wanted && submenu.is_some() {
            return submenu;
        }
        for link in ["submenu", "section"] {
            let Some(child) = model.item_link(index, link) else {
                continue;
            };
            if let Some(found) = find_submenu(&child, wanted) {
                return Some(found);
            }
        }
    }
    None
}

fn synthetic_jwt() -> String {
    // The compact fixture encodes an HS256 header and the synthetic-user claim.
    concat!(
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.",
        "eyJzdWIiOiJzeW50aGV0aWMtdXNlciIsImV4cCI6NDEwMjQ0NDgwMH0.",
        "c3ludGhldGljLXNpZ25hdHVyZQ"
    )
    .to_owned()
}

fn assert_uuid_v4(value: &str) {
    let hex: String = value.chars().filter(|ch| *ch != '-').collect();
    assert_eq!(hex.len(), 32, "UUID hex length: {value}");
    assert!(
        hex.chars().all(|ch| ch.is_ascii_hexdigit()),
        "UUID is hex: {value}"
    );
    let bytes = hex.as_bytes();
    assert_eq!(bytes[12] as char, '4', "UUID version nibble: {value}");
    assert!(
        matches!(bytes[16] as char, '8' | '9' | 'a' | 'b'),
        "UUID RFC 4122 variant: {value}"
    );
}

fn directory_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

// ---------------------------------------------------------------------------
// Read-only source previews: JSON tree, tab diff, external comparison, log
// filtering from log following.
// ---------------------------------------------------------------------------

#[test]
fn t078_live_source_previews() {
    gtk_thread::run(|| {
        // ---- JSON tree: duplicate keys, exact selection, stale safety ----
        let scratch = Scratch::new("json-tree");
        let profile = scratch.path("profile");
        let json_text = "{\n  \"tag\": \"a\",\n  \"tag\": \"b\",\n  \"n\": [1, 2]\n}\n";
        let json_path = scratch.write("data.json", json_text.as_bytes());
        let json_bytes = fs::read(&json_path).unwrap();
        let (window, shell) = live_shell(&profile);
        let tab = shell.open_path(&json_path).unwrap();
        let original_version = tab.engine().version();
        activate(&window, "win.json-tree");
        let tools = shell.tools().expect("tools wiring installed");
        let preview = tools.json_tree_preview().expect("JSON tree window opened");
        assert_eq!(tab.engine().text(), json_text, "tree preview never edits");
        assert_eq!(tab.engine().version(), original_version);
        let second = (0..preview.row_count())
            .find(|index| {
                preview
                    .row_label(*index)
                    .is_some_and(|label| label.contains("\"tag\" (2 of 2)"))
            })
            .expect("duplicate key row is visible");
        preview.row_button(second).unwrap().emit_clicked();
        pump();
        let expected = "\"tag\": \"b\"";
        let start = json_text.find(expected).unwrap();
        assert_eq!(
            tab.engine().selection(),
            Some(start..start + expected.len()),
            "JSON tree selects the exact duplicate occurrence"
        );
        assert!(shell.status_label().text().contains("Selected JSON node"));
        assert!(tab.engine().view().is_focus());
        assert_eq!(fs::read(&json_path).unwrap(), json_bytes);
        assert_eq!(tab.engine().version(), original_version);

        // A stale tree refreshes a valid document and rebinds the remembered
        // duplicate-key path before selecting its exact occurrence.
        let updated_json = "{\n  \"tag\": \"a\",\n  \"tag\": \"b\",\n  \"n\": [1, 2, 3]\n}\n";
        tab.engine().load(updated_json);
        let updated_version = tab.engine().version();
        preview.row_button(second).unwrap().emit_clicked();
        pump();
        let updated_start = updated_json.find(expected).unwrap();
        assert_eq!(
            tab.engine().selection(),
            Some(updated_start..updated_start + expected.len()),
            "stale valid tree refreshes before selecting"
        );
        assert!(preview.heading_text().contains("JSON tree refreshed"));
        assert_eq!(tab.engine().version(), updated_version);
        assert_eq!(tab.engine().text(), updated_json);

        // A stale tree must not select a wrong range after the document is
        // replaced with invalid JSON.
        tab.engine().load("{ broken");
        tab.engine().select(0..0).unwrap();
        preview.row_button(second).unwrap().emit_clicked();
        pump();
        assert_eq!(tab.engine().selection(), None);
        assert_eq!(tab.engine().text(), "{ broken");
        assert!(shell.status_label().text().contains("Invalid JSON"));
        preview.window().destroy();
        window.destroy();
        drop(shell);

        // ---- Tab diff: immutable change model, read-only, no edit ----
        let diff_scratch = Scratch::new("tab-diff");
        let diff_profile = diff_scratch.path("profile");
        let (window, shell) = live_shell(&diff_profile);
        let left_tab = shell.current().unwrap();
        left_tab.engine().load("alpha\nbeta\ngamma\n");
        let right_tab = shell.new_tab();
        right_tab.engine().load("alpha\nBETA\ngamma\ndelta\n");
        let before_left = left_tab.engine().version();
        let before_right = right_tab.engine().version();
        shell.show_tab(&left_tab);
        pump();
        activate(&window, "win.diff-tabs");
        let tools = shell.tools().unwrap();
        let model = tools.last_diff().expect("tab diff model");
        assert_eq!(model.change_count(), 2);
        assert_eq!(model.left_bytes, "alpha\nbeta\ngamma\n".len());
        assert_eq!(model.right_bytes, "alpha\nBETA\ngamma\ndelta\n".len());
        let body = tools.output_text().expect("diff preview text");
        assert!(body.contains("1 change") || body.contains("2 changes"));
        assert!(body.contains("beta") && body.contains("BETA") && body.contains("delta"));
        assert_eq!(left_tab.engine().text(), "alpha\nbeta\ngamma\n");
        assert_eq!(right_tab.engine().text(), "alpha\nBETA\ngamma\ndelta\n");
        assert_eq!(left_tab.engine().version(), before_left);
        assert_eq!(right_tab.engine().version(), before_right);

        // Compare with no conflict reports an error and leaves the document.
        activate(&window, "win.compare-external");
        assert!(shell.status_label().text().contains("no pending conflict"));
        window.destroy();
        drop(shell);

        // ---- External-change comparison and conflict dialog share the diff ----
        let conflict_scratch = Scratch::new("external-compare");
        let conflict_profile = conflict_scratch.path("profile");
        let conflict_path = conflict_scratch.write("conflict.txt", b"base\n");
        let (window, shell) = live_shell(&conflict_profile);
        let tab = shell.open_path(&conflict_path).unwrap();
        append_user_edit(&tab, "local\n");
        pump();
        let local_text = tab.engine().text();
        assert_eq!(local_text, "base\nlocal\n");
        fs::write(&conflict_path, b"base\nexternal\n").unwrap();
        let modes = shell.file_modes().unwrap();
        modes.poll_watchers(&shell);
        pump();
        assert_eq!(shell.conflict_manager().pending_conflicts().len(), 1);
        assert!(modes.has_prompt(tab.id()));
        activate(&window, "win.compare-external");
        let tools = shell.tools().unwrap();
        let model = tools.last_diff().expect("external comparison model");
        assert_eq!(model.change_count(), 1);
        assert!(tools.output_heading().unwrap().contains("external version"));
        let body = tools.output_text().unwrap();
        assert!(body.contains("local") && body.contains("external"));
        assert_eq!(tab.engine().text(), local_text);
        assert_eq!(fs::read(&conflict_path).unwrap(), b"base\nexternal\n");
        let dialog = modes.prompt_dialog(tab.id()).unwrap();
        dialog.compare_button().emit_clicked();
        pump();
        assert!(dialog.comparison_visible());
        assert!(dialog.diff_summary().contains("change"));
        assert_eq!(dialog.local_text(), local_text);
        assert_eq!(dialog.external_text(), "base\nexternal\n");
        assert_eq!(tab.engine().text(), local_text);
        assert_eq!(fs::read(&conflict_path).unwrap(), b"base\nexternal\n");
        dialog.cancel_button().emit_clicked();
        pump();
        window.destroy();
        drop(shell);

        // ---- Log filter preview reached from Tools > Follow Log ----
        let log_scratch = Scratch::new("filter-log");
        let log_profile = log_scratch.path("profile");
        let log_path = log_scratch.write("app.log", b"INFO one\nERROR two\nDEBUG three\n");
        let (window, shell) = live_shell(&log_profile);
        let log_tab = shell.open_path(&log_path).unwrap();
        activate(&window, "win.follow-log");
        assert!(log_tab.is_following());
        {
            let mut file = OpenOptions::new().append(true).open(&log_path).unwrap();
            file.write_all(b"ERROR four\n").unwrap();
            file.sync_all().unwrap();
        }
        wait_until("followed log contains the appended line", || {
            log_tab.engine().text().contains("ERROR four")
        });
        activate(&window, "win.filter-log");
        let tools = shell.tools().unwrap();
        let filter = tools.filter_preview().expect("filter preview opened");
        assert!(filter.source_label_text().contains("followed log"));
        assert!(filter.source_label_text().contains("read-only"));
        filter.apply_patterns("ERROR", "DEBUG", false);
        pump();
        assert_eq!(filter.visible_line_count(), 2);
        assert!(filter.preview_text().contains("ERROR two"));
        assert!(filter.preview_text().contains("ERROR four"));
        assert!(!filter.preview_text().contains("DEBUG three"));
        assert!(filter.status_text().contains("2 of 4 lines shown"));
        let followed_text = log_tab.engine().text();
        assert!(followed_text.contains("INFO one"));
        assert!(followed_text.contains("ERROR four"));
        assert!(log_tab.is_read_only());

        // Invalid regex keeps the previous source/result and never edits.
        filter.apply_patterns("ERROR(", "", true);
        pump();
        assert!(filter.status_text().contains("Invalid filter"));
        assert_eq!(filter.visible_line_count(), 2);
        assert!(filter.preview_text().contains("ERROR four"));
        assert_eq!(log_tab.engine().text(), followed_text);
        filter.clear_filter();
        pump();
        assert_eq!(filter.visible_line_count(), 4);
        assert!(filter.preview_text().contains("INFO one"));
        assert_eq!(log_tab.engine().text(), followed_text);
        assert_eq!(
            fs::read(&log_path).unwrap(),
            b"INFO one\nERROR two\nDEBUG three\nERROR four\n"
        );
        // Apply and clear the same preview after an actual log rotation.
        let archived_log = log_scratch.path("app.log.1");
        fs::rename(&log_path, &archived_log).unwrap();
        let rotated_text = "INFO restarted\nWARN ready\nERROR after rotation\n";
        fs::write(&log_path, rotated_text).unwrap();
        wait_until("followed log switches to the rotated file", || {
            log_tab.engine().text() == rotated_text
        });
        filter.apply_patterns("ERROR", "", false);
        assert_eq!(filter.preview_text(), "3: ERROR after rotation\n");
        assert_eq!(filter.visible_line_count(), 1);
        filter.clear_filter();
        assert_eq!(
            filter.preview_text(),
            "1: INFO restarted\n2: WARN ready\n3: ERROR after rotation\n"
        );
        assert_eq!(log_tab.engine().text(), rotated_text);
        assert_eq!(fs::read_to_string(&log_path).unwrap(), rotated_text);
        assert_eq!(fs::read_to_string(archived_log).unwrap(), followed_text);

        activate(&window, "win.follow-stop");
        window.destroy();
        drop(shell);
    });
}

// ---------------------------------------------------------------------------
// Reversible text tools: SQL, lines, Base64, URL, timestamp, UUID.
// ---------------------------------------------------------------------------

#[test]
fn t078_live_reversible_text_tools() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("reversible-tools");
        let profile = scratch.path("profile");
        let source_path = scratch.write("source.txt", b"keep me\n");
        let source_bytes = fs::read(&source_path).unwrap();
        let (window, shell) = live_shell(&profile);
        let tab = shell.open_path(&source_path).unwrap();
        let engine = tab.engine();

        // ---- SQL format selection, one undo, diagnostics, validate ----
        let original_sql = "prefix select a,b from t suffix";
        engine.load(original_sql);
        select_needle(&tab, original_sql, "select a,b from t");
        activate(&window, "win.sql-format");
        let formatted_sql = "prefix select a,\n  b\nfrom t suffix";
        assert_eq!(engine.text(), formatted_sql);
        assert_eq!(engine.language(), None, "tool leaves language unchanged");
        activate(&window, "win.undo");
        assert_eq!(engine.text(), original_sql);
        assert!(!engine.buffer().can_undo(), "SQL format is one undo");
        assert!(engine.view().is_focus());

        engine.load("SELECT 'oops\n");
        let invalid_version = engine.version();
        let invalid_text = engine.text();
        activate(&window, "win.sql-validate");
        assert!(shell.status_label().text().contains("line 1, column 8"));
        assert_eq!(engine.text(), invalid_text);
        assert_eq!(engine.version(), invalid_version);
        assert!(engine.view().is_focus());

        engine.load("select a,b from t\n");
        activate(&window, "win.sql-minify");
        assert_eq!(engine.text(), "select a, b from t\n");
        activate(&window, "win.undo");
        assert_eq!(engine.text(), "select a,b from t\n");

        // ---- Line operations respect selection, endings, one undo ----
        let lines_original = "b\r\na\r\nb\r\n\r\n";
        engine.load(lines_original);
        activate(&window, "win.sort-lines-ascending");
        assert_eq!(engine.text(), "\r\na\r\nb\r\nb\r\n");
        activate(&window, "win.undo");
        assert_eq!(engine.text(), lines_original);
        assert!(!engine.buffer().can_undo());
        activate(&window, "win.remove-duplicate-lines");
        assert_eq!(engine.text(), "b\r\na\r\n\r\n");
        activate(&window, "win.undo");
        assert_eq!(engine.text(), lines_original);
        engine.load("a\n\n \n\t\nb\n");
        activate(&window, "win.remove-blank-lines");
        assert_eq!(engine.text(), "a\nb\n");
        activate(&window, "win.undo");
        assert_eq!(engine.text(), "a\n\n \n\t\nb\n");

        let scoped = "top\nz\na\nbottom\n";
        engine.load(scoped);
        let z_start = scoped.find('z').unwrap();
        engine.select(z_start..z_start + 3).unwrap();
        activate(&window, "win.sort-lines-descending");
        assert_eq!(engine.text(), "top\nz\na\nbottom\n");
        // Selected lines are already descending; use ascending on same scope.
        activate(&window, "win.sort-lines-ascending");
        assert_eq!(engine.text(), "top\na\nz\nbottom\n");
        assert_eq!(engine.selection(), Some("top\n".len().."top\na\nz\n".len()));
        activate(&window, "win.undo");
        assert_eq!(engine.text(), scoped);

        // ---- Base64 encode/decode, invalid syntax/binary/non-UTF-8 ----
        let base_text = "Başlık\r\nselam dünya 😀\r\nSon";
        engine.load(base_text);
        pump();
        let selected = "selam dünya 😀";
        select_needle(&tab, base_text, selected);
        let primary = engine.view().primary_clipboard();
        assert!(primary.content().is_some());
        let primary_lost = Rc::new(Cell::new(false));
        let lost = primary_lost.clone();
        let clipboard_change = primary.connect_changed(move |clipboard| {
            if clipboard.content().is_none() {
                lost.set(true);
            }
        });
        activate(&window, "win.base64-encode");
        let encoded = rustpad_tools::base64::encode(selected);
        let after_encode = format!("Başlık\r\n{encoded}\r\nSon");
        assert_eq!(engine.text(), after_encode);
        assert_eq!(
            engine.selection(),
            Some("Başlık\r\n".len().."Başlık\r\n".len() + encoded.len())
        );
        activate(&window, "win.base64-decode");
        primary.disconnect(clipboard_change);
        assert!(
            !primary_lost.get(),
            "replacing selected text must keep X11 PRIMARY ownership"
        );
        assert_eq!(engine.text(), base_text);
        assert_eq!(
            engine.selection(),
            Some("Başlık\r\n".len().."Başlık\r\n".len() + selected.len())
        );
        activate(&window, "win.undo");
        assert_eq!(engine.text(), after_encode);
        activate(&window, "win.undo");
        assert_eq!(engine.text(), base_text);

        let bad_base = "önce\r\nnot base64!\r\nsonra";
        engine.load(bad_base);
        select_needle(&tab, bad_base, "not base64!");
        let bad_version = engine.version();
        activate(&window, "win.base64-decode");
        assert!(shell.status_label().text().contains("invalid Base64"));
        assert_eq!(engine.text(), bad_base);
        assert_eq!(engine.version(), bad_version);
        assert!(!engine.buffer().can_undo());

        let binary_base = "önce\r\nAAEC\r\nsonra";
        engine.load(binary_base);
        select_needle(&tab, binary_base, "AAEC");
        let binary_version = engine.version();
        activate(&window, "win.base64-decode");
        assert!(shell.status_label().text().contains("binary"));
        assert_eq!(engine.text(), binary_base);
        assert_eq!(engine.version(), binary_version);

        let non_utf8_base = "önce\r\n/wA=\r\nsonra";
        engine.load(non_utf8_base);
        select_needle(&tab, non_utf8_base, "/wA=");
        activate(&window, "win.base64-decode");
        assert!(shell.status_label().text().contains("not valid UTF-8"));
        assert_eq!(engine.text(), non_utf8_base);

        // ---- URL component/form encoding and strict decoding ----
        let url_text = "x a b+c & d y";
        engine.load(url_text);
        select_needle(&tab, url_text, "a b+c & d");
        activate(&window, "win.url-encode-component");
        assert_eq!(engine.text(), "x a%20b%2Bc%20%26%20d y");
        activate(&window, "win.undo");
        assert_eq!(engine.text(), url_text);

        engine.load(url_text);
        select_needle(&tab, url_text, "a b+c & d");
        activate_target(&window, "win.url-encode", "form");
        assert_eq!(engine.text(), "x a+b%2Bc+%26+d y");
        activate(&window, "win.undo");
        assert_eq!(engine.text(), url_text);

        engine.load(url_text);
        select_needle(&tab, url_text, "a b+c & d");
        activate(&window, "win.url-encode-form");
        assert_eq!(engine.text(), "x a+b%2Bc+%26+d y");
        activate(&window, "win.url-decode-form");
        assert_eq!(engine.text(), url_text);
        activate(&window, "win.undo");
        assert_eq!(engine.text(), "x a+b%2Bc+%26+d y");
        activate(&window, "win.undo");
        assert_eq!(engine.text(), url_text);

        let encoded_url = "x a%20b%2Bc%20%26%20d y";
        engine.load(encoded_url);
        select_needle(&tab, encoded_url, "a%20b%2Bc%20%26%20d");
        activate(&window, "win.url-decode-component");
        assert_eq!(engine.text(), url_text);
        activate(&window, "win.undo");
        assert_eq!(engine.text(), encoded_url);

        let bad_url = "önce\r\n%41%ZZ\r\nsonra";
        engine.load(bad_url);
        select_needle(&tab, bad_url, "%41%ZZ");
        let bad_url_version = engine.version();
        activate(&window, "win.url-decode-component");
        assert!(shell.status_label().text().contains("percent escape"));
        assert_eq!(engine.text(), bad_url);
        assert_eq!(engine.version(), bad_url_version);

        let binary_url = "önce\r\n%00%01\r\nsonra";
        engine.load(binary_url);
        select_needle(&tab, binary_url, "%00%01");
        activate(&window, "win.url-decode-component");
        assert!(shell.status_label().text().contains("binary"));
        assert_eq!(engine.text(), binary_url);

        let non_utf8_url = "önce\r\n%FF\r\nsonra";
        engine.load(non_utf8_url);
        select_needle(&tab, non_utf8_url, "%FF");
        activate(&window, "win.url-decode-component");
        assert!(shell.status_label().text().contains("not valid UTF-8"));
        assert_eq!(engine.text(), non_utf8_url);

        // ---- Timestamp conversions and ambiguity/diagnostic safety ----
        let ts_text = "when: 1700000000.500 soon";
        engine.load(ts_text);
        select_needle(&tab, ts_text, "1700000000.500");
        activate_target(&window, "win.timestamp-convert", "epoch:seconds:utc");
        assert_eq!(engine.text(), "when: 2023-11-14T22:13:20.500Z soon");
        activate(&window, "win.undo");
        assert_eq!(engine.text(), ts_text);

        let iso_text = "t: 2023-11-15T01:13:20+03:00";
        engine.load(iso_text);
        select_needle(&tab, iso_text, "2023-11-15T01:13:20+03:00");
        activate_target(&window, "win.timestamp-convert", "timestamp-auto-utc");
        assert_eq!(engine.text(), "t: 1700000000");
        activate(&window, "win.undo");
        assert_eq!(engine.text(), iso_text);

        let ambiguous_text = "epoch: 1700000000";
        engine.load(ambiguous_text);
        select_needle(&tab, ambiguous_text, "1700000000");
        let ambiguous_version = engine.version();
        activate(&window, "win.timestamp-epoch-to-timestamp");
        assert!(
            shell.status_label().text().contains("ambiguous")
                || shell.status_label().text().contains("choose the unit"),
            "status: {}",
            shell.status_label().text()
        );
        assert_eq!(engine.text(), ambiguous_text);
        assert_eq!(engine.version(), ambiguous_version);

        // ---- UUID batch insertion is one undo; copy-only never edits ----
        let uuid_text = "before\r\n{marker}\r\nafter";
        engine.load(uuid_text);
        select_needle(&tab, uuid_text, "{marker}");
        activate_target(&window, "win.uuid-batch", "insert:4:simple:comma-space");
        let edited = engine.text();
        assert!(edited.starts_with("before\r\n"));
        assert!(edited.ends_with("\r\nafter"));
        assert_eq!(edited.matches("\r\n").count(), 2);
        let middle = &edited["before\r\n".len()..edited.len() - "\r\nafter".len()];
        let values: Vec<&str> = middle.split(", ").collect();
        assert_eq!(values.len(), 4);
        for value in &values {
            assert_uuid_v4(value);
            assert_eq!(value.len(), 32);
        }
        activate(&window, "win.undo");
        assert_eq!(engine.text(), uuid_text);
        assert!(!engine.buffer().can_undo(), "UUID batch is one undo");

        let copy_version = engine.version();
        activate_target(&window, "win.uuid-batch", "copy:3:hyphenated:newline");
        assert_eq!(engine.text(), uuid_text);
        assert_eq!(engine.version(), copy_version);
        let copied = shell.tools().unwrap().last_output().unwrap();
        let copied_lines: Vec<&str> = copied.lines().collect();
        assert_eq!(copied_lines.len(), 3);
        for line in copied_lines {
            assert_eq!(line.len(), 36);
            assert_uuid_v4(line);
        }
        assert_eq!(
            engine.text(),
            uuid_text,
            "copy-only left the document alone"
        );
        activate(&window, "win.uuid-insert");
        assert_ne!(engine.text(), uuid_text);
        activate(&window, "win.undo");
        assert_eq!(engine.text(), uuid_text);

        assert!(engine.view().is_focus());
        assert!(engine.buffer().is_highlight_syntax());
        assert_eq!(fs::read(&source_path).unwrap(), source_bytes);
        window.destroy();
        drop(shell);
    });
}

// ---------------------------------------------------------------------------
// Local JWT inspection and checksums (published vectors, clear labels).
// ---------------------------------------------------------------------------

#[test]
fn t078_live_local_token_and_checksum_tools() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("token-checksum");
        let profile = scratch.path("profile");
        let (window, shell) = live_shell(&profile);
        let tab = shell
            .open_path(&scratch.write("doc.txt", b"abc\n"))
            .unwrap();

        // ---- JWT local inspection is read-only and labelled unverified ----
        let token = synthetic_jwt();
        let token_doc = format!("before\n{token}\nafter");
        tab.engine().load(&token_doc);
        let range = select_needle(&tab, &token_doc, &token);
        let version_before = tab.engine().version();
        // Flush a clean state baseline before inspecting the synthetic token.
        if let Some(runtime) = shell.session() {
            runtime.flush(shell.tabs()).unwrap();
        }
        let token_file = scratch.write("token.txt", token_doc.as_bytes());
        let token_bytes = fs::read(&token_file).unwrap();
        activate(&window, "win.jwt-inspect");
        let tools = shell.tools().unwrap();
        assert_eq!(tab.engine().text(), token_doc);
        assert_eq!(tab.engine().version(), version_before);
        assert_eq!(tab.engine().selection(), Some(range));
        assert_eq!(tab.engine().language(), None);
        assert!(!tab.engine().buffer().is_modified());
        assert_eq!(fs::read(&token_file).unwrap(), token_bytes);
        assert!(tools.output_heading().unwrap().contains("Unverified"));
        let body = tools.output_text().unwrap();
        assert!(body.contains("Verification: not performed"));
        assert!(body.contains("Header (unverified):"));
        assert!(body.contains("Payload (unverified):"));
        assert!(body.contains("synthetic-user"));
        let status = shell.status_label().text();
        assert!(status.contains("unverified"));
        assert!(!status.contains(token.as_str()));
        assert!(!status.contains("synthetic-user"));
        assert!(!status.contains("HS256"));
        assert!(tab.engine().view().is_focus());

        // Nothing from the token or decoded contents was written to the
        // profile (state, journal, logs or backups).
        if let Some(runtime) = shell.session() {
            runtime.flush(shell.tabs()).unwrap();
        }
        pump();
        for path in directory_files(&profile) {
            let bytes = fs::read(&path).unwrap_or_default();
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(token.as_str()),
                "token leaked into {}",
                path.display()
            );
            assert!(
                !text.contains("synthetic-user"),
                "decoded claim leaked into {}",
                path.display()
            );
            assert!(
                !text.contains("HS256"),
                "decoded header leaked into {}",
                path.display()
            );
        }

        // Malformed token never edits or leaks the token into status.
        tab.engine().load("not.a.jwt");
        let malformed_version = tab.engine().version();
        activate(&window, "win.jwt-inspect");
        assert!(shell.status_label().text().contains("Inspect JWT"));
        assert_eq!(tab.engine().version(), malformed_version);
        assert_eq!(tab.engine().text(), "not.a.jwt");

        // ---- Checksums: published vectors and selection scope ----
        let checksum_text = "önce\r\nabc\r\nsonra";
        tab.engine().load(checksum_text);
        select_needle(&tab, checksum_text, "abc");
        let checksum_version = tab.engine().version();
        activate_target(&window, "win.checksum", "text-sha256");
        let tools = shell.tools().unwrap();
        let heading = tools.output_heading().unwrap();
        assert!(heading.contains("Editor text (UTF-8 bytes)"));
        assert!(heading.contains("selection"));
        let body = tools.output_text().unwrap();
        assert!(body.contains("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
        assert!(body.contains("352441c2"));
        assert_eq!(tab.engine().text(), checksum_text);
        assert_eq!(tab.engine().version(), checksum_version);
        assert_eq!(
            tab.engine().selection(),
            Some(checksum_text.find("abc").unwrap()..checksum_text.find("abc").unwrap() + 3)
        );
        assert!(tab.engine().view().is_focus());

        // Another published CRC-32 vector on the whole document.
        tab.engine().load("123456789");
        activate(&window, "win.checksum-editor-crc32");
        let body = shell.tools().unwrap().output_text().unwrap();
        assert!(body.contains("cbf43926"));
        assert!(body.contains("whole input"));
        assert_eq!(tab.engine().text(), "123456789");

        // Editor text versus raw file bytes labels are explicit and exact.
        let bom_path = scratch.write("bom-abc.txt", b"\xEF\xBB\xBFabc\r\n");
        let bom_tab = shell.open_path(&bom_path).unwrap();
        assert_eq!(bom_tab.engine().text(), "abc\r\n");
        let bom_bytes = fs::read(&bom_path).unwrap();
        activate(&window, "win.checksum-file-sha256");
        let tools = shell.tools().unwrap();
        assert!(tools.output_heading().unwrap().contains("Raw file bytes"));
        let raw_digest = rustpad_tools::checksum::sha256_hex(&bom_bytes);
        assert!(tools.output_text().unwrap().contains(&raw_digest));
        assert_eq!(bom_tab.engine().text(), "abc\r\n");
        activate(&window, "win.checksum-editor-sha256");
        let tools = shell.tools().unwrap();
        assert!(tools
            .output_heading()
            .unwrap()
            .contains("Editor text (UTF-8 bytes)"));
        let editor_digest = rustpad_tools::checksum::sha256_hex("abc\r\n".as_bytes());
        assert!(tools.output_text().unwrap().contains(&editor_digest));
        assert_ne!(raw_digest, editor_digest);
        assert_eq!(fs::read(&bom_path).unwrap(), bom_bytes);
        assert_eq!(fs::read(scratch.path("doc.txt")).unwrap(), b"abc\n");
        window.destroy();
        drop(shell);
    });
}

// ---------------------------------------------------------------------------
// Real Tools menu reachability, shortcut uniqueness, permissions, focus and
// unchanged default highlighting/formatting.
// ---------------------------------------------------------------------------

#[test]
fn t078_live_tools_menu_and_permissions() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("menu-permissions");
        let profile = scratch.path("profile");
        let docs = scratch.path("docs");
        fs::create_dir_all(&docs).unwrap();
        let perm_path = scratch.write("docs/perm.sql", b"select b,a from t\nwhere x = 1\n");
        let json_path = scratch.write("docs/data.json", b"{\"a\":[1,2]}\n");
        let token_path = scratch.write("docs/token.txt", synthetic_jwt().as_bytes());
        let perm_bytes = fs::read(&perm_path).unwrap();
        let json_bytes = fs::read(&json_path).unwrap();
        let token_bytes = fs::read(&token_path).unwrap();
        let files_before = directory_files(&docs);

        let (window, shell) = live_shell(&profile);
        let registry = shell.registry();

        // ---- Real menu entries reachable, including parameterized actions ----
        let mut entries = Vec::new();
        collect_menu(shell.menu_model().upcast_ref(), &mut entries);
        let has = |action: &str, target: Option<&str>| {
            entries.iter().any(|(item_action, item_target, _)| {
                item_action.as_str() == action && item_target.as_deref() == target
            })
        };
        for action in [
            "win.pretty-print",
            "win.minify",
            "win.validate",
            "win.sql-format",
            "win.sql-minify",
            "win.sql-validate",
            "win.sort-lines-ascending",
            "win.sort-lines-descending",
            "win.remove-duplicate-lines",
            "win.remove-blank-lines",
            "win.base64-encode",
            "win.base64-decode",
            "win.url-encode-component",
            "win.url-encode-form",
            "win.url-decode-component",
            "win.url-decode-form",
            "win.timestamp-epoch-to-timestamp",
            "win.timestamp-timestamp-to-epoch",
            "win.timestamp-options",
            "win.uuid-insert",
            "win.uuid-copy",
            "win.checksum-editor-sha256",
            "win.checksum-editor-crc32",
            "win.checksum-file-sha256",
            "win.checksum-file-crc32",
            "win.jwt-inspect",
            "win.json-tree",
            "win.diff-tabs",
            "win.compare-external",
            "win.filter-log",
        ] {
            assert!(has(action, None), "missing Tools menu entry {action}");
            assert!(
                shell
                    .actions()
                    .lookup_action(action.trim_start_matches("win."))
                    .is_some(),
                "missing GAction {action}"
            );
        }
        for (action, target) in [
            ("win.url-encode", "component"),
            ("win.url-decode", "form"),
            ("win.checksum", "text-sha256"),
            ("win.checksum", "file-crc32"),
            ("win.timestamp-convert", "epoch-milliseconds-utc"),
            ("win.timestamp-convert", "epoch:seconds:+03:00"),
            ("win.uuid-batch", "insert-5"),
        ] {
            assert!(
                has(action, Some(target)),
                "missing parameterized menu entry {action}::{target}"
            );
        }
        // Follow Log submenu carries the Filter Log entry point.
        assert!(entries.iter().any(|(action, _, label)| {
            action.as_str() == "win.filter-log" && label.replace('_', "").contains("Filter Log")
        }));
        let follow_menu = find_submenu(shell.menu_model().upcast_ref(), "Follow Log")
            .expect("Tools > Follow Log submenu is present");
        let mut follow_entries = Vec::new();
        collect_menu(&follow_menu, &mut follow_entries);
        assert!(
            follow_entries.iter().any(|(action, target, label)| {
                action == "win.filter-log"
                    && target.is_none()
                    && label.replace('_', "").contains("Filter Log")
            }),
            "Tools > Follow Log submenu must expose Filter Log"
        );

        // ---- No duplicate shortcuts and no shadowed v0.1/native keys ----
        assert!(registry.conflicts().is_empty());
        let mut normalized = std::collections::HashSet::new();
        for (action, accel) in registry.shell_accelerators() {
            let key = rustpad_app::shell::normalize_accel(accel)
                .unwrap_or_else(|| panic!("invalid accelerator {accel} for {action}"));
            assert!(normalized.insert(key.clone()), "duplicate shortcut {key}");
        }
        // The shortcut controller itself has no duplicate triggers.
        let controller = shell.shortcuts();
        let mut triggers = std::collections::HashSet::new();
        for index in 0..controller.n_items() {
            let Some(shortcut) = controller
                .item(index)
                .and_then(|item| item.downcast::<gtk::Shortcut>().ok())
            else {
                continue;
            };
            if let Some(trigger) = shortcut.trigger() {
                let text = trigger.to_str();
                assert!(
                    triggers.insert(text.clone()),
                    "duplicate GTK shortcut trigger {text}"
                );
            }
        }
        // Original v0.1 format actions keep their names and accelerators.
        for (keys, action) in [
            ("<Control><Alt>f", "pretty-print"),
            ("<Control><Alt>m", "minify"),
            ("<Control><Alt>v", "validate"),
            ("<Control><Alt>s", "sql-format"),
            ("<Control><Alt>p", "json-tree"),
            ("<Control><Alt><Shift>l", "filter-log"),
        ] {
            assert_eq!(registry.resolve(keys).unwrap().action, action, "{keys}");
        }
        for native in ["<Control>z", "<Control>a", "<Control>c", "<Control>v"] {
            assert!(
                registry.resolve(native).is_some_and(|spec| {
                    matches!(spec.binding, rustpad_app::shell::Binding::Native(_))
                }),
                "{native} must stay native"
            );
        }

        // ---- Default highlighting and v0.1 formatting unchanged ----
        let default_tab = shell.current().unwrap();
        assert!(default_tab.engine().buffer().is_highlight_syntax());
        assert_eq!(default_tab.engine().language(), None);
        let tab = shell.open_path(&perm_path).unwrap();
        let json_tab = shell.open_path(&json_path).unwrap();
        shell.show_tab(&json_tab);
        pump();
        assert_eq!(json_tab.engine().language(), Some(Language::Json));
        assert!(json_tab.engine().buffer().is_highlight_syntax());
        activate(&window, "win.pretty-print");
        assert_eq!(
            json_tab.engine().text(),
            "{\n  \"a\": [\n    1,\n    2\n  ]\n}\n"
        );
        assert_eq!(json_tab.engine().language(), Some(Language::Json));
        assert!(json_tab.engine().buffer().is_highlight_syntax());
        activate(&window, "win.undo");
        assert_eq!(json_tab.engine().text(), "{\"a\":[1,2]}\n");
        activate(&window, "win.validate");
        assert!(shell.status_label().text().contains("Valid JSON"));

        // ---- Read-only: read-only tools stay available, mutating tools refuse ----
        shell.show_tab(&tab);
        pump();
        activate(&window, "win.toggle-read-only");
        assert!(tab.is_read_only());
        assert!(!tab.engine().view().is_editable());
        let read_only_version = tab.engine().version();
        let read_only_text = tab.engine().text();
        for action in [
            "win.sql-format",
            "win.sql-minify",
            "win.sort-lines-ascending",
            "win.sort-lines-descending",
            "win.remove-duplicate-lines",
            "win.remove-blank-lines",
            "win.base64-encode",
            "win.base64-decode",
            "win.url-encode-component",
            "win.url-encode-form",
            "win.url-decode-component",
            "win.url-decode-form",
            "win.timestamp-epoch-to-timestamp",
            "win.timestamp-timestamp-to-epoch",
            "win.uuid-insert",
        ] {
            shell.status_label().set_text("");
            activate(&window, action);
            assert!(
                shell.status_label().text().contains("read-only"),
                "{action} did not refuse a read-only document: {}",
                shell.status_label().text()
            );
            assert_eq!(tab.engine().text(), read_only_text, "{action}");
            assert_eq!(tab.engine().version(), read_only_version, "{action}");
            assert!(tab.engine().view().is_focus(), "{action} refocused editor");
        }
        activate_target(&window, "win.uuid-batch", "insert:3:simple:newline");
        assert!(shell.status_label().text().contains("read-only"));
        assert_eq!(tab.engine().text(), read_only_text);

        // Validation, checksums, UUID copy, JSON tree, diff, filter and JWT are
        // read-only tools and remain available on the protected document.
        activate(&window, "win.sql-validate");
        assert!(!shell.status_label().text().contains("read-only"));
        activate(&window, "win.checksum-editor-sha256");
        assert!(shell.tools().unwrap().output_heading().is_some());
        assert!(!shell.status_label().text().contains("read-only"));
        activate(&window, "win.uuid-copy");
        assert!(shell.status_label().text().contains("Copied 1 UUID"));
        assert_eq!(tab.engine().text(), read_only_text);

        // Source previews also stay available on a read-only JSON document.
        shell.show_tab(&json_tab);
        pump();
        activate(&window, "win.toggle-read-only");
        assert!(json_tab.is_read_only());
        let json_version = json_tab.engine().version();
        activate(&window, "win.json-tree");
        let tools = shell.tools().unwrap();
        assert!(tools.json_tree_preview().is_some());
        assert_eq!(json_tab.engine().text(), "{\"a\":[1,2]}\n");
        assert_eq!(json_tab.engine().version(), json_version);
        activate(&window, "win.diff-tabs");
        assert!(tools.last_diff().is_some());
        activate(&window, "win.filter-log");
        assert!(tools.filter_preview().is_some());
        activate(&window, "win.compare-external");
        activate(&window, "win.toggle-read-only");
        assert!(!json_tab.is_read_only());

        // JWT inspection on a read-only synthetic token file.
        let token_tab = shell.open_path(&token_path).unwrap();
        shell.show_tab(&token_tab);
        pump();
        activate(&window, "win.toggle-read-only");
        assert!(token_tab.is_read_only());
        activate(&window, "win.jwt-inspect");
        assert!(tools.output_heading().unwrap().contains("Unverified"));
        assert_eq!(
            token_tab.engine().text(),
            std::str::from_utf8(&token_bytes).unwrap()
        );
        activate(&window, "win.toggle-read-only");
        assert!(!token_tab.is_read_only());

        // Toggle the protected SQL tab back to editable.
        shell.show_tab(&tab);
        pump();
        activate(&window, "win.toggle-read-only");
        assert!(!tab.is_read_only());
        assert!(tab.engine().view().is_editable());

        // No unexpected writes in the document directory and no state change
        // from the read-only tools.
        assert_eq!(fs::read(&perm_path).unwrap(), perm_bytes);
        assert_eq!(fs::read(&json_path).unwrap(), json_bytes);
        assert_eq!(fs::read(&token_path).unwrap(), token_bytes);
        assert_eq!(directory_files(&docs), files_before);
        assert!(tab.engine().view().is_focus());
        window.destroy();
        drop(shell);
    });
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

fn first_text_view(widget: &gtk::Widget) -> Option<gtk::TextView> {
    if let Ok(view) = widget.clone().downcast::<gtk::TextView>() {
        return Some(view);
    }
    let mut child = widget.first_child();
    while let Some(current) = child {
        if let Some(found) = first_text_view(&current) {
            return Some(found);
        }
        child = current.next_sibling();
    }
    None
}

// ---------------------------------------------------------------------------
// T078 live regressions: JSON tree expansion, diff navigation/source links,
// log highlight tags, timestamp controls and read-only preview cleanup.
// ---------------------------------------------------------------------------

#[test]
fn t078_live_json_tree_expands_nested_nodes() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("json-expand");
        let profile = scratch.path("profile");
        let json_text = "{\n  \"outer\": {\n    \"inner\": [1, 2],\n    \"label\": \"nested value\"\n  },\n  \"tail\": true\n}\n";
        let json_path = scratch.write("nested.json", json_text.as_bytes());
        let (window, shell) = live_shell(&profile);
        let tab = shell.open_path(&json_path).unwrap();
        let original_version = tab.engine().version();
        activate(&window, "win.json-tree");
        let tools = shell.tools().unwrap();
        let preview = tools.json_tree_preview().expect("JSON tree window opened");

        let find_row = |needle: &str| {
            (0..preview.row_count()).find(|index| {
                preview
                    .row_label(*index)
                    .is_some_and(|label| label.contains(needle))
            })
        };
        let outer = find_row("\"outer\"").expect("outer node row");
        assert!(preview.row_toggle(outer).is_some());
        assert_eq!(preview.row_expanded(outer), Some(false));
        assert!(find_row("\"inner\"").is_none(), "nested node starts hidden");
        let initial_rows = preview.row_count();

        preview.row_toggle(outer).unwrap().emit_clicked();
        pump();
        assert!(preview.row_count() > initial_rows);
        assert_eq!(preview.row_expanded(outer), Some(true));
        let inner = find_row("\"inner\"").expect("inner node row after expanding");
        assert!(preview.row_toggle(inner).is_some());
        preview.row_toggle(inner).unwrap().emit_clicked();
        pump();
        let first_item = find_row("[0]").expect("nested array item row");
        assert!(preview.row_toggle(first_item).is_none());
        preview.row_button(first_item).unwrap().emit_clicked();
        pump();
        let value_start = json_text.find('1').unwrap();
        assert_eq!(
            tab.engine().selection(),
            Some(value_start..value_start + 1),
            "expanded nested node selects its exact source range"
        );
        assert!(shell.status_label().text().contains("Selected JSON node"));
        assert_eq!(tab.engine().text(), json_text);
        assert_eq!(tab.engine().version(), original_version);

        // Collapsing works from the visible toggle controls as well.
        let inner = find_row("\"inner\"").expect("inner row still visible");
        preview.row_toggle(inner).unwrap().emit_clicked();
        pump();
        assert!(find_row("[0]").is_none());
        let outer = find_row("\"outer\"").expect("outer row still visible");
        preview.row_toggle(outer).unwrap().emit_clicked();
        pump();
        assert!(find_row("\"inner\"").is_none());
        assert_eq!(preview.row_count(), initial_rows);
        preview.window().destroy();
        window.destroy();
        drop(shell);
    });
}

#[test]
fn t078_live_diff_navigation_links_source() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("diff-navigation");
        let profile = scratch.path("profile");
        let (window, shell) = live_shell(&profile);
        let left = shell.current().unwrap();
        left.engine().load("alpha\nbeta\ngamma\n");
        let right = shell.new_tab();
        right.engine().load("alpha\nBETA\ngamma\ndelta\n");
        let left_text = left.engine().text();
        let right_text = right.engine().text();
        shell.show_tab(&left);
        pump();
        activate(&window, "win.diff-tabs");
        let tools = shell.tools().unwrap();
        let preview = tools.diff_preview().expect("diff preview opened");
        let model = tools.last_diff().expect("diff model retained");
        assert_eq!(model.change_count(), 2);
        assert_eq!(preview.current_change(), None);

        preview.next_button().emit_clicked();
        pump();
        assert_eq!(preview.current_change(), Some(0));
        assert!(preview.change_status_text().contains("Change 1 of 2"));
        preview.next_button().emit_clicked();
        pump();
        assert_eq!(preview.current_change(), Some(1));
        preview.next_button().emit_clicked();
        pump();
        assert_eq!(preview.current_change(), Some(1));
        preview.previous_button().emit_clicked();
        pump();
        assert_eq!(preview.current_change(), Some(0));

        let changed_row = (0..preview.row_count())
            .find(|index| {
                preview
                    .row_text(*index)
                    .is_some_and(|text| text.contains("beta") && text.contains("BETA"))
            })
            .expect("modified diff row");
        let left_range = model.rows[changed_row].left.as_ref().unwrap().range.clone();
        let right_range = model.rows[changed_row]
            .right
            .as_ref()
            .unwrap()
            .range
            .clone();
        assert_eq!(&left_text[left_range.clone()], "beta");
        assert_eq!(&right_text[right_range.clone()], "BETA");

        preview
            .source_link(changed_row, rustpad_tools::diff::DiffSide::Left)
            .expect("left source link")
            .emit_clicked();
        pump();
        assert_eq!(shell.current().unwrap().id(), left.id());
        assert_eq!(left.engine().selection(), Some(left_range));

        preview
            .source_link(changed_row, rustpad_tools::diff::DiffSide::Right)
            .expect("right source link")
            .emit_clicked();
        pump();
        assert_eq!(shell.current().unwrap().id(), right.id());
        assert_eq!(right.engine().selection(), Some(right_range));
        assert_eq!(left.engine().text(), left_text);
        assert_eq!(right.engine().text(), right_text);

        // A changed document revision rejects the stale source jump.
        let edited_right = "alpha\nBETA\ngamma\ndelta\nchanged\n";
        append_user_edit(&right, "changed\n");
        right.engine().select(0..1).unwrap();
        let kept_selection = right.engine().selection();
        let kept_version = right.engine().version();
        preview
            .source_link(changed_row, rustpad_tools::diff::DiffSide::Right)
            .unwrap()
            .emit_clicked();
        pump();
        assert_eq!(right.engine().selection(), kept_selection);
        assert_eq!(right.engine().version(), kept_version);
        assert_eq!(right.engine().text(), edited_right);
        assert!(shell
            .status_label()
            .text()
            .contains("changed since the comparison"));

        // A source revision can also change after the click, while GTK is
        // finishing the tab switch. Leave the user's new selection intact.
        preview
            .source_link(changed_row, rustpad_tools::diff::DiffSide::Left)
            .unwrap()
            .emit_clicked();
        append_user_edit(&left, "changed\n");
        left.engine().select(0..1).unwrap();
        let kept_left_selection = left.engine().selection();
        let kept_left_version = left.engine().version();
        pump();
        assert_eq!(left.engine().selection(), kept_left_selection);
        assert_eq!(left.engine().version(), kept_left_version);
        assert!(shell
            .status_label()
            .text()
            .contains("changed since the comparison"));

        preview
            .source_link(changed_row, rustpad_tools::diff::DiffSide::Left)
            .unwrap()
            .emit_clicked();
        pump();
        assert_eq!(left.engine().selection(), kept_left_selection);
        assert_eq!(left.engine().version(), kept_left_version);
        assert!(shell
            .status_label()
            .text()
            .contains("changed since the comparison"));

        // A closed source tab rejects the jump as well.
        let right_id = right.id();
        assert!(shell.tabs().close(right_id));
        pump();
        preview
            .source_link(changed_row, rustpad_tools::diff::DiffSide::Right)
            .unwrap()
            .emit_clicked();
        pump();
        assert!(shell.status_label().text().contains("closed"));
        preview.window().destroy();
        window.destroy();
        drop(shell);
    });
}

#[test]
fn t078_live_log_filter_highlights_matches() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("log-highlights");
        let profile = scratch.path("profile");
        let source = "λ INFO café ERROR one\r\nDEBUG skipped\r\nİkinci ERROR 😀\r\n";
        let log_path = scratch.write("app.log", source.as_bytes());
        let log_bytes = fs::read(&log_path).unwrap();
        let (window, shell) = live_shell(&profile);
        let tab = shell.open_path(&log_path).unwrap();
        let original_version = tab.engine().version();
        activate(&window, "win.filter-log");
        let tools = shell.tools().unwrap();
        let filter = tools.filter_preview().expect("filter preview opened");

        filter.apply_patterns("ERROR", "DEBUG", false);
        pump();
        assert_eq!(filter.visible_line_count(), 2);
        let numbered = filter.preview_text();
        assert_eq!(
            numbered,
            "1: λ INFO café ERROR one\r\n3: İkinci ERROR 😀\r\n"
        );
        let tag = filter.highlight_tag();
        let buffer = filter.preview_view().buffer();
        let ranges = tagged_ranges(&buffer, &tag, &numbered);
        assert_eq!(ranges.len(), 2);
        for range in &ranges {
            assert_eq!(&numbered[range.clone()], "ERROR");
        }
        let first = numbered.find("ERROR").unwrap();
        let second = numbered.rfind("ERROR").unwrap();
        assert_eq!(ranges, vec![first..first + 5, second..second + 5]);
        assert_eq!(tab.engine().text(), source);
        assert_eq!(tab.engine().version(), original_version);
        assert_eq!(fs::read(&log_path).unwrap(), log_bytes);

        // Invalid regex keeps the previous text, tags and source untouched.
        filter.apply_patterns("ERROR(", "", true);
        pump();
        assert!(filter.status_text().contains("Invalid filter"));
        assert_eq!(filter.visible_line_count(), 2);
        assert_eq!(filter.preview_text(), numbered);
        assert_eq!(tagged_ranges(&buffer, &tag, &numbered), ranges);
        assert_eq!(tab.engine().text(), source);
        assert_eq!(tab.engine().version(), original_version);

        // Clearing removes the match tags but leaves the source unchanged.
        filter.clear_filter();
        pump();
        let cleared = filter.preview_text();
        assert_eq!(
            cleared,
            "1: λ INFO café ERROR one\r\n2: DEBUG skipped\r\n3: İkinci ERROR 😀\r\n"
        );
        assert!(tagged_ranges(&buffer, &tag, &cleared).is_empty());
        assert_eq!(tab.engine().text(), source);
        assert_eq!(tab.engine().version(), original_version);
        assert_eq!(fs::read(&log_path).unwrap(), log_bytes);
        filter.window().destroy();
        window.destroy();
        drop(shell);
    });
}

#[test]
fn t078_live_timestamp_offset_and_units() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("timestamp-controls");
        let profile = scratch.path("profile");
        let original = "when: 1700000000 end\n";
        let timestamp_path = scratch.write("timestamps.txt", original.as_bytes());
        let timestamp_bytes = fs::read(&timestamp_path).unwrap();
        let (window, shell) = live_shell(&profile);
        let tab = shell.open_path(&timestamp_path).unwrap();
        let engine = tab.engine();

        select_needle(&tab, original, "1700000000");
        let original_version = engine.version();
        activate(&window, "win.timestamp-epoch-to-timestamp");
        assert!(shell.status_label().text().contains("ambiguous"));
        assert_eq!(engine.text(), original);
        assert_eq!(engine.version(), original_version);
        let tools = shell.tools().unwrap();
        let controls = tools
            .timestamp_preview()
            .expect("ambiguous conversion opens visible timestamp controls");
        assert!(controls.window().is_visible());
        assert!(controls.status_text().to_lowercase().contains("ambiguous"));
        assert!(!engine.buffer().can_undo());

        // Explicit seconds plus fixed UTC +03:00 from the visible controls.
        controls.unit_dropdown().set_selected(1);
        controls.zone_dropdown().set_selected(1);
        controls.offset_entry().set_text("+03:00");
        controls.convert_button().emit_clicked();
        pump();
        let expected = "when: 2023-11-15T01:13:20+03:00 end\n";
        assert_eq!(engine.text(), expected);
        assert!(controls.status_text().contains("converted"));
        assert!(engine.view().is_focus());
        activate(&window, "win.undo");
        assert_eq!(engine.text(), original);
        assert!(
            !engine.buffer().can_undo(),
            "timestamp conversion is one Undo"
        );

        // Invalid fixed offsets are rejected without changing the document.
        select_needle(&tab, original, "1700000000");
        let kept_version = engine.version();
        controls.unit_dropdown().set_selected(1);
        controls.zone_dropdown().set_selected(1);
        controls.offset_entry().set_text("+25:00");
        controls.convert_button().emit_clicked();
        pump();
        assert!(controls.status_text().contains("invalid fixed UTC offset"));
        assert_eq!(engine.text(), original);
        assert_eq!(engine.version(), kept_version);
        assert!(!engine.buffer().can_undo());

        // Explicit milliseconds with UTC from the same visible controls.
        controls.unit_dropdown().set_selected(2);
        controls.zone_dropdown().set_selected(0);
        controls.convert_button().emit_clicked();
        pump();
        assert_eq!(engine.text(), "when: 1970-01-20T16:13:20.000Z end\n");
        activate(&window, "win.undo");
        assert_eq!(engine.text(), original);

        // Timestamp to epoch can assume a fixed offset for a naive timestamp.
        let naive = "2023-11-15T01:13:20";
        engine.load(naive);
        select_needle(&tab, naive, naive);
        controls.direction_dropdown().set_selected(1);
        controls.unit_dropdown().set_selected(1);
        controls.zone_dropdown().set_selected(1);
        controls.offset_entry().set_text("+03:00");
        controls.convert_button().emit_clicked();
        pump();
        assert_eq!(engine.text(), "1700000000");
        activate(&window, "win.undo");
        assert_eq!(engine.text(), naive);
        assert_eq!(fs::read(&timestamp_path).unwrap(), timestamp_bytes);
        controls.window().destroy();
        window.destroy();
        drop(shell);
    });
}

#[test]
fn t078_live_output_preview_clears_on_close() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("preview-close");
        let profile = scratch.path("profile");
        let (window, shell) = live_shell(&profile);
        let tab = shell.current().unwrap();
        let token = synthetic_jwt();
        let token_doc = format!("before\n{token}\nafter");
        tab.engine().load(&token_doc);
        select_needle(&tab, &token_doc, &token);
        activate(&window, "win.jwt-inspect");
        let tools = shell.tools().unwrap();
        assert!(tools
            .output_text()
            .expect("JWT preview body")
            .contains("synthetic-user"));
        let preview_window = tools.output_window().expect("generic preview window");
        assert!(preview_window.is_visible());
        let preview_view =
            first_text_view(preview_window.upcast_ref::<gtk::Widget>()).expect("preview text view");

        preview_window.close();
        pump();
        assert!(!preview_window.is_visible());
        assert!(tools.output_text().is_none());
        assert!(tools.last_output().is_none());
        assert!(tools.output_heading().is_none());
        let buffer = preview_view.buffer();
        assert!(
            buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), true)
                .is_empty(),
            "closing the preview clears the claims held by its buffer"
        );

        // Reopening reuses the viewer with fresh content and no stale claims.
        activate(&window, "win.uuid-copy");
        let reopened = tools.output_window().expect("reopened preview window");
        assert!(reopened.is_visible());
        let reopened_view =
            first_text_view(reopened.upcast_ref::<gtk::Widget>()).expect("reopened text view");
        let reopened_buffer = reopened_view.buffer();
        let reopened_text = reopened_buffer
            .text(
                &reopened_buffer.start_iter(),
                &reopened_buffer.end_iter(),
                true,
            )
            .to_string();
        assert!(!reopened_text.contains("synthetic-user"));
        assert!(!reopened_text.contains("HS256"));
        assert!(!reopened_text.trim().is_empty());
        assert!(tools.output_heading().unwrap().contains("UUID v4"));
        assert_eq!(tools.output_text().unwrap(), reopened_text);
        reopened.close();
        pump();
        assert!(tools.output_text().is_none());
        assert!(reopened_buffer
            .text(
                &reopened_buffer.start_iter(),
                &reopened_buffer.end_iter(),
                true
            )
            .is_empty());
        window.destroy();
        drop(shell);
    });
}
#[test]
fn t078_live_diff_keeps_large_previews_bounded() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("large-tab-diff");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let left = shell.current().unwrap();
        let original = "common\n".repeat(420);
        left.engine().load(&original);
        let right = shell.new_tab();
        let first = "common\n".repeat(410);
        let changed = format!("{first}adjusted\n{}", "common\n".repeat(9));
        right.engine().load(&changed);
        shell.show_tab(&left);
        activate(&window, "win.diff-tabs");
        let preview = shell.tools().unwrap().diff_preview().unwrap();

        assert_eq!(preview.row_count(), 420);
        assert!(preview.left_source_button(199).is_some());
        assert!(preview.left_source_button(200).is_none());
        assert_eq!(preview.page_text(), "Rows 1–200 of 420");
        preview.next_page_button().emit_clicked();
        assert_eq!(preview.page_text(), "Rows 201–400 of 420");
        assert!(preview.left_source_button(0).is_none());
        assert!(preview.left_source_button(200).is_some());
        preview.previous_page_button().emit_clicked();
        assert_eq!(preview.page_text(), "Rows 1–200 of 420");

        preview.next_button().emit_clicked();
        assert_eq!(preview.page_text(), "Rows 411–420 of 420");
        let source = preview.right_source_button(410).unwrap();
        source.emit_clicked();
        pump();
        assert_eq!(
            right.engine().selection(),
            Some(first.len()..first.len() + "adjusted".len())
        );
        assert_eq!(left.engine().text(), original);
        assert_eq!(right.engine().text(), changed);
        window.destroy();
    });
}
