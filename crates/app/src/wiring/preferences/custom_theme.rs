//! Preferences custom theme integration (T094 + T098).
//!
//! The Appearance page uses the existing [`ThemeEditor`] for validated
//! versioned TOML themes.  Editing and importing only touch the preferences
//! text buffer; Preview renders an isolated preview; Apply explicitly applies
//! and saves `theme.toml` beside the settings profile; Export saves the active
//! theme; and Restore Built-in removes the custom override and reapplies the
//! built-in theme selected in preferences.  None of these actions edit open
//! documents, change their modified state, or register the read-only large
//! file viewer's hidden placeholder buffer.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use gtk::prelude::*;
use rustpad_storage::files::{read_exact_bounded, write_exact, BoundedRead};

use crate::ports::StatusKind;
use crate::shell::Tab;
use crate::theme_editor::{ThemeDefinition, ThemeEditor, ThemeError, ThemePreview};

use super::PreferencesWiring;

const MAX_THEME_FILE_BYTES: usize = 64 * 1024;

pub(super) struct CustomThemeRuntime {
    editor: ThemeEditor,
    path: Option<PathBuf>,
    text: String,
    last_message: Option<String>,
    last_error: Option<String>,
}

impl CustomThemeRuntime {
    pub(super) fn new(shell: &crate::shell::Shell, path: Option<PathBuf>) -> Self {
        let display = WidgetExt::display(shell.window());
        let editor = ThemeEditor::new(&display);
        let mut text = ThemeDefinition::builtin(editor.base()).to_toml();
        let mut last_message = None;
        let mut last_error = None;

        if let Some(saved_path) = path.as_deref() {
            if saved_path.exists() {
                match read_theme_text(saved_path) {
                    Ok(saved_text) => {
                        // Keep even invalid saved text in the editor so the
                        // user can repair it; the file itself is untouched.
                        text = saved_text.clone();
                        match editor.import_text(&saved_text) {
                            Ok(definition) => {
                                last_message = Some(format!(
                                    "Restored custom theme `{}` from {}",
                                    definition.name,
                                    saved_path.display()
                                ));
                            }
                            Err(error) => {
                                last_error = Some(format!(
                                    "Saved custom theme {} could not be applied: {error}",
                                    saved_path.display()
                                ));
                            }
                        }
                    }
                    Err(error) => {
                        last_error = Some(format!(
                            "Saved custom theme {} could not be read: {error}",
                            saved_path.display()
                        ));
                    }
                }
            }
        }

        let runtime = Self {
            editor,
            path,
            text,
            last_message,
            last_error,
        };
        for tab in shell.tabs().tabs() {
            runtime.register_tab(&tab);
        }
        runtime
    }

    fn record_message(&mut self, message: String) {
        self.last_message = Some(message);
        self.last_error = None;
    }

    fn record_error(&mut self, error: impl Into<String>) {
        self.last_error = Some(error.into());
    }

    fn register_tab(&self, tab: &Tab) {
        if !tab.has_editor_document() {
            return;
        }
        self.editor.register_buffer(tab.engine().buffer());
        if let Some(workspace) = tab.split_workspace() {
            for pane in workspace.panes() {
                self.editor.register_buffer(pane.buffer());
            }
        }
    }
}

fn theme_file_error(path: &Path, error: impl std::fmt::Display) -> ThemeError {
    ThemeError::new(
        "file",
        format!("cannot save custom theme to {}: {error}", path.display()),
    )
}

fn read_theme_text(path: &Path) -> Result<String, ThemeError> {
    let file_error = |error| {
        ThemeError::new(
            "file",
            format!("cannot read theme file {}: {error}", path.display()),
        )
    };
    match read_exact_bounded(path, MAX_THEME_FILE_BYTES as u64)
        .map_err(|error| file_error(error.to_string()))?
    {
        BoundedRead::Bytes(bytes) => {
            String::from_utf8(bytes).map_err(|error| file_error(error.to_string()))
        }
        BoundedRead::TooLarge(_) => Err(file_error(format!(
            "theme exceeds {MAX_THEME_FILE_BYTES} bytes"
        ))),
    }
}

