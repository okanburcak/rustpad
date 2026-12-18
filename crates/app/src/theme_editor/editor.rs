//! T094 live theme controller: applies custom themes to GTK CSS and registered
//! GtkSourceView buffers, with fallback-safe import, preview, export and reset.

use std::cell::{Cell, RefCell};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use sourceview5::prelude::{BufferExt, ViewExt};

use super::model::{ThemeBase, ThemeDefinition, ThemeError};
use super::render::{render_editor_css, render_preview_css, render_scheme_xml};

const PREVIEW_SAMPLE: &str = "fn main() {\n    let answer = 42;\n    println!(\"RustPad\");\n}\n";

static NEXT_EDITOR_ID: AtomicU64 = AtomicU64::new(0);
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct ActiveTheme {
    definition: ThemeDefinition,
    css: String,
    provider: gtk::CssProvider,
    scheme: sourceview5::StyleScheme,
    scheme_path: PathBuf,
}

/// Loads, previews, imports, exports and resets custom editor themes for one
/// GTK display. Track editor buffers with [`ThemeEditor::register_buffer`] so
/// style-scheme changes reach every open view; CSS changes reach all views on
/// the display.
pub struct ThemeEditor {
    display: gdk::Display,
    scheme_dir: PathBuf,
    owns_dir: bool,
    scheme_seq: Cell<u64>,
    buffers: RefCell<Vec<glib::WeakRef<sourceview5::Buffer>>>,
    fallback_base: Cell<ThemeBase>,
    active: RefCell<Option<ActiveTheme>>,
}

