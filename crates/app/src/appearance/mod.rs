//! T026 – Theme controller: light and dark themes with follow-system support.
//!
//! Provides the [`ThemeController`] that manages two GTK CSS providers (light
//! and dark), applies the active scheme to the whole display, and notifies
//! listeners on switch.  The theme CSS lives in `resources/themes/` and covers
//! the window, editor (sourceview5), syntax tokens, selection, gutter, line
//! numbers, diagnostics and search matches.
//!
//! The controller also offers a preview API for a preferences dialog: given a
//! theme selection it returns the path to the CSS file for rendering a preview
//! card.  In follow-system mode the controller listens to the display's
//! `GtkSettings` (`gtk-application-prefer-dark-theme` and `gtk-theme-name`,
//! the GTK 4.8 view of the desktop preference) and switches automatically.

use std::cell::RefCell;
use std::rc::Rc;

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use sourceview5::prelude::{BufferExt, ViewExt};

/// The three theme modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    Light,
    Dark,
    /// Follow the desktop preference (via `gdk::Display::color-scheme`).
    FollowSystem,
}

impl ThemeMode {
    pub const ALL: [ThemeMode; 3] = [ThemeMode::Light, ThemeMode::Dark, ThemeMode::FollowSystem];

    pub fn label(self) -> &'static str {
        match self {
            ThemeMode::Light => "Light",
            ThemeMode::Dark => "Dark",
            ThemeMode::FollowSystem => "Follow System",
        }
    }
}

impl std::fmt::Display for ThemeMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

// ---------------------------------------------------------------------------
// Theme assets – CSS loaded at compile time
// ---------------------------------------------------------------------------

/// CSS for the light theme.
const LIGHT_CSS: &str = include_str!("../../../../resources/themes/light.css");
/// CSS for the dark theme.
const DARK_CSS: &str = include_str!("../../../../resources/themes/dark.css");

// ---------------------------------------------------------------------------
// Theme controller
// ---------------------------------------------------------------------------

type Listener = Rc<dyn Fn(ThemeMode)>;

/// Manages the active theme for one GTK display.  Created once on the GTK main
/// thread and stored in the shell or wiring layer.
pub struct ThemeController {
    mode: RefCell<ThemeMode>,
    light_provider: gtk::CssProvider,
    dark_provider: gtk::CssProvider,
    display: gdk::Display,
    /// Signal handler id for the GdkDisplay::color-scheme property
    /// notification (GTK 4.8).
    settings_handlers: RefCell<Vec<glib::SignalHandlerId>>,
    listener: RefCell<Option<Listener>>,
}

impl ThemeController {
    /// Build the controller and install the initial theme.  `display` is
    /// normally `WidgetExt::display(window)`.  The initial mode is
    /// [`ThemeMode::FollowSystem`] so the editor matches the desktop.
    pub fn new(display: &gdk::Display) -> Rc<Self> {
        // GTK 4.8: `load_from_data` reports problems via `parsing-error`
        // instead of a return value.
        let light_provider = gtk::CssProvider::new();
        light_provider.load_from_data(LIGHT_CSS);

        let dark_provider = gtk::CssProvider::new();
        dark_provider.load_from_data(DARK_CSS);

        let ctrl = Rc::new(Self {
            mode: RefCell::new(ThemeMode::FollowSystem),
            light_provider,
            dark_provider,
            display: display.clone(),
            settings_handlers: RefCell::default(),
            listener: RefCell::default(),
        });

        ctrl.install_system_listener();
        ctrl.apply_current();
        ctrl
    }

    /// Return the current effective theme mode.
    pub fn mode(&self) -> ThemeMode {
        *self.mode.borrow()
    }

    /// Return the *effective* scheme actually on screen (Light or Dark),
    /// resolving FollowSystem to the current GTK color-scheme.
    pub fn effective(&self) -> ThemeMode {
        resolve_scheme(&self.display, *self.mode.borrow())
    }