fn save_theme_text(path: &Path, text: &str) -> Result<(), ThemeError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| theme_file_error(path, error))?;
    }
    write_exact(path, text.as_bytes()).map_err(|error| theme_file_error(path, error))
}

impl PreferencesWiring {
    /// Path of the profile's saved custom theme, beside `settings.toml`.
    pub fn custom_theme_path(&self) -> Option<PathBuf> {
        self.custom_theme.borrow().path.clone()
    }

    /// The active applied custom theme, if any.
    pub fn custom_theme_active(&self) -> Option<ThemeDefinition> {
        self.custom_theme.borrow().editor.active()
    }

    /// CSS of the active custom theme, useful for diagnostics and tests.
    pub fn custom_theme_css(&self) -> Option<String> {
        self.custom_theme.borrow().editor.active_css()
    }

    /// Last editor/import text, used to initialize a reopened dialog.
    pub fn custom_theme_text(&self) -> String {
        self.custom_theme.borrow().text.clone()
    }

    /// Last custom theme status or error line.
    pub fn custom_theme_status(&self) -> Option<String> {
        let runtime = self.custom_theme.borrow();
        runtime
            .last_error
            .clone()
            .or_else(|| runtime.last_message.clone())
    }

    pub fn custom_theme_status_is_error(&self) -> bool {
        self.custom_theme.borrow().last_error.is_some()
    }

    /// Render an isolated preview without changing the active theme, buffers
    /// or the saved profile file.
    pub fn preview_custom_theme_text(&self, text: &str) -> Result<ThemePreview, ThemeError> {
        let result = {
            let mut runtime = self.custom_theme.borrow_mut();
            match runtime.editor.preview_text(text) {
                Ok(preview) => {
                    runtime.record_message(format!(
                        "Previewing custom theme `{}` (not applied)",
                        preview.theme().name
                    ));
                    Ok(preview)
                }
                Err(error) => {
                    runtime.record_error(error.to_string());
                    Err(error)
                }
            }
        };
        if let Err(error) = &result {
            if let Some(shell) = self.shell() {
                shell.show_status(StatusKind::Error, format!("Custom theme: {error}"));
            }
        }
        self.notify_dialog();
        result
    }

    /// Validate, apply and persist a custom theme.  Invalid TOML is rejected
    /// before anything changes; a failed profile write leaves both the active
    /// theme and the previously saved `theme.toml` intact.
    pub fn apply_custom_theme_text(&self, text: &str) -> Result<ThemeDefinition, ThemeError> {
        let definition = if text.len() > MAX_THEME_FILE_BYTES {
            Err(ThemeError::new(
                "file",
                format!("theme exceeds {MAX_THEME_FILE_BYTES} bytes"),
            ))
        } else {
            ThemeDefinition::parse(text)
        };
        let definition = match definition {
            Ok(definition) => definition,
            Err(error) => {
                self.record_custom_theme_error(&error);
                return Err(error);
            }
        };

        let mut runtime = self.custom_theme.borrow_mut();
        let previous = runtime.editor.active();
        let profile_path = runtime.path.clone();
        if let Err(error) = runtime.editor.apply_definition(&definition) {
            drop(runtime);
            self.record_custom_theme_error(&error);
            return Err(error);
        }
        if let Err(error) = profile_path
            .as_deref()
            .map(|path| save_theme_text(path, text))
            .transpose()
        {
            match previous {
                Some(previous) => {
                    let _ = runtime.editor.apply_definition(&previous);
                }
                None => {
                    runtime.editor.reset();
                }
            }
            drop(runtime);
            let selected = self.session.borrow().draft().appearance.theme;
            self.apply_theme_preview(selected);
            self.record_custom_theme_error(&error);
            return Err(error);
        }

        let message = match profile_path.as_deref() {
            Some(path) => format!(
                "Applied custom theme `{}` and saved {}",
                definition.name,
                path.display()
            ),
            None => format!("Applied custom theme `{}`", definition.name),
        };
        runtime.text = text.to_owned();
        runtime.record_message(message.clone());
        drop(runtime);
        if let Some(shell) = self.shell() {
            shell.show_status(StatusKind::Info, message);
        }
        self.notify_dialog();
        Ok(definition)
    }

