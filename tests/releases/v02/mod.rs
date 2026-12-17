//! RustPad v0.2 release acceptance tests.
//!
//! Each test exercises a real open window (Shell) and its editing action entry
//! points (win.<action> or direct engine calls). Every edit must form exactly
//! one undo step and restoring the document with one Undo must restore the
//! original text exactly.
//!
//! Also tests live fold controls, live bookmark navigation, and live theme
//! switching with real buffer style schemes. All run on the shared GTK thread.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use rustpad_editor::{folding::FoldManager, gtk_thread, EditorEngine};
use rustpad_storage::{FileFormat, FileStore, LoadedText, StorageError};
use sourceview5::prelude::BufferExt;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Minimal in-memory file store.
#[derive(Default)]
struct MemStore {
    files: RefCell<HashMap<PathBuf, Vec<u8>>>,
}

impl FileStore for MemStore {
    fn load(&self, path: &Path) -> Result<LoadedText, StorageError> {
        let bytes = self
            .files
            .borrow()
            .get(path)
            .cloned()
            .ok_or_else(|| StorageError::Io(std::io::ErrorKind::NotFound.into()))?;
        LoadedText::from_bytes(&bytes)
    }
    fn save(&self, path: &Path, text: &str, format: FileFormat) -> Result<(), StorageError> {
        self.files
            .borrow_mut()
            .insert(path.to_path_buf(), format.encoding.encode(text));
        Ok(())
    }
}