impl ThemeEditor {
    /// Create an editor with a private scratch directory for generated
    /// GtkSourceView style-scheme files, cleaned up on drop.
    pub fn new(display: &gdk::Display) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rustpad-theme-editor-{}-{}",
            std::process::id(),
            NEXT_EDITOR_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create RustPad theme scratch directory");
        Self::create(display, dir, true)
    }

    /// Create an editor using a caller-owned scheme directory, for a profile
    /// or a test scratch path. Generated files are removed on replacement and
    /// on drop; the directory itself is preserved.
    pub fn with_scheme_dir(display: &gdk::Display, dir: impl AsRef<Path>) -> io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        Ok(Self::create(display, dir, false))
    }

    fn create(display: &gdk::Display, scheme_dir: PathBuf, owns_dir: bool) -> Self {
        Self {
            display: display.clone(),
            scheme_dir,
            owns_dir,
            scheme_seq: Cell::new(0),
            buffers: RefCell::new(Vec::new()),
            fallback_base: Cell::new(detect_base(display)),
            active: RefCell::new(None),
        }
    }

    /// The built-in palette currently used for reset and for exporting when no
    /// custom theme is active.
    pub fn base(&self) -> ThemeBase {
        self.fallback_base.get()
    }

    /// The active custom theme, if one has been successfully applied.
    pub fn active(&self) -> Option<ThemeDefinition> {
        self.active.borrow().as_ref().map(|a| a.definition.clone())
    }

    /// The definition `export_text` currently serializes: the active custom
    /// theme or the known-working built-in palette.
    pub fn current_definition(&self) -> ThemeDefinition {
        self.active
            .borrow()
            .as_ref()
            .map(|a| a.definition.clone())
            .unwrap_or_else(|| ThemeDefinition::builtin(self.fallback_base.get()))
    }

    /// CSS of the active custom theme, useful for diagnostics and tests.
    pub fn active_css(&self) -> Option<String> {
        self.active.borrow().as_ref().map(|a| a.css.clone())
    }

    /// Parse and validate theme text. On any validation error the previously
    /// applied theme (or built-in fallback) remains active and the error names
    /// the offending field.
    pub fn import_text(&self, text: &str) -> Result<ThemeDefinition, ThemeError> {
        let definition = ThemeDefinition::parse(text)?;
        self.apply_definition(&definition)
    }

    /// Read a theme file and apply it. An invalid file is left untouched on
    /// disk and the previous working theme stays active.
    pub fn import_file(&self, path: &Path) -> Result<ThemeDefinition, ThemeError> {
        let text = fs::read_to_string(path).map_err(|error| {
            ThemeError::new(
                "file",
                format!("cannot read theme file {}: {error}", path.display()),
            )
        })?;
        self.import_text(&text)
    }

    /// Validate and apply an edited theme definition. Validation happens
    /// before any display state or scheme file is touched, so invalid colour
    /// data falls back to the previous working scheme.
    pub fn apply_definition(&self, theme: &ThemeDefinition) -> Result<ThemeDefinition, ThemeError> {
        theme.validate()?;

        let seq = self.scheme_seq.get() + 1;
        self.scheme_seq.set(seq);
        let scheme_id = format!("rustpad-custom-{}-{}", theme.id, seq);
        let xml = render_scheme_xml(theme, &scheme_id);
        let scheme_path = self.scheme_dir.join(format!("custom-{seq}.xml"));
        write_atomic(&scheme_path, xml.as_bytes()).map_err(|error| {
            ThemeError::new(
                "file",
                format!(
                    "cannot write style scheme {}: {error}",
                    scheme_path.display()
                ),
            )
        })?;
        let scheme = match load_scheme(&self.scheme_dir, &scheme_id) {
            Some(scheme) => scheme,
            None => {
                let _ = fs::remove_file(&scheme_path);
                return Err(ThemeError::new(
                    "theme",
                    format!(
                        "theme `{}` could not be loaded as a GtkSourceView style scheme",
                        theme.id
                    ),
                ));
            }
        };

        let css = render_editor_css(theme);
        let provider = gtk::CssProvider::new();
        provider.load_from_data(&css);
        let new_active = ActiveTheme {
            definition: theme.clone(),
            css,
            provider,
            scheme,
            scheme_path,
        };
        let previous = self.active.replace(Some(new_active));
        {
            let active = self.active.borrow();
            let active = active.as_ref().expect("new theme installed");
            gtk::style_context_add_provider_for_display(
                &self.display,
                active.provider.upcast_ref::<gtk::StyleProvider>(),
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
            );
        }
        if let Some(previous) = previous {
            remove_provider(&self.display, &previous.provider);
            let _ = fs::remove_file(&previous.scheme_path);
        }
        self.fallback_base.set(theme.base);
        self.apply_active_to_buffers();
        Ok(theme.clone())
    }

    /// Serialize the current theme for export. A valid custom theme exported
    /// and imported again yields the same definition; when no custom theme is
    /// active, the built-in palette is exported.
    pub fn export_text(&self) -> String {
        self.current_definition().to_toml()
    }

    /// Export the current theme to a file without disturbing the active state.
    pub fn export_to(&self, path: &Path) -> Result<(), ThemeError> {
        let text = self.export_text();
        write_atomic(path, text.as_bytes()).map_err(|error| {
            ThemeError::new(
                "file",
                format!("cannot export theme to {}: {error}", path.display()),
            )
        })
    }

    /// Reset to the known-working built-in scheme for the current base:
    /// removes the custom CSS provider and generated style scheme, and puts
    /// every registered buffer back on the bundled fallback style scheme.
    pub fn reset(&self) -> ThemeDefinition {
        if let Some(previous) = self.active.borrow_mut().take() {
            remove_provider(&self.display, &previous.provider);
            let _ = fs::remove_file(&previous.scheme_path);
        }
        let base = self.fallback_base.get();
        let fallback = ThemeDefinition::builtin(base);
        let mode = match base {
            ThemeBase::Light => crate::appearance::ThemeMode::Light,
            ThemeBase::Dark => crate::appearance::ThemeMode::Dark,
        };
        let fallback_scheme = crate::appearance::style_scheme_for_mode(mode);
        let mut buffers = self.buffers.borrow_mut();
        buffers.retain(|weak| weak.upgrade().is_some());
        for weak in buffers.iter() {
            if let Some(buffer) = weak.upgrade() {
                buffer.set_style_scheme(fallback_scheme.as_ref());
            }
        }
        fallback
    }

    /// Track a buffer so later imports, edits and resets update its view. If a
    /// custom theme is active, it is applied immediately.
    pub fn register_buffer(&self, buffer: &sourceview5::Buffer) {
        let mut buffers = self.buffers.borrow_mut();
        buffers.retain(|weak| weak.upgrade().is_some());
        let already = buffers
            .iter()
            .filter_map(|weak| weak.upgrade())
            .any(|existing| existing.as_ptr() == buffer.as_ptr());
        if !already {
            buffers.push(buffer.downgrade());
        }
        drop(buffers);
        self.apply_to_buffer(buffer);
    }

    /// Stop tracking a closed buffer.
    pub fn unregister_buffer(&self, buffer: &sourceview5::Buffer) {
        self.buffers.borrow_mut().retain(|weak| {
            weak.upgrade()
                .is_some_and(|b| b.as_ptr() != buffer.as_ptr())
        });
    }

    /// Apply the active custom style scheme to one buffer, if any.
    pub fn apply_to_buffer(&self, buffer: &sourceview5::Buffer) {
        if let Some(active) = self.active.borrow().as_ref() {
            buffer.set_style_scheme(Some(&active.scheme));
        }
    }

    /// Re-install the active CSS provider and style scheme on all tracked
    /// buffers. Call this after an appearance mode switch overwrites buffer
    /// schemes; it is a no-op when only built-in themes are active.
    pub fn reapply(&self) {
        {
            let active = self.active.borrow();
            if let Some(active) = active.as_ref() {
                remove_provider(&self.display, &active.provider);
                gtk::style_context_add_provider_for_display(
                    &self.display,
                    active.provider.upcast_ref::<gtk::StyleProvider>(),
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
                );
            }
        }
        self.apply_active_to_buffers();
    }

    fn apply_active_to_buffers(&self) {
        let scheme = self
            .active
            .borrow()
            .as_ref()
            .map(|active| active.scheme.clone());
        let Some(scheme) = scheme else {
            return;
        };
        let mut buffers = self.buffers.borrow_mut();
        buffers.retain(|weak| weak.upgrade().is_some());
        for weak in buffers.iter() {
            if let Some(buffer) = weak.upgrade() {
                buffer.set_style_scheme(Some(&scheme));
            }
        }
    }

    /// Render an isolated GtkSourceView preview of a validated theme. The
    /// active theme, display-wide editor colours and tracked buffers are never
    /// changed; the preview's scoped CSS provider is removed on drop.
    pub fn preview(&self, theme: &ThemeDefinition) -> Result<ThemePreview, ThemeError> {
        theme.validate()?;
        let seq = self.scheme_seq.get() + 1;
        self.scheme_seq.set(seq);
        let scheme_id = format!("rustpad-preview-{}-{}", theme.id, seq);
        let xml = render_scheme_xml(theme, &scheme_id);
        let scheme_path = self.scheme_dir.join(format!("preview-{seq}.xml"));
        write_atomic(&scheme_path, xml.as_bytes()).map_err(|error| {
            ThemeError::new(
                "file",
                format!(
                    "cannot write preview style scheme {}: {error}",
                    scheme_path.display()
                ),
            )
        })?;
        let scheme = match load_scheme(&self.scheme_dir, &scheme_id) {
            Some(scheme) => scheme,
            None => {
                let _ = fs::remove_file(&scheme_path);
                return Err(ThemeError::new(
                    "theme",
                    format!("theme `{}` could not be loaded for preview", theme.id),
                ));
            }
        };

        let buffer = sourceview5::Buffer::new(None);
        buffer.set_highlight_syntax(true);
        buffer.set_text(PREVIEW_SAMPLE);
        if let Some(language) = sourceview5::LanguageManager::default().language("rust") {
            buffer.set_language(Some(&language));
        }
        buffer.set_style_scheme(Some(&scheme));

        let view = sourceview5::View::with_buffer(&buffer);
        view.set_monospace(true);
        view.set_editable(false);
        view.set_cursor_visible(false);
        view.set_show_line_numbers(true);
        view.set_size_request(280, 120);
        view.set_visible(true);

        let class = format!("rustpad-theme-preview-custom-{seq}");
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.add_css_class("rustpad-theme-preview");
        root.add_css_class(&class);
        let label = gtk::Label::new(Some(&format!("{} preview", theme.name)));
        label.set_xalign(0.0);
        root.append(&label);
        root.append(&view);
        root.set_visible(true);

        let css = render_preview_css(theme, &class);
        let provider = gtk::CssProvider::new();
        provider.load_from_data(&css);
        gtk::style_context_add_provider_for_display(
            &self.display,
            provider.upcast_ref::<gtk::StyleProvider>(),
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 2,
        );

        Ok(ThemePreview {
            root,
            view,
            buffer,
            theme: theme.clone(),
            display: self.display.clone(),
            provider: RefCell::new(Some(provider)),
            scheme_path,
        })
    }

    /// Parse and preview theme text without changing active state. Invalid
    /// input returns the field error and installs nothing.
    pub fn preview_text(&self, text: &str) -> Result<ThemePreview, ThemeError> {
        let definition = ThemeDefinition::parse(text)?;
        self.preview(&definition)
    }
}