    /// Remove the saved custom override and restore the built-in theme
    /// currently selected in the preferences draft.  A failed removal leaves
    /// the active custom theme and saved file intact.
    pub fn restore_builtin_theme(&self) -> Result<ThemeDefinition, ThemeError> {
        let mut runtime = self.custom_theme.borrow_mut();
        if let Some(path) = runtime.path.clone() {
            if path.exists() {
                if let Err(error) = fs::remove_file(&path) {
                    let error = ThemeError::new(
                        "file",
                        format!(
                            "cannot remove saved custom theme {}: {error}",
                            path.display()
                        ),
                    );
                    runtime.record_error(error.to_string());
                    drop(runtime);
                    self.report_custom_theme_failure(&error);
                    return Err(error);
                }
            }
        }
        let reset = runtime.editor.reset();
        runtime.record_message("Restored built-in theme".to_owned());
        drop(runtime);

        let settings = self.session.borrow().draft().clone();
        self.apply_theme_preview(settings.appearance.theme);
        if let Some(shell) = self.shell() {
            shell.show_status(StatusKind::Info, "Restored built-in theme");
        }
        self.notify_dialog();
        Ok(reset)
    }

    /// Read a theme TOML file into the editor without applying or writing it.
    pub fn read_custom_theme_file(&self, path: &Path) -> Result<String, ThemeError> {
        let result = read_theme_text(path);
        {
            let mut runtime = self.custom_theme.borrow_mut();
            match &result {
                Ok(text) => {
                    runtime.text = text.clone();
                    runtime.record_message(format!(
                        "Loaded {} into the editor; Preview or Apply Custom Theme",
                        path.display()
                    ));
                }
                Err(error) => runtime.record_error(error.to_string()),
            }
        }
        if let Err(error) = &result {
            if let Some(shell) = self.shell() {
                shell.show_status(StatusKind::Error, format!("Custom theme: {error}"));
            }
        }
        self.notify_dialog();
        result
    }

    /// Export the active custom theme (or the built-in palette when no custom
    /// theme is active) via [`ThemeEditor::export_to`].
    pub fn export_custom_theme_to(&self, path: &Path) -> Result<(), ThemeError> {
        let result = {
            let runtime = self.custom_theme.borrow();
            runtime.editor.export_to(path)
        };
        {
            let mut runtime = self.custom_theme.borrow_mut();
            match &result {
                Ok(()) => runtime.record_message(format!("Exported theme to {}", path.display())),
                Err(error) => runtime.record_error(error.to_string()),
            }
        }
        match &result {
            Ok(()) => {
                if let Some(shell) = self.shell() {
                    shell.show_status(
                        StatusKind::Info,
                        format!("Exported theme to {}", path.display()),
                    );
                }
            }
            Err(error) => {
                if let Some(shell) = self.shell() {
                    shell.show_status(StatusKind::Error, format!("Custom theme: {error}"));
                }
            }
        }
        self.notify_dialog();
        result
    }

    pub(super) fn register_custom_theme_tab(&self, tab: &Tab) {
        self.custom_theme.borrow().register_tab(tab);
    }

    pub(super) fn custom_theme_reapply(&self) {
        self.custom_theme.borrow().editor.reapply();
    }

    fn record_custom_theme_error(&self, error: &ThemeError) {
        let mut runtime = self.custom_theme.borrow_mut();
        runtime.record_error(error.to_string());
        drop(runtime);
        self.report_custom_theme_failure(error);
    }

    fn report_custom_theme_failure(&self, error: &ThemeError) {
        if let Some(shell) = self.shell() {
            shell.show_status(StatusKind::Error, format!("Custom theme: {error}"));
        }
        self.notify_dialog();
    }
}

/// Appearance-page controls for editing, previewing, importing, exporting and
/// applying custom themes.
pub struct CustomThemePanel {
    root: gtk::Box,
    text_view: gtk::TextView,
    preview_button: gtk::Button,
    apply_button: gtk::Button,
    import_button: gtk::Button,
    export_button: gtk::Button,
    restore_button: gtk::Button,
    status: gtk::Label,
    preview_holder: gtk::Box,
    preview: RefCell<Option<ThemePreview>>,
    chooser: RefCell<Option<gtk::FileChooserNative>>,
    wiring: Weak<PreferencesWiring>,
}