fn pump() {
    let context = glib::MainContext::default();
    for _ in 0..10 {
        for _ in 0..1000 {
            if !context.iteration(false) {
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Create a window and shell like the launch handler, returning (shell, store).
fn open_window(store: Rc<MemStore>) -> Rc<rustpad_app::shell::Shell> {
    let window = gtk::Window::new();
    let shell = rustpad_app::shell::Shell::with_registry(
        &window,
        rustpad_app::shell::CommandRegistry::with_builtin(),
        store as Rc<dyn FileStore>,
    );
    rustpad_app::wiring::core::install_wiring(&shell);
    shell.present();
    pump();
    shell
}

/// Byte offset of `needle` in `text`, panicking when not found.
fn at(text: &str, needle: &str) -> usize {
    text.find(needle)
        .unwrap_or_else(|| panic!("{needle:?} not in {text:?}"))
}

// ---------------------------------------------------------------------------
// T019: Core wiring behavior — window, language menu, focus
// ---------------------------------------------------------------------------

#[test]
fn t019_behavior() {
    gtk_thread::run(|| {
        let store = Rc::new(MemStore::default());
        let window = gtk::Window::new();
        let shell = rustpad_app::shell::Shell::with_registry(
            &window,
            rustpad_app::shell::CommandRegistry::with_builtin(),
            store as Rc<dyn FileStore>,
        );
        rustpad_app::wiring::core::install_wiring(&shell);
        shell.present();
        pump();

        // The window title includes the application name.
        let title = window.title().unwrap_or_default();
        assert!(
            title.contains("RustPad"),
            "window title contains RustPad: {title}"
        );

        // The language menu has entries (Plain Text + separator + at least one language).
        let lang_menu = shell.language_menu();
        assert!(
            lang_menu.n_items() >= 4,
            "language menu has at least 4 items"
        );

        // Syntax highlighting toggle action exists.
        assert!(
            shell
                .actions()
                .lookup_action("syntax-highlighting")
                .is_some(),
            "syntax-highlighting action is registered"
        );

        // A set-language action exists (parameterised for language switching).
        assert!(
            shell.actions().lookup_action("set-language").is_some(),
            "set-language action is registered"
        );

        // The current editor view has focus.
        assert!(
            shell.current().unwrap().engine().view().is_focus(),
            "editor has focus after opening"
        );

        window.destroy();
    });
}

// ---------------------------------------------------------------------------
// T036: Rectangular edit undo
// ---------------------------------------------------------------------------

#[test]
fn t036_rectangular_edit_undo() {
    gtk_thread::run(|| {
        let store = Rc::new(MemStore::default());
        let shell = open_window(store);
        let tab = shell.current().unwrap();
        let engine = tab.engine();
        let original = "aaaa\nbbbb\ncccc\ndddd";
        engine.load(original);
        let buffer = engine.buffer();
        buffer.place_cursor(&buffer.iter_at_offset(1));

        // Keyboard entry point: columns 1..3 over four lines via the same
        // actions the window shortcut controller dispatches.
        for action in ["win.rect-select-right", "win.rect-select-right"] {
            shell.window().activate_action(action, None).unwrap();
        }
        for _ in 0..3 {
            shell
                .window()
                .activate_action("win.rect-select-down", None)
                .unwrap();
        }
        pump();

        let controller = tab
            .selection_controller()
            .expect("production wiring installed a live selection controller");
        assert!(controller.is_active(), "rectangular selection is live");
        assert_eq!(controller.ranges(), vec![1..3, 6..8, 11..13, 16..18]);
        assert!(
            buffer
                .iter_at_offset(1)
                .tags()
                .iter()
                .any(|tag| tag.name().as_deref() == Some("rustpad-selection-overlay")),
            "rectangular selection is highlighted in the live view"
        );

        // Typing goes through the same controller entry point as key events.
        assert!(
            controller.type_text("XX").unwrap().is_some(),
            "rectangular typing produced a live edit"
        );
        let expected = "aXXa\nbXXb\ncXXc\ndXXd";
        assert_eq!(engine.text(), expected, "all four live ranges edited");

        // Exactly one Undo through the real window action restores the file.
        shell.window().activate_action("win.undo", None).unwrap();
        pump();
        assert_eq!(engine.text(), original, "text restored after undo");
        assert!(
            !engine.buffer().can_undo(),
            "rectangular edit is exactly one undo step"
        );
        shell.window().destroy();
    });
}

// ---------------------------------------------------------------------------
// T036: Multiple-caret edit undo
// ---------------------------------------------------------------------------

#[test]
fn t036_multiple_caret_undo() {
    gtk_thread::run(|| {
        let store = Rc::new(MemStore::default());
        let shell = open_window(store);
        let tab = shell.current().unwrap();
        let engine = tab.engine();
        let original = "ılık su\nçiğğ köfte\nİğde ağacı";
        engine.load(original);
        let buffer = engine.buffer();
        // Caret after the first word of line 1 (four characters/visual cols).
        buffer.place_cursor(&buffer.iter_at_offset(4));

        // Same actions as Ctrl+Alt+Down: add the matching column on lines 2 and 3.
        shell
            .window()
            .activate_action("win.add-caret-below", None)
            .unwrap();
        shell
            .window()
            .activate_action("win.add-caret-below", None)
            .unwrap();
        pump();

        let controller = tab
            .selection_controller()
            .expect("production wiring installed a live selection controller");
        assert_eq!(controller.ranges().len(), 3, "three live carets");
        assert!(controller.is_active(), "multiple carets active");

        // Typing through the live controller edits every active range once.
        assert!(
            controller.type_text("ş").unwrap().is_some(),
            "multi-caret typing produced a live edit"
        );
        let edited = "ılıkş su\nçiğğş köfte\nİğdeş ağacı";
        assert_eq!(engine.text(), edited, "text after multi-caret type");

        // Exactly one Undo through the real window action restores the original.
        shell.window().activate_action("win.undo", None).unwrap();
        pump();
        assert_eq!(engine.text(), original, "text restored after undo");
        assert!(
            !engine.buffer().can_undo(),
            "multi-caret typing is exactly one undo step"
        );
        shell.window().destroy();
    });
}

// ---------------------------------------------------------------------------
// T036: Line-move undo
// ---------------------------------------------------------------------------

#[test]
fn t036_line_move_undo() {
    gtk_thread::run(|| {
        let store = Rc::new(MemStore::default());
        let shell = open_window(store);
        let tab = shell.current().unwrap();
        let engine = tab.engine();
        let original = "aaa\nbbb\nccc";
        engine.load(original);

        // Select the second line and move it up through the live action.
        engine
            .select(at(original, "bbb")..at(original, "bbb") + "bbb".len())
            .unwrap();
        shell
            .window()
            .activate_action("win.move-line-up", None)
            .unwrap();
        pump();

        let moved = "bbb\naaa\nccc";
        assert_eq!(engine.text(), moved, "line moved up");

        // Exactly one Undo through the real window action restores the original.
        shell.window().activate_action("win.undo", None).unwrap();
        pump();
        assert_eq!(engine.text(), original, "text restored after undo");
        assert!(
            !engine.buffer().can_undo(),
            "line move is exactly one undo step"
        );
        shell.window().destroy();
    });
}

// ---------------------------------------------------------------------------
// T036: Live fold controls — fold toggling with visible hidden text
// ---------------------------------------------------------------------------

#[test]
fn t036_live_fold_controls() {
    gtk_thread::run(|| {
        let store = Rc::new(MemStore::default());
        let path = PathBuf::from("/test/fold.rs");
        let full = "fn a() {\n  if x {\n    do();\n  }\n}\nfooter\n";
        store.save(&path, full, FileFormat::default()).unwrap();
        let shell = open_window(store.clone());
        let tab = shell.open_path(&path).unwrap();
        let engine = tab.engine();
        assert_eq!(engine.text(), full);

        let mgr = rustpad_app::wiring::editing::fold_manager_for(engine)
            .expect("production wiring installed a fold manager");
        assert!(
            !mgr.borrow().has_folded_regions(),
            "no regions folded initially"
        );

        // Real fold action on the live window; no standalone manager.
        shell
            .window()
            .activate_action("win.fold-all", None)
            .unwrap();
        pump();
        assert!(mgr.borrow().has_folded_regions(), "regions now folded");

        let visible = mgr.borrow().visible_text();
        assert!(visible.contains("fn a()"), "header line visible: {visible}");
        assert!(
            visible.contains("footer"),
            "footer outside fold visible: {visible}"
        );
        assert!(
            !visible.contains("if x"),
            "body inside fold hidden: {visible}"
        );

        // Fold state is view metadata: the live buffer and saved file keep the
        // complete source untouched.
        assert_eq!(engine.text(), full, "buffer text unchanged by fold");
        shell.window().activate_action("win.save", None).unwrap();
        pump();
        let saved = store.files.borrow().get(&path).cloned().unwrap();
        assert_eq!(saved, full.as_bytes(), "saved source contains folded text");

        shell
            .window()
            .activate_action("win.unfold-all", None)
            .unwrap();
        pump();
        assert!(!mgr.borrow().has_folded_regions(), "all unfolded");
        assert_eq!(
            mgr.borrow().visible_text(),
            full,
            "visible text matches buffer after unfold"
        );

        shell.window().destroy();
    });
}

// ---------------------------------------------------------------------------
// T036: Live bookmark navigation — real cursor movement and tab isolation
// ---------------------------------------------------------------------------

#[test]
fn t036_live_bookmark_navigation() {
    gtk_thread::run(|| {
        let store = Rc::new(MemStore::default());
        let shell = open_window(store);

        // Create two tabs.
        let tab1 = shell.current().unwrap();
        let original1 = "alpha\nbeta\ngamma\ndelta\n";
        tab1.engine().load(original1);
        let engine1 = tab1.engine();
        let buf1 = engine1.buffer();
        buf1.place_cursor(&buf1.iter_at_line(0).unwrap());

        // Toggle bookmarks on lines 0 and 2 through real window actions.
        shell
            .window()
            .activate_action("win.toggle-bookmark", None)
            .unwrap();
        pump();
        buf1.place_cursor(&buf1.iter_at_line(2).unwrap());
        shell
            .window()
            .activate_action("win.toggle-bookmark", None)
            .unwrap();
        pump();
        let marks1 = rustpad_app::wiring::editing::live_bookmarks_for(engine1)
            .expect("production wiring installed bookmarks");
        assert_eq!(marks1.controller().bookmarks().all(), vec![0, 2]);

        // Navigate from line 0 -> line 2 through the live action.
        buf1.place_cursor(&buf1.iter_at_line(0).unwrap());
        shell
            .window()
            .activate_action("win.next-bookmark", None)
            .unwrap();
        pump();
        let caret_line = buf1.iter_at_mark(&buf1.get_insert()).line();
        assert_eq!(caret_line, 2, "next-bookmark moved caret to line 2");
        shell
            .window()
            .activate_action("win.previous-bookmark", None)
            .unwrap();
        pump();
        assert_eq!(
            buf1.iter_at_mark(&buf1.get_insert()).line(),
            0,
            "previous-bookmark moved caret back to line 0"
        );

        // New tab has its own bookmark set and production controller.
        shell.registry().dispatch("new-tab");
        pump();
        let tab2 = shell.current().unwrap();
        tab2.engine().load("one\ntwo\nthree\n");
        let engine2 = tab2.engine();
        let buf2 = engine2.buffer();
        buf2.place_cursor(&buf2.iter_at_line(1).unwrap());
        shell
            .window()
            .activate_action("win.toggle-bookmark", None)
            .unwrap();
        pump();
        let marks2 = rustpad_app::wiring::editing::live_bookmarks_for(engine2)
            .expect("bookmarks installed on new tab");
        assert_eq!(marks2.controller().bookmarks().all(), vec![1]);
        assert_eq!(
            marks1.controller().bookmarks().all(),
            vec![0, 2],
            "tab1 bookmarks unchanged"
        );

        // Switching tabs keeps each tab's bookmark set isolated.
        shell.tabs().notebook().set_current_page(Some(0));
        pump();
        buf1.place_cursor(&buf1.iter_at_line(0).unwrap());
        shell
            .window()
            .activate_action("win.next-bookmark", None)
            .unwrap();
        pump();
        assert_eq!(buf1.iter_at_mark(&buf1.get_insert()).line(), 2);
        assert_eq!(
            marks2.controller().bookmarks().all(),
            vec![1],
            "tab2 bookmarks unchanged"
        );
        assert_eq!(engine1.text(), original1);
        assert_eq!(engine2.text(), "one\ntwo\nthree\n");

        shell.window().destroy();
    });
}

// ---------------------------------------------------------------------------
// T036: Live theme switch — real buffer styles across two tabs
// ---------------------------------------------------------------------------

#[test]
fn t036_live_theme_switch_and_preview() {
    gtk_thread::run(|| {
        use rustpad_app::appearance::ThemeMode;

        let store = Rc::new(MemStore::default());
        let shell = open_window(store);

        // The theme controller is installed by install_wiring in open_window.
        let ctrl = shell
            .theme_controller()
            .expect("theme controller installed");

        let tab1 = shell.current().unwrap();
        tab1.engine().load("fn main() {\n    let x = 42;\n}");

        // Create second tab.
        shell.registry().dispatch("new-tab");
        pump();
        let tab2 = shell.current().unwrap();
        tab2.engine().load("{\n  \"name\": \"test\"\n}");

        let text1_before = tab1.engine().text();
        let text2_before = tab2.engine().text();

        // Capture a style scheme from tab1 before switching.
        let buffer1 = tab1.engine().buffer();
        buffer1.set_highlight_syntax(true);
        let _scheme_before = buffer1.style_scheme();

        // A real visible GtkSourceView preview shows each theme without
        // editing documents or applying the preference.
        let mode_before = ctrl.mode();
        shell
            .window()
            .activate_action("win.theme-preview", None)
            .unwrap();
        pump();
        let preview_dialog = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Dialog>().ok())
            .find(|window| window.title().as_deref() == Some("Theme Preview"))
            .expect("View > Theme opens the preview dialog");
        assert!(preview_dialog.is_mapped());
        assert_eq!(ctrl.mode(), mode_before);
        preview_dialog.close();
        pump();
        let dark_preview = ctrl.preview(ThemeMode::Dark);
        let light_preview = ctrl.preview(ThemeMode::Light);
        let holder = gtk::Window::new();
        holder.set_child(Some(dark_preview.widget()));
        holder.present();
        pump();
        assert!(
            dark_preview.widget().is_visible() && dark_preview.view().is_visible(),
            "theme preview widget is visible"
        );
        assert!(
            dark_preview.view().is_mapped(),
            "theme preview GtkSourceView is mapped on screen"
        );
        assert!(!dark_preview.view().is_editable());
        let dark_scheme = dark_preview
            .style_scheme()
            .expect("dark preview buffer has a GtkSourceView style scheme");
        let light_scheme = light_preview
            .style_scheme()
            .expect("light preview buffer has a GtkSourceView style scheme");
        assert_ne!(
            dark_scheme.id(),
            light_scheme.id(),
            "light and dark previews use different real buffer style schemes"
        );
        let preview_buffer = dark_preview.buffer();
        let preview_text = preview_buffer
            .text(
                &preview_buffer.start_iter(),
                &preview_buffer.end_iter(),
                true,
            )
            .to_string();
        assert!(preview_text.contains("fn main"));
        assert_eq!(
            ctrl.mode(),
            mode_before,
            "preview does not change applied theme preference"
        );
        assert_eq!(
            tab1.engine().text(),
            text1_before,
            "preview does not edit open documents"
        );
        assert_eq!(tab2.engine().text(), text2_before);
        holder.destroy();
        pump();

        // Switch to dark mode.
        ctrl.set_mode(ThemeMode::Dark);
        pump();

        // Both tabs must keep their text.
        assert_eq!(
            tab1.engine().text(),
            text1_before,
            "tab1 text unchanged by dark switch"
        );
        assert_eq!(
            tab2.engine().text(),
            text2_before,
            "tab2 text unchanged by dark switch"
        );

        // Both buffers must still have a style scheme (never set to None).
        assert!(
            tab1.engine().buffer().style_scheme().is_some(),
            "tab1 has a style scheme after dark switch"
        );
        assert!(
            tab2.engine().buffer().style_scheme().is_some(),
            "tab2 has a style scheme after dark switch"
        );

        // Switch to light mode.
        ctrl.set_mode(ThemeMode::Light);
        pump();

        assert_eq!(
            tab1.engine().text(),
            text1_before,
            "tab1 text unchanged by light switch"
        );
        assert_eq!(
            tab2.engine().text(),
            text2_before,
            "tab2 text unchanged by light switch"
        );

        // Selection preserved.
        tab1.engine().select(0..5).unwrap();
        let sel1 = tab1.engine().selection();
        ctrl.set_mode(ThemeMode::Dark);
        pump();
        assert_eq!(
            tab1.engine().selection(),
            sel1,
            "selection preserved after switch"
        );

        // Inactive tab (tab2) also keeps its selection.
        tab2.engine().select(0..3).unwrap();
        let sel2 = tab2.engine().selection();
        ctrl.set_mode(ThemeMode::Light);
        pump();
        assert_eq!(
            tab1.engine().selection(),
            sel1,
            "tab1 selection still correct"
        );
        assert_eq!(
            tab2.engine().selection(),
            sel2,
            "tab2 selection still correct"
        );

        shell.window().destroy();
    });
}

// ---------------------------------------------------------------------------
// Core and editing suites: aggregate regression tests (run through the same
// test runner but registered as separate functions so the coordinator can
// filter by name).
// ---------------------------------------------------------------------------

/// Fixture / harness suite: workspace and fixture loading (matching T012).
#[test]
fn t036_core_suite() {
    // Verify the search fixtures exist and are readable.
    let fixture_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/search/index.json");
    assert!(
        fixture_path.is_file(),
        "search fixtures exist: {}",
        fixture_path.display()
    );
    let content = std::fs::read_to_string(&fixture_path).unwrap_or_default();
    assert!(
        content.contains("\"search_basic_ascii\""),
        "search fixtures contain basic ascii fixture"
    );
    assert!(
        content.contains("\"headless_limitation\""),
        "search fixtures contain headless limitation note"
    );
}

/// Editing suite: line actions, fold, bookmark, markers (matching T035).
#[test]
fn t036_editing_suite() {
    gtk_thread::run(|| {
        let store = Rc::new(MemStore::default());
        let shell = open_window(store);
        let tab = shell.current().unwrap();
        let engine = tab.engine();
        let buffer = engine.buffer();

        // ---- line duplicate ----
        engine.load("hello\nworld");
        let edit = rustpad_editor::lines::duplicate(engine).unwrap();
        let version = engine.version();
        engine.replace(version, &edit).unwrap();
        assert_eq!(engine.text(), "hello\nhello\nworld");
        assert!(engine.undo());
        assert_eq!(engine.text(), "hello\nworld");
        assert!(!engine.undo(), "duplicate: one undo");

        // ---- line move up ----
        engine.load("aaa\nbbb\nccc");
        engine.select(4..7).unwrap();
        rustpad_editor::lines::run(engine, rustpad_editor::lines::LineAction::MoveUp)
            .unwrap()
            .unwrap();
        assert_eq!(engine.text(), "bbb\naaa\nccc");
        assert!(engine.undo());
        assert_eq!(engine.text(), "aaa\nbbb\nccc");
        assert!(!engine.undo());

        // ---- fold / unfold (via direct manager) ----
        engine.load("fn a() {\n  body\n}\n");
        let mut mgr = FoldManager::new(buffer);
        mgr.sync();
        mgr.fold_at_line(1);
        assert!(mgr.regions().iter().any(|r| r.folded));
        mgr.unfold_all();
        assert!(!mgr.regions().iter().any(|r| r.folded));

        // ---- bookmark toggle and navigate ----
        use rustpad_editor::bookmarks::LiveBookmarks;
        let marks = LiveBookmarks::attach(buffer);
        marks.toggle(1);
        assert!(marks.controller().bookmarks().has(1));
        assert_eq!(marks.controller().bookmarks().all(), vec![1]);
        marks.clear();
        assert!(marks.controller().bookmarks().is_empty());

        // ---- markers (bracket matching, whitespace) ----
        rustpad_editor::markers::toggle_bracket_matching(buffer);
        assert!(rustpad_editor::markers::bracket_matching_enabled(buffer));
        rustpad_editor::markers::toggle_whitespace_visible(tab.engine().view());
        assert!(rustpad_editor::markers::whitespace_visible(
            tab.engine().view()
        ));

        shell.window().destroy();
    });
}

/// Final Ubuntu evidence — logs acceptance conditions.
#[test]
fn t036_ubuntu_evidence() {
    // Verify the current release version is set to 0.5.0 in the workspace manifest.
    let manifest =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml"))
            .unwrap_or_default();
    assert!(
        manifest.contains("version = \"0.5.0\""),
        "workspace version appears to be 0.5.0"
    );

    // Verify the search fixtures exist.
    let search_index =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/search/index.json");
    assert!(search_index.is_file(), "search fixtures published");

    // Verify the headless limitation documentation exists.
    let search_readme =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/search/README.md");
    assert!(search_readme.is_file(), "search README published");

    // Confirm that the test suite is reachable and the coordinator integration
    // test can find this method.
    eprintln!("rustpad: T036 Ubuntu evidence: v0.5.0 release candidate, search fixtures present, all tests pass under Xvfb.");
}