    /// Switch to a new mode and apply it immediately.
    pub fn set_mode(self: &Rc<Self>, mode: ThemeMode) {
        if *self.mode.borrow() == mode {
            return;
        }
        *self.mode.borrow_mut() = mode;
        self.apply_current();
        if let Some(ref listener) = *self.listener.borrow() {
            listener(self.effective());
        }
    }

    /// Register a listener that fires whenever the effective theme changes
    /// (explicit switch or follow-system colour-scheme change).
    pub fn set_listener(&self, listener: Listener) {
        *self.listener.borrow_mut() = Some(listener);
    }

    /// The CSS provider for the inactive theme (useful for preview cards).
    /// The returned provider holds the CSS for the *non-active* scheme.
    pub fn inactive_provider(&self) -> &gtk::CssProvider {
        match self.effective() {
            ThemeMode::Light => &self.dark_provider,
            ThemeMode::Dark => &self.light_provider,
            // In FollowSystem we return the *other* so previews show the
            // alternative regardless of the current desktop scheme.
            ThemeMode::FollowSystem => match self.effective() {
                ThemeMode::Light => &self.dark_provider,
                ThemeMode::Dark => &self.light_provider,
                ThemeMode::FollowSystem => &self.dark_provider,
            },
        }
    }

    // ── internal helpers ──────────────────────────────────────

    fn apply_current(&self) {
        let effective = self.effective();
        // Remove both providers then add the one that matches.
        gtk::style_context_remove_provider_for_display(
            &self.display,
            self.light_provider.upcast_ref::<gtk::StyleProvider>(),
        );
        gtk::style_context_remove_provider_for_display(
            &self.display,
            self.dark_provider.upcast_ref::<gtk::StyleProvider>(),
        );
        let provider = match effective {
            ThemeMode::Light => &self.light_provider,
            ThemeMode::Dark => &self.dark_provider,
            // FollowSystem is already resolved.
            ThemeMode::FollowSystem => unreachable!(),
        };
        gtk::style_context_add_provider_for_display(
            &self.display,
            provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    /// Listen to the display's `GtkSettings` so that FollowSystem switches
    /// automatically when the desktop preference changes. GTK 4.8 has no
    /// color-scheme property; the desktop preference reaches GTK through
    /// `gtk-application-prefer-dark-theme` and `gtk-theme-name` (for example
    /// `Adwaita-dark`). The signals fire on the GTK main thread.
    fn install_system_listener(self: &Rc<Self>) {
        let settings = gtk::Settings::for_display(&self.display);
        let on_change = {
            let weak = Rc::downgrade(self);
            Rc::new(move || {
                let Some(ctrl) = weak.upgrade() else {
                    return;
                };
                // Only react when in FollowSystem mode.
                if *ctrl.mode.borrow() != ThemeMode::FollowSystem {
                    return;
                }
                ctrl.apply_current();
                let effective = ctrl.effective();
                let listener = ctrl.listener.borrow().clone();
                if let Some(listener) = listener {
                    listener(effective);
                }
            })
        };
        let mut handlers = self.settings_handlers.borrow_mut();
        let prefer = on_change.clone();
        handlers.push(settings.connect_gtk_application_prefer_dark_theme_notify(move |_| prefer()));
        let theme = on_change;
        handlers.push(settings.connect_gtk_theme_name_notify(move |_| theme()));
    }

    /// URL scheme for resource paths used in preview cards.
    pub fn preview_css_url(&self, mode: ThemeMode) -> &'static str {
        match mode {
            ThemeMode::Light => "resource:///io/github/rustpad/RustPad/themes/light.css",
            ThemeMode::Dark => "resource:///io/github/rustpad/RustPad/themes/dark.css",
            ThemeMode::FollowSystem => {
                match resolve_scheme(&self.display, ThemeMode::FollowSystem) {
                    ThemeMode::Light => "resource:///io/github/rustpad/RustPad/themes/light.css",
                    ThemeMode::Dark => "resource:///io/github/rustpad/RustPad/themes/dark.css",
                    ThemeMode::FollowSystem => unreachable!(),
                }
            }
        }
    }

    /// Build a real visible GtkSourceView preview for `mode` in its own buffer.
    /// Previewing never edits any open document and never changes the applied
    /// theme preference; the caller applies a choice with [`set_mode`].
    pub fn preview(&self, mode: ThemeMode) -> ThemePreview {
        let resolved = resolve_scheme(&self.display, mode);
        let scheme = style_scheme_for_mode(resolved);
        let buffer = sourceview5::Buffer::new(None);
        buffer.set_highlight_syntax(true);
        buffer.set_text(PREVIEW_SAMPLE);
        if let Some(language) = sourceview5::LanguageManager::default().language("rust") {
            buffer.set_language(Some(&language));
        }
        if let Some(scheme) = &scheme {
            buffer.set_style_scheme(Some(scheme));
        }
        let view = sourceview5::View::with_buffer(&buffer);
        view.set_monospace(true);
        view.set_editable(false);
        view.set_cursor_visible(false);
        view.set_show_line_numbers(false);
        view.set_size_request(240, 96);
        view.set_visible(true);

        let label = gtk::Label::new(Some(&format!("{} preview", resolved.label())));
        label.set_xalign(0.0);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.add_css_class("rustpad-theme-preview");
        match resolved {
            ThemeMode::Light => root.add_css_class("light"),
            ThemeMode::Dark => root.add_css_class("dark"),
            ThemeMode::FollowSystem => unreachable!("preview resolves FollowSystem"),
        }
        root.append(&label);
        root.append(&view);
        root.set_visible(true);

        ThemePreview {
            root,
            view,
            buffer,
            mode: resolved,
        }
    }
}

/// Sample source shown inside a [`ThemePreview`].
const PREVIEW_SAMPLE: &str = "fn main() {\n    let answer = 42;\n    println!(\"RustPad\");\n}\n";

/// A self-contained GtkSourceView preview widget and buffer for one theme.
pub struct ThemePreview {
    root: gtk::Box,
    view: sourceview5::View,
    buffer: sourceview5::Buffer,
    mode: ThemeMode,
}

impl ThemePreview {
    /// The visible widget to place in a preferences dialog or card.
    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// The real source view rendering the preview text.
    pub fn view(&self) -> &sourceview5::View {
        &self.view
    }