impl CustomThemePanel {
    pub(super) fn new(wiring: &Rc<PreferencesWiring>) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let heading = gtk::Label::new(Some(
            "Custom theme — edit or import versioned TOML, then Preview or Apply Custom Theme.",
        ));
        heading.set_xalign(0.0);
        heading.set_wrap(true);
        root.append(&heading);

        let text_view = gtk::TextView::new();
        text_view.set_monospace(true);
        text_view.set_wrap_mode(gtk::WrapMode::None);
        text_view.buffer().set_text(&wiring.custom_theme_text());
        let text_scroll = gtk::ScrolledWindow::new();
        text_scroll.set_min_content_height(180);
        text_scroll.set_hexpand(true);
        text_scroll.set_child(Some(&text_view));
        root.append(&text_scroll);

        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let preview_button = gtk::Button::with_label("Preview Custom Theme");
        let apply_button = gtk::Button::with_label("Apply Custom Theme");
        let import_button = gtk::Button::with_label("Import TOML…");
        let export_button = gtk::Button::with_label("Export Theme…");
        let restore_button = gtk::Button::with_label("Restore Built-in Theme");
        buttons.append(&preview_button);
        buttons.append(&apply_button);
        buttons.append(&import_button);
        buttons.append(&export_button);
        buttons.append(&restore_button);
        root.append(&buttons);

        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.set_selectable(true);
        root.append(&status);

        let preview_holder = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.append(&preview_holder);