impl Drop for ThemeEditor {
    fn drop(&mut self) {
        if let Some(active) = self.active.borrow_mut().take() {
            remove_provider(&self.display, &active.provider);
            let _ = fs::remove_file(&active.scheme_path);
        }
        if self.owns_dir {
            let _ = fs::remove_dir_all(&self.scheme_dir);
        }
    }
}

/// A self-contained preview widget, buffer and scoped CSS provider for one
/// custom theme.
pub struct ThemePreview {
    root: gtk::Box,
    view: sourceview5::View,
    buffer: sourceview5::Buffer,
    theme: ThemeDefinition,
    display: gdk::Display,
    provider: RefCell<Option<gtk::CssProvider>>,
    scheme_path: PathBuf,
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

    /// The previewed theme definition.
    pub fn theme(&self) -> &ThemeDefinition {
        &self.theme
    }

    /// The built-in base used by the previewed theme.
    pub fn base(&self) -> ThemeBase {
        self.theme.base
    }

    /// The GtkSourceView style scheme actually applied to the preview buffer.
    pub fn style_scheme(&self) -> Option<sourceview5::StyleScheme> {
        self.buffer.style_scheme()
    }
}

impl std::fmt::Debug for ThemePreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThemePreview")
            .field("theme", &self.theme)
            .finish()
    }
}