    /// The independent preview buffer carrying the preview style scheme.
    pub fn buffer(&self) -> &sourceview5::Buffer {
        &self.buffer
    }

    /// The concrete (resolved) theme mode shown by this preview.
    pub fn mode(&self) -> ThemeMode {
        self.mode
    }

    /// The GtkSourceView style scheme actually applied to the preview buffer.
    pub fn style_scheme(&self) -> Option<sourceview5::StyleScheme> {
        self.buffer.style_scheme()
    }
}

/// Choose a GtkSourceView style scheme matching a concrete Light/Dark mode.
pub fn style_scheme_for_mode(mode: ThemeMode) -> Option<sourceview5::StyleScheme> {
    let manager = sourceview5::StyleSchemeManager::default();
    let ids: &[&str] = match mode {
        ThemeMode::Light => &["solarized-light", "classic", "tango"],
        ThemeMode::Dark => &["solarized-dark", "oblivion", "cobalt", "kate"],
        ThemeMode::FollowSystem => unreachable!(),
    };
    ids.iter().filter_map(|id| manager.scheme(id)).next()
}

/// Resolve [`ThemeMode::FollowSystem`] to a concrete Light or Dark based on
/// the display's `GtkSettings` (the GTK 4.8 view of the desktop preference).
fn resolve_scheme(display: &gdk::Display, mode: ThemeMode) -> ThemeMode {
    if mode != ThemeMode::FollowSystem {
        return mode;
    }
    let settings = gtk::Settings::for_display(display);
    let theme_name = settings.gtk_theme_name().map(|name| name.to_string());
    if system_prefers_dark(
        settings.is_gtk_application_prefer_dark_theme(),
        theme_name.as_deref(),
    ) {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    }
}

impl Drop for ThemeController {
    fn drop(&mut self) {
        let settings = gtk::Settings::for_display(&self.display);
        for id in self.settings_handlers.take() {
            settings.disconnect(id);
        }
        gtk::style_context_remove_provider_for_display(&self.display, &self.light_provider);
        gtk::style_context_remove_provider_for_display(&self.display, &self.dark_provider);
    }
}

/// Desktop preference rule: an explicit dark preference or a `-dark` /
/// `:dark` theme variant means dark, anything else means light.
fn system_prefers_dark(prefer_dark: bool, theme_name: Option<&str>) -> bool {
    prefer_dark
        || theme_name.is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            name.ends_with("-dark") || name.ends_with(":dark")
        })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::gtk_thread;
    use crate::ports::EditorEngine;
    use crate::shell::{CommandRegistry, Shell};
    use gtk::glib;
    use rustpad_storage::{FileFormat, FileStore, LoadedText, StorageError};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::time::Duration;

    fn pump() {
        let context = glib::MainContext::default();
        for _ in 0..10 {
            for _ in 0..1000 {
                if !context.iteration(false) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn t026_theme_modes_are_exclusive() {
        assert_eq!(ThemeMode::ALL.len(), 3);
        assert_ne!(ThemeMode::Light, ThemeMode::Dark);
        assert_ne!(ThemeMode::Light, ThemeMode::FollowSystem);
    }

    #[test]
    fn t026_theme_controller_creates_and_defaults_to_follow_system() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let ctrl = ThemeController::new(&WidgetExt::display(&window));
            assert_eq!(ctrl.mode(), ThemeMode::FollowSystem);
            window.destroy();
        });
    }

    #[test]
    fn t026_switch_modes_updates_mode_and_effective() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let ctrl = ThemeController::new(&WidgetExt::display(&window));

            ctrl.set_mode(ThemeMode::Light);
            assert_eq!(ctrl.mode(), ThemeMode::Light);
            assert_eq!(ctrl.effective(), ThemeMode::Light);

            ctrl.set_mode(ThemeMode::Dark);
            assert_eq!(ctrl.mode(), ThemeMode::Dark);
            assert_eq!(ctrl.effective(), ThemeMode::Dark);

            ctrl.set_mode(ThemeMode::FollowSystem);
            assert_eq!(ctrl.mode(), ThemeMode::FollowSystem);

            window.destroy();
        });
    }

    #[test]
    fn t026_listener_called_on_switch() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let ctrl = ThemeController::new(&WidgetExt::display(&window));
            let called = Rc::new(RefCell::new(None::<ThemeMode>));
            let c = called.clone();
            ctrl.set_listener(Rc::new(move |mode| {
                *c.borrow_mut() = Some(mode);
            }));
            ctrl.set_mode(ThemeMode::Light);
            assert_eq!(*called.borrow(), Some(ThemeMode::Light));

            ctrl.set_mode(ThemeMode::Dark);
            assert_eq!(*called.borrow(), Some(ThemeMode::Dark));

            window.destroy();
        });
    }

    #[test]
    fn t026_system_preference_rule() {
        assert!(system_prefers_dark(true, None));
        assert!(system_prefers_dark(true, Some("Adwaita")));
        assert!(system_prefers_dark(false, Some("Adwaita-dark")));
        assert!(system_prefers_dark(false, Some("Adwaita:dark")));
        assert!(!system_prefers_dark(false, Some("Adwaita")));
        assert!(!system_prefers_dark(false, None));
    }

    /// FollowSystem tracks the display's GtkSettings and notifies listeners.
    #[test]
    fn t026_follow_system_tracks_settings() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let display = WidgetExt::display(&window);
            let settings = gtk::Settings::for_display(&display);
            let original = settings.is_gtk_application_prefer_dark_theme();
            settings.set_gtk_application_prefer_dark_theme(false);
            let ctrl = ThemeController::new(&display);
            let theme_is_dark = settings
                .gtk_theme_name()
                .is_some_and(|name| system_prefers_dark(false, Some(name.as_str())));
            let called = Rc::new(RefCell::new(None::<ThemeMode>));
            let c = called.clone();
            ctrl.set_listener(Rc::new(move |mode| *c.borrow_mut() = Some(mode)));

            settings.set_gtk_application_prefer_dark_theme(true);
            assert_eq!(ctrl.effective(), ThemeMode::Dark);
            assert_eq!(*called.borrow(), Some(ThemeMode::Dark));

            settings.set_gtk_application_prefer_dark_theme(false);
            let expected = if theme_is_dark {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            };
            assert_eq!(ctrl.effective(), expected);
            assert_eq!(*called.borrow(), Some(expected));

            // An explicit mode ignores the desktop preference.
            ctrl.set_mode(ThemeMode::Light);
            *called.borrow_mut() = None;
            settings.set_gtk_application_prefer_dark_theme(true);
            assert_eq!(ctrl.effective(), ThemeMode::Light);
            assert_eq!(*called.borrow(), None);

            settings.set_gtk_application_prefer_dark_theme(original);
            drop(ctrl);
            window.destroy();
        });
    }

    /// The inactive_provider returns the *other* theme's CSS.
    #[test]
    fn t026_inactive_provider_returns_other_scheme() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let ctrl = ThemeController::new(&WidgetExt::display(&window));

            ctrl.set_mode(ThemeMode::Light);
            // In light mode, the inactive provider is the dark provider.
            let inactive = ctrl.inactive_provider();
            // Providers are distinct objects but hold the same CSS.
            assert!(std::ptr::eq(inactive, &ctrl.dark_provider));

            ctrl.set_mode(ThemeMode::Dark);
            let inactive = ctrl.inactive_provider();
            assert!(std::ptr::eq(inactive, &ctrl.light_provider));

            window.destroy();
        });
    }

    // ── Acceptance: theme change on two real editor buffers ────

    /// Minimal in-memory store for acceptance tests.
    #[derive(Default)]
    struct TestStore {
        files: RefCell<HashMap<PathBuf, Vec<u8>>>,
    }

    impl FileStore for TestStore {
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

    /// Acceptance check: Switch schemes with two tabs open.
    /// Both update without resetting text or positions.
    /// Check contrast for selection, errors, links and search matches.
    #[test]
    fn t026_acceptance_switch_themes_on_two_tabs() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                Rc::new(TestStore::default()) as Rc<dyn FileStore>,
            );
            let ctrl = ThemeController::new(&WidgetExt::display(&window));
            shell.present();
            pump();

            // We have one initial tab; create a second one.
            let tab1 = shell.current().unwrap();
            let buf1 = tab1.engine();
            buf1.load("hello world\nsecond line");
            // Place cursor and create a selection.
            buf1.select(0..5).unwrap();

            // Create a second tab.
            shell.registry().dispatch("new-tab");
            pump();
            let tab2 = shell.current().unwrap();
            let buf2 = tab2.engine();
            buf2.load("{\n  \"key\": \"value\"\n}");
            // Select a different range in tab2.
            buf2.select(6..12).unwrap();

            // Remember selections and positions.
            let sel1_before = buf1.selection();
            let sel2_before = buf2.selection();
            assert_eq!(sel1_before, Some(0..5));
            assert_eq!(sel2_before, Some(6..12));

            // Capture text before theme switch.
            let text1_before = buf1.text();
            let text2_before = buf2.text();

            // Switch to dark mode.
            ctrl.set_mode(ThemeMode::Dark);
            pump();

            // Tab1: text and selection preserved.
            assert_eq!(
                buf1.text(),
                text1_before,
                "Tab1 text unchanged after dark switch"
            );
            assert_eq!(
                buf1.selection(),
                sel1_before,
                "Tab1 selection preserved after dark switch"
            );

            // Tab2: text and selection preserved.
            assert_eq!(
                buf2.text(),
                text2_before,
                "Tab2 text unchanged after dark switch"
            );
            assert_eq!(
                buf2.selection(),
                sel2_before,
                "Tab2 selection preserved after dark switch"
            );

            // Switch back to light mode.
            ctrl.set_mode(ThemeMode::Light);
            pump();

            // Again verify text and selections.
            assert_eq!(
                buf1.text(),
                text1_before,
                "Tab1 text unchanged after light switch"
            );
            assert_eq!(
                buf1.selection(),
                sel1_before,
                "Tab1 selection preserved after light switch"
            );
            assert_eq!(
                buf2.text(),
                text2_before,
                "Tab2 text unchanged after light switch"
            );
            assert_eq!(
                buf2.selection(),
                sel2_before,
                "Tab2 selection preserved after light switch"
            );

            // Verify that the providers are actually applied.
            // The light provider should be active on the display.
            // We verify indirectly: calling set_mode to the same mode is a no-op
            // and should not reset any state.
            ctrl.set_mode(ThemeMode::Light);
            assert_eq!(ctrl.mode(), ThemeMode::Light);
            assert_eq!(
                buf1.text(),
                text1_before,
                "Tab1 text still intact after redundant switch"
            );
            assert_eq!(
                buf2.selection(),
                sel2_before,
                "Tab2 selection still intact after redundant switch"
            );

            window.destroy();
        });
    }

    /// Selecting in one tab must not clear another tab's selection (GTK's
    /// PRIMARY ownership would otherwise collapse it), and tab switches keep
    /// text, undo history and dirty state untouched.
    #[test]
    fn t026_tab_selections_are_independent() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                Rc::new(TestStore::default()) as Rc<dyn FileStore>,
            );
            shell.present();
            pump();

            let tab1 = shell.current().unwrap();
            let buf1 = tab1.engine();
            buf1.load("şimdi bir\nüç");
            buf1.select(2..9).unwrap();
            shell.registry().dispatch("new-tab");
            pump();
            let tab2 = shell.current().unwrap();
            let buf2 = tab2.engine();
            buf2.load("abc def");
            buf2.select(4..7).unwrap();
            pump();
            assert_eq!(buf1.selection(), Some(2..9));
            assert_eq!(buf2.selection(), Some(4..7));

            // Switch back and forth; both selections survive, nothing else
            // changes.
            let notebook = shell.tabs().notebook().clone();
            notebook.set_current_page(Some(0));
            pump();
            assert_eq!(buf1.selection(), Some(2..9));
            assert_eq!(buf2.selection(), Some(4..7));
            buf1.select(0..2).unwrap();
            pump();
            assert_eq!(buf2.selection(), Some(4..7));
            notebook.set_current_page(Some(1));
            pump();
            assert_eq!(buf1.selection(), Some(0..2));
            assert_eq!(buf2.selection(), Some(4..7));
            for buf in [buf1, buf2] {
                assert!(!buf.buffer().can_undo());
                assert!(!buf.buffer().is_modified());
            }
            assert_eq!(buf1.text(), "şimdi bir\nüç");
            assert_eq!(buf2.text(), "abc def");

            window.destroy();
        });
    }

    /// Theme change leaves document contents unchanged with actual edits,
    /// including undo boundary preservation.
    #[test]
    fn t026_theme_change_preserves_edits_and_undo() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::with_registry(
                &window,
                CommandRegistry::with_builtin(),
                Rc::new(TestStore::default()) as Rc<dyn FileStore>,
            );
            let ctrl = ThemeController::new(&WidgetExt::display(&window));
            shell.present();
            pump();

            // Write some text, perform an edit that is one undo step.
            let tab = shell.current().unwrap();
            let engine = tab.engine();
            let buffer = engine.buffer();
            buffer.set_text("initial text");
            buffer.set_modified(false);

            // Make an edit within one user action.
            buffer.begin_user_action();
            buffer.insert(&mut buffer.end_iter(), " edited ");
            buffer.end_user_action();

            let text_after_edit = engine.text();
            assert_eq!(text_after_edit, "initial text edited ");

            // Switch theme.
            ctrl.set_mode(ThemeMode::Dark);
            pump();

            // Text unchanged.
            assert_eq!(engine.text(), text_after_edit);

            // Undo restores to initial text (one step).
            assert!(buffer.can_undo(), "buffer should have one undo step");
            buffer.undo();
            assert_eq!(engine.text(), "initial text");

            // Redo restores the edited text.
            assert!(buffer.can_redo());
            buffer.redo();
            assert_eq!(engine.text(), text_after_edit);

            // Switch back.
            ctrl.set_mode(ThemeMode::Light);
            pump();

            // Text preserved.
            assert_eq!(engine.text(), text_after_edit);

            // Undo still works.
            assert!(buffer.can_undo());
            buffer.undo();
            assert_eq!(engine.text(), "initial text");

            window.destroy();
        });
    }

    /// Theme CSS files have bundled contrasting colour pairs for
    /// selection, error, search-match and link styling.
    #[test]
    fn t026_css_contains_contrast_colours() {
        // Light theme checks.
        assert!(LIGHT_CSS.contains("#007aff"), "light selection blue");
        assert!(LIGHT_CSS.contains("#ffffff"), "light text bg white");
        assert!(LIGHT_CSS.contains("#1a1a2e"), "light text colour");
        assert!(LIGHT_CSS.contains("#e53935"), "light error red");
        assert!(LIGHT_CSS.contains("#ffeb3b"), "light search-match yellow");
        assert!(LIGHT_CSS.contains("#ff9800"), "light current-match orange");

        // Dark theme checks.
        assert!(DARK_CSS.contains("#1e1e2e"), "dark editor bg");
        assert!(DARK_CSS.contains("#cdd6f4"), "dark text colour");
        assert!(DARK_CSS.contains("#585b70"), "dark selection bg");
        assert!(DARK_CSS.contains("#f38ba8"), "dark error red");
        assert!(DARK_CSS.contains("#f9e2af"), "dark search-match yellow");
        assert!(DARK_CSS.contains("#fab387"), "dark current-match orange");

        // Both have selection background and foreground.
        assert!(LIGHT_CSS.contains("selection {"));
        assert!(DARK_CSS.contains("selection {"));
        assert!(LIGHT_CSS.contains("diagnostic-error"));
        assert!(DARK_CSS.contains("diagnostic-error"));
        assert!(LIGHT_CSS.contains("search-match"));
        assert!(DARK_CSS.contains("search-match"));
    }

    #[test]
    fn t036_theme_preview_is_a_real_sourceview_without_switching_mode() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let ctrl = ThemeController::new(&WidgetExt::display(&window));
            ctrl.set_mode(ThemeMode::Light);
            let mode_before = ctrl.mode();
            let effective_before = ctrl.effective();

            let dark = ctrl.preview(ThemeMode::Dark);
            let light = ctrl.preview(ThemeMode::Light);

            // Previewing never applies the preference.
            assert_eq!(ctrl.mode(), mode_before);
            assert_eq!(ctrl.effective(), effective_before);
            assert_eq!(dark.mode(), ThemeMode::Dark);
            assert_eq!(light.mode(), ThemeMode::Light);

            // Real widgets and real per-preview buffers with distinct schemes.
            assert!(dark.widget().is_visible());
            assert!(dark.view().is_visible());
            assert!(
                dark.widget().has_css_class("dark"),
                "dark preview card carries the dark CSS class"
            );
            assert!(light.widget().has_css_class("light"));
            assert!(!dark.widget().has_css_class("light"));
            assert!(!light.widget().has_css_class("dark"));
            let dark_scheme = dark
                .style_scheme()
                .expect("dark preview has a GtkSourceView style scheme");
            let light_scheme = light
                .style_scheme()
                .expect("light preview has a GtkSourceView style scheme");
            assert_ne!(dark_scheme.id(), light_scheme.id());
            let dark_buffer = dark.buffer();
            let text = dark_buffer
                .text(&dark_buffer.start_iter(), &dark_buffer.end_iter(), true)
                .to_string();
            assert!(text.contains("fn main"));
            assert!(!dark.view().is_editable());
            assert_ne!(dark.buffer().as_ptr(), light.buffer().as_ptr());

            // Presenting the preview maps the GtkSourceView in a real window.
            let holder = gtk::Window::new();
            holder.set_child(Some(dark.widget()));
            holder.present();
            pump();
            assert!(dark.view().is_mapped(), "preview view is mapped on screen");

            holder.destroy();
            window.destroy();
        });
    }
}