        let panel = Rc::new(Self {
            root,
            text_view,
            preview_button,
            apply_button,
            import_button,
            export_button,
            restore_button,
            status,
            preview_holder,
            preview: RefCell::new(None),
            chooser: RefCell::new(None),
            wiring: Rc::downgrade(wiring),
        });
        panel.connect_signals();
        panel.refresh(wiring);
        panel
    }

    fn connect_signals(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.preview_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.preview_text();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.apply_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.apply_text();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.restore_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.restore_builtin();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.import_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.choose_import_file();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.export_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.choose_export_file();
                }
            });
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn text_view(&self) -> &gtk::TextView {
        &self.text_view
    }

    pub fn text(&self) -> String {
        let buffer = self.text_view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .to_string()
    }

    pub fn set_text(&self, text: &str) {
        self.text_view.buffer().set_text(text);
    }

    pub fn preview_button(&self) -> &gtk::Button {
        &self.preview_button
    }

    pub fn apply_button(&self) -> &gtk::Button {
        &self.apply_button
    }

    pub fn import_button(&self) -> &gtk::Button {
        &self.import_button
    }

    pub fn export_button(&self) -> &gtk::Button {
        &self.export_button
    }

    pub fn restore_button(&self) -> &gtk::Button {
        &self.restore_button
    }

    pub fn status_label(&self) -> &gtk::Label {
        &self.status
    }

    pub fn status_text(&self) -> String {
        self.status.text().to_string()
    }

    pub fn status_is_error(&self) -> bool {
        self.status.has_css_class("error")
    }

    pub fn preview_holder(&self) -> &gtk::Box {
        &self.preview_holder
    }

    pub fn has_preview(&self) -> bool {
        self.preview.borrow().is_some()
    }

    fn set_status(&self, text: &str, error: bool) {
        self.status.set_text(text);
        if error {
            self.status.add_css_class("error");
        } else {
            self.status.remove_css_class("error");
        }
    }

    fn clear_preview(&self) {
        while let Some(child) = self.preview_holder.first_child() {
            self.preview_holder.remove(&child);
        }
        *self.preview.borrow_mut() = None;
    }

    pub(super) fn refresh(&self, wiring: &PreferencesWiring) {
        if let Some(status) = wiring.custom_theme_status() {
            self.set_status(&status, wiring.custom_theme_status_is_error());
        }
    }

    /// Preview the current editor text in an isolated widget without changing
    /// the active theme or saved file.
    pub fn preview_text(&self) {
        let Some(wiring) = self.wiring.upgrade() else {
            return;
        };
        let text = self.text();
        match wiring.preview_custom_theme_text(&text) {
            Ok(preview) => {
                let widget = preview.widget().clone();
                self.clear_preview();
                *self.preview.borrow_mut() = Some(preview);
                self.preview_holder.append(&widget);
                self.refresh(&wiring);
            }
            Err(_) => {
                self.clear_preview();
                self.refresh(&wiring);
            }
        }
    }

    /// Apply and persist the current editor text explicitly.
    pub fn apply_text(&self) {
        let Some(wiring) = self.wiring.upgrade() else {
            return;
        };
        let text = self.text();
        let _ = wiring.apply_custom_theme_text(&text);
        self.refresh(&wiring);
    }

    /// Restore the built-in theme currently selected in Preferences.
    pub fn restore_builtin(&self) {
        let Some(wiring) = self.wiring.upgrade() else {
            return;
        };
        if wiring.restore_builtin_theme().is_ok() {
            self.clear_preview();
        }
        self.refresh(&wiring);
    }

    /// Load a TOML file into the editor without applying it.
    pub fn import_from_path(&self, path: &Path) -> bool {
        let Some(wiring) = self.wiring.upgrade() else {
            return false;
        };
        match wiring.read_custom_theme_file(path) {
            Ok(text) => {
                self.set_text(&text);
                self.refresh(&wiring);
                true
            }
            Err(_) => {
                self.refresh(&wiring);
                false
            }
        }
    }

    /// Export the active theme to `path` without changing active state.
    pub fn export_to_path(&self, path: &Path) -> bool {
        let Some(wiring) = self.wiring.upgrade() else {
            return false;
        };
        let result = wiring.export_custom_theme_to(path).is_ok();
        self.refresh(&wiring);
        result
    }

    fn choose_import_file(self: &Rc<Self>) {
        if self.chooser.borrow().is_some() {
            return;
        }
        let Some(wiring) = self.wiring.upgrade() else {
            return;
        };
        let Some(shell) = wiring.shell() else {
            return;
        };
        let chooser = gtk::FileChooserNative::new(
            Some("Import Custom Theme TOML"),
            Some(shell.window()),
            gtk::FileChooserAction::Open,
            Some("_Open"),
            Some("_Cancel"),
        );
        chooser.set_modal(true);
        let weak = Rc::downgrade(self);
        chooser.connect_response(move |chooser, response| {
            let Some(panel) = weak.upgrade() else {
                return;
            };
            panel.chooser.borrow_mut().take();
            if response == gtk::ResponseType::Accept {
                match chooser.file().and_then(|file| file.path()) {
                    Some(path) => {
                        panel.import_from_path(&path);
                    }
                    None => panel.set_status("Choose a local TOML file to import", true),
                }
            }
        });
        *self.chooser.borrow_mut() = Some(chooser.clone());
        chooser.show();
    }

    fn choose_export_file(self: &Rc<Self>) {
        if self.chooser.borrow().is_some() {
            return;
        }
        let Some(wiring) = self.wiring.upgrade() else {
            return;
        };
        let Some(shell) = wiring.shell() else {
            return;
        };
        let chooser = gtk::FileChooserNative::new(
            Some("Export Custom Theme TOML"),
            Some(shell.window()),
            gtk::FileChooserAction::Save,
            Some("_Save"),
            Some("_Cancel"),
        );
        chooser.set_modal(true);
        chooser.set_current_name("theme.toml");
        let weak = Rc::downgrade(self);
        chooser.connect_response(move |chooser, response| {
            let Some(panel) = weak.upgrade() else {
                return;
            };
            panel.chooser.borrow_mut().take();
            if response == gtk::ResponseType::Accept {
                match chooser.file().and_then(|file| file.path()) {
                    Some(path) => {
                        panel.export_to_path(&path);
                    }
                    None => panel.set_status("Choose a local file to export the theme", true),
                }
            }
        });
        *self.chooser.borrow_mut() = Some(chooser.clone());
        chooser.show();
    }
}