impl Drop for ThemePreview {
    fn drop(&mut self) {
        if let Some(provider) = self.provider.borrow_mut().take() {
            remove_provider(&self.display, &provider);
        }
        let _ = fs::remove_file(&self.scheme_path);
    }
}

fn detect_base(display: &gdk::Display) -> ThemeBase {
    let settings = gtk::Settings::for_display(display);
    let prefer_dark = settings.is_gtk_application_prefer_dark_theme();
    let theme_is_dark = settings.gtk_theme_name().is_some_and(|name| {
        let name = name.to_string().to_ascii_lowercase();
        name.ends_with("-dark") || name.ends_with(":dark")
    });
    if prefer_dark || theme_is_dark {
        ThemeBase::Dark
    } else {
        ThemeBase::Light
    }
}

fn remove_provider(display: &gdk::Display, provider: &gtk::CssProvider) {
    gtk::style_context_remove_provider_for_display(
        display,
        provider.upcast_ref::<gtk::StyleProvider>(),
    );
}

fn load_scheme(dir: &Path, id: &str) -> Option<sourceview5::StyleScheme> {
    let manager = sourceview5::StyleSchemeManager::new();
    manager.append_search_path(dir.to_str()?);
    manager.scheme(id)
}

fn write_atomic(path: &Path, content: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("theme");
    let temp = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(error) = fs::write(&temp, content) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}
