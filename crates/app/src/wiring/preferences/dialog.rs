//! GTK preferences dialog and toolbar editor (T098).
//!
//! The dialog edits the wiring draft only.  Theme, view, shortcut and toolbar
//! changes preview on the real shell and are reverted by Cancel or the window
//! close button; Apply persists the versioned TOML file (and pending macro
//! library).  Defaults resets the draft controls without writing to disk.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gtk::glib;
use gtk::prelude::*;

use rustpad_settings::config::{
    EditorSettings, FormatterKind, Theme as SettingsTheme, UserCommand as SettingsUserCommand,
};

use super::PreferencesWiring;

const DEFAULT_LANGUAGES: [(&str, &str); 5] = [
    ("auto", "Automatic"),
    ("plain", "Plain Text"),
    ("json", "JSON"),
    ("xml", "XML"),
    ("rust", "Rust"),
];

/// The live preferences dialog window and its widget handles.
pub struct PreferencesDialog {
    window: gtk::Window,
    // GTK disconnects the transient during child disposal. Retain the GObject
    // even if the editor window was destroyed before the dialog's last handle.
    transient_parent: Option<gtk::Window>,
    wiring: Weak<PreferencesWiring>,
    updating: Cell<bool>,
    closing: Cell<bool>,
    notebook: gtk::Notebook,

    // Editor page.
    syntax_check: gtk::CheckButton,
    line_numbers_check: gtk::CheckButton,
    word_wrap_check: gtk::CheckButton,
    tab_size_spin: gtk::SpinButton,
    insert_spaces_check: gtk::CheckButton,
    auto_indent_check: gtk::CheckButton,
    smart_home_check: gtk::CheckButton,
    show_whitespace_check: gtk::CheckButton,
    highlight_line_check: gtk::CheckButton,
    bracket_check: gtk::CheckButton,
    trim_spaces_check: gtk::CheckButton,
    final_newline_check: gtk::CheckButton,
    default_language_dropdown: gtk::DropDown,

    // Appearance and toolbar page.
    theme_dropdown: gtk::DropDown,
    font_family_entry: gtk::Entry,
    font_size_spin: gtk::SpinButton,
    show_toolbar_check: gtk::CheckButton,
    toolbar_box: gtk::Box,
    reset_toolbar_button: gtk::Button,
    preview_holder: gtk::Box,
    preview: RefCell<Option<crate::appearance::ThemePreview>>,
    custom_theme: Rc<super::custom_theme::CustomThemePanel>,

    // Shortcuts page.
    shortcuts_panel: Rc<crate::keymap::ShortcutsPanel>,

    // Tools and configured commands page.
    json_formatter_check: gtk::CheckButton,
    xml_formatter_check: gtk::CheckButton,
    commands_box: gtk::Box,
    command_id_entry: gtk::Entry,
    command_label_entry: gtk::Entry,
    command_program_entry: gtk::Entry,
    command_args_view: gtk::TextView,
    command_args_json: gtk::CheckButton,
    command_timeout_spin: gtk::SpinButton,
    command_output_spin: gtk::SpinButton,
    command_message: gtk::Label,
    command_save_button: gtk::Button,
    command_cancel_button: gtk::Button,

    // Macros page.
    macro_name_entry: gtk::Entry,
    macro_repetitions_spin: gtk::SpinButton,
    macros_box: gtk::Box,
    macro_status: gtk::Label,
    record_button: gtk::Button,
    cancel_macro_button: gtk::Button,

    // Footer.
    apply_button: gtk::Button,
    cancel_button: gtk::Button,
    defaults_button: gtk::Button,
    status_label: gtk::Label,
    diagnostics_label: gtk::Label,
}

impl Drop for PreferencesDialog {
    fn drop(&mut self) {
        if self.transient_parent.is_some() {
            self.window.set_transient_for(None::<&gtk::Window>);
        }
    }
}

fn theme_index(theme: SettingsTheme) -> u32 {
    match theme {
        SettingsTheme::FollowSystem => 0,
        SettingsTheme::Light => 1,
        SettingsTheme::Dark => 2,
    }
}

fn theme_from_index(index: u32) -> SettingsTheme {
    match index {
        1 => SettingsTheme::Light,
        2 => SettingsTheme::Dark,
        _ => SettingsTheme::FollowSystem,
    }
}

fn page_box() -> gtk::Box {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 8);
    page.set_margin_top(12);
    page.set_margin_bottom(12);
    page.set_margin_start(12);
    page.set_margin_end(12);
    page
}

fn add_row(grid: &gtk::Grid, row: i32, label: &str, widget: &impl IsA<gtk::Widget>) {
    let heading = gtk::Label::new(Some(label));
    heading.set_xalign(0.0);
    grid.attach(&heading, 0, row, 1, 1);
    let child = widget.upcast_ref::<gtk::Widget>();
    child.set_hexpand(true);
    grid.attach(child, 1, row, 1, 1);
}

fn command_args_text(view: &gtk::TextView) -> String {
    let buffer = view.buffer();
    buffer
        .text(&buffer.start_iter(), &buffer.end_iter(), true)
        .to_string()
}

fn line_arguments(args: &[String]) -> Option<String> {
    let text = args.join("\n");
    (!args.iter().any(|arg| arg.contains(['\n', '\r']))
        && text.lines().eq(args.iter().map(String::as_str)))
    .then_some(text)
}

fn parse_command_args(raw: &str, json: bool) -> Result<Vec<String>, String> {
    if json {
        rustpad_extensions::serde_json::from_str(raw).map_err(|error| error.to_string())
    } else {
        Ok(raw.lines().map(str::to_owned).collect())
    }
}

fn json_arguments(args: &[String]) -> String {
    rustpad_extensions::serde_json::to_string_pretty(args).expect("strings serialize to JSON")
}

impl PreferencesDialog {
    fn build(wiring: &Rc<PreferencesWiring>) -> Rc<Self> {
        let transient_parent = wiring.shell().map(|shell| shell.window().clone());
        let window = gtk::Window::builder()
            .title("RustPad Preferences")
            .modal(false)
            .destroy_with_parent(true)
            .default_width(780)
            .default_height(620)
            .build();
        window.set_transient_for(transient_parent.as_ref());

        let notebook = gtk::Notebook::new();
        notebook.set_hexpand(true);
        notebook.set_vexpand(true);

        // ── Editor page ────────────────────────────────────────────────
        let editor_page = page_box();
        let editor_grid = gtk::Grid::new();
        editor_grid.set_row_spacing(6);
        editor_grid.set_column_spacing(10);
        let syntax_check = gtk::CheckButton::with_label("Syntax highlighting");
        let line_numbers_check = gtk::CheckButton::with_label("Show line numbers");
        let word_wrap_check = gtk::CheckButton::with_label("Word wrap");
        let tab_size_spin = gtk::SpinButton::with_range(1.0, 16.0, 1.0);
        tab_size_spin.set_numeric(true);
        let insert_spaces_check = gtk::CheckButton::with_label("Insert spaces instead of tabs");
        let auto_indent_check = gtk::CheckButton::with_label("Auto indent");
        let smart_home_check = gtk::CheckButton::with_label("Smart Home");
        let show_whitespace_check = gtk::CheckButton::with_label("Show whitespace markers");
        let highlight_line_check = gtk::CheckButton::with_label("Highlight current line");
        let bracket_check = gtk::CheckButton::with_label("Bracket matching");
        let trim_spaces_check = gtk::CheckButton::with_label("Trim trailing whitespace on save");
        let final_newline_check = gtk::CheckButton::with_label("Ensure final newline on save");
        let default_language_dropdown =
            gtk::DropDown::from_strings(&DEFAULT_LANGUAGES.map(|(_, label)| label));
        let mut row = 0;
        add_row(&editor_grid, row, "Highlighting", &syntax_check);
        row += 1;
        add_row(&editor_grid, row, "Line numbers", &line_numbers_check);
        row += 1;
        add_row(&editor_grid, row, "Word wrap", &word_wrap_check);
        row += 1;
        add_row(&editor_grid, row, "Tab size", &tab_size_spin);
        row += 1;
        add_row(&editor_grid, row, "Indentation", &insert_spaces_check);
        row += 1;
        add_row(&editor_grid, row, "New lines", &auto_indent_check);
        row += 1;
        add_row(&editor_grid, row, "Home key", &smart_home_check);
        row += 1;
        add_row(&editor_grid, row, "Whitespace", &show_whitespace_check);
        row += 1;
        add_row(&editor_grid, row, "Current line", &highlight_line_check);
        row += 1;
        add_row(&editor_grid, row, "Brackets", &bracket_check);
        row += 1;
        add_row(&editor_grid, row, "Save", &trim_spaces_check);
        row += 1;
        add_row(&editor_grid, row, "Final newline", &final_newline_check);
        row += 1;
        add_row(
            &editor_grid,
            row,
            "New tab language",
            &default_language_dropdown,
        );
        editor_page.append(&editor_grid);
        notebook.append_page(&editor_page, Some(&gtk::Label::new(Some("Editor"))));

        // ── Appearance and toolbar page ────────────────────────────────
        let appearance_page = page_box();
        let appearance_grid = gtk::Grid::new();
        appearance_grid.set_row_spacing(6);
        appearance_grid.set_column_spacing(10);
        let theme_dropdown = gtk::DropDown::from_strings(&["Follow System", "Light", "Dark"]);
        let font_family_entry = gtk::Entry::new();
        font_family_entry.set_max_length(128);
        font_family_entry.set_placeholder_text(Some("Monospace"));
        let font_size_spin = gtk::SpinButton::with_range(6.0, 72.0, 1.0);
        font_size_spin.set_numeric(true);
        let show_toolbar_check = gtk::CheckButton::with_label("Show toolbar");
        add_row(&appearance_grid, 0, "Theme", &theme_dropdown);
        add_row(&appearance_grid, 1, "Font family", &font_family_entry);
        add_row(&appearance_grid, 2, "Font size", &font_size_spin);
        add_row(&appearance_grid, 3, "Toolbar", &show_toolbar_check);
        appearance_page.append(&appearance_grid);

        let preview_holder = gtk::Box::new(gtk::Orientation::Vertical, 4);
        appearance_page.append(&preview_holder);
        let custom_theme_panel = super::custom_theme::CustomThemePanel::new(wiring);
        appearance_page.append(custom_theme_panel.widget());

        let toolbar_heading = gtk::Label::new(Some(
            "Toolbar buttons — reorder with Up/Down, toggle visibility, or reset to defaults. Menus and shortcuts remain available.",
        ));
        toolbar_heading.set_xalign(0.0);
        toolbar_heading.set_wrap(true);
        appearance_page.append(&toolbar_heading);

        let toolbar_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let toolbar_scroll = gtk::ScrolledWindow::new();
        toolbar_scroll.set_min_content_height(170);
        toolbar_scroll.set_hexpand(true);
        toolbar_scroll.set_child(Some(&toolbar_box));
        appearance_page.append(&toolbar_scroll);
        let reset_toolbar_button = gtk::Button::with_label("Reset Toolbar");
        reset_toolbar_button.set_halign(gtk::Align::Start);
        appearance_page.append(&reset_toolbar_button);

        notebook.append_page(
            &appearance_page,
            Some(&gtk::Label::new(Some("Appearance & Toolbar"))),
        );

        // ── Shortcuts page ─────────────────────────────────────────────
        let shortcuts_panel = crate::keymap::ShortcutsPanel::new(wiring.keymap_ui());
        notebook.append_page(
            shortcuts_panel.widget(),
            Some(&gtk::Label::new(Some("Shortcuts"))),
        );

        // ── Tools and configured commands page ─────────────────────────
        let tools_page = page_box();
        let formatter_grid = gtk::Grid::new();
        formatter_grid.set_row_spacing(6);
        formatter_grid.set_column_spacing(10);
        let json_formatter_check = gtk::CheckButton::with_label("Enable JSON formatter");
        let xml_formatter_check = gtk::CheckButton::with_label("Enable XML formatter");
        add_row(
            &formatter_grid,
            0,
            "Built-in formatters",
            &json_formatter_check,
        );
        add_row(&formatter_grid, 1, "XML formatter", &xml_formatter_check);
        tools_page.append(&formatter_grid);

        let command_heading = gtk::Label::new(Some(
            "Run commands from Tools > User Commands. Enter one argument per line or use a JSON array for empty and multiline arguments.",
        ));
        command_heading.set_xalign(0.0);
        command_heading.set_wrap(true);
        tools_page.append(&command_heading);
        let command_grid = gtk::Grid::new();
        command_grid.set_row_spacing(4);
        command_grid.set_column_spacing(8);
        let command_id_entry = gtk::Entry::new();
        command_id_entry.set_placeholder_text(Some("id"));
        let command_label_entry = gtk::Entry::new();
        command_label_entry.set_placeholder_text(Some("Label"));
        let command_program_entry = gtk::Entry::new();
        command_program_entry.set_placeholder_text(Some("/usr/bin/printf"));
        let command_args_view = gtk::TextView::new();
        command_args_view.set_monospace(true);
        let command_args_scroll = gtk::ScrolledWindow::new();
        command_args_scroll.set_min_content_height(64);
        command_args_scroll.set_hexpand(true);
        command_args_scroll.set_child(Some(&command_args_view));
        let command_args_json = gtk::CheckButton::with_label("Use a JSON array");
        let command_timeout_spin = gtk::SpinButton::with_range(1.0, 3_600_000.0, 500.0);
        command_timeout_spin.set_numeric(true);
        command_timeout_spin.set_value(10_000.0);
        let command_output_spin = gtk::SpinButton::with_range(1.0, 1_073_741_824.0, 1024.0);
        command_output_spin.set_numeric(true);
        command_output_spin.set_value(1_048_576.0);
        add_row(&command_grid, 0, "Command id", &command_id_entry);
        add_row(&command_grid, 1, "Label", &command_label_entry);
        add_row(&command_grid, 2, "Program", &command_program_entry);
        add_row(&command_grid, 3, "Arguments", &command_args_scroll);
        add_row(&command_grid, 4, "Argument format", &command_args_json);
        add_row(&command_grid, 5, "Timeout (ms)", &command_timeout_spin);
        add_row(&command_grid, 6, "Max output bytes", &command_output_spin);
        tools_page.append(&command_grid);
        let command_buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let save_command_button = gtk::Button::with_label("Add / Update Command");
        let cancel_commands_button = gtk::Button::with_label("Cancel Running");
        command_buttons.append(&save_command_button);
        command_buttons.append(&cancel_commands_button);
        tools_page.append(&command_buttons);
        let command_message = gtk::Label::new(None);
        command_message.set_xalign(0.0);
        command_message.set_wrap(true);
        tools_page.append(&command_message);
        let commands_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let commands_scroll = gtk::ScrolledWindow::new();
        commands_scroll.set_min_content_height(100);
        commands_scroll.set_hexpand(true);
        commands_scroll.set_child(Some(&commands_box));
        tools_page.append(&commands_scroll);
        notebook.append_page(
            &tools_page,
            Some(&gtk::Label::new(Some("Tools & Commands"))),
        );

        // ── Macros page ────────────────────────────────────────────────
        let macros_page = page_box();
        let macro_hint = gtk::Label::new(Some(
            "Record supported editor commands, save them by name, and replay them on the active document. Each replay run is one Undo step; read-only documents and cancelled runs are refused or stopped safely.",
        ));
        macro_hint.set_xalign(0.0);
        macro_hint.set_wrap(true);
        macros_page.append(&macro_hint);
        let macro_controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let macro_name_entry = gtk::Entry::new();
        macro_name_entry.set_placeholder_text(Some("Macro name"));
        macro_name_entry.set_hexpand(true);
        let record_button = gtk::Button::with_label("Record Macro");
        let macro_repetitions_spin = gtk::SpinButton::with_range(1.0, 1000.0, 1.0);
        macro_repetitions_spin.set_numeric(true);
        macro_repetitions_spin.set_value(1.0);
        let cancel_macro_button = gtk::Button::with_label("Cancel Macro");
        macro_controls.append(&macro_name_entry);
        macro_controls.append(&record_button);
        macro_controls.append(&gtk::Label::new(Some("Repeats")));
        macro_controls.append(&macro_repetitions_spin);
        macro_controls.append(&cancel_macro_button);
        macros_page.append(&macro_controls);
        let macro_status = gtk::Label::new(None);
        macro_status.set_xalign(0.0);
        macro_status.set_wrap(true);
        macros_page.append(&macro_status);
        let macros_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let macros_scroll = gtk::ScrolledWindow::new();
        macros_scroll.set_min_content_height(180);
        macros_scroll.set_hexpand(true);
        macros_scroll.set_child(Some(&macros_box));
        macros_page.append(&macros_scroll);
        notebook.append_page(&macros_page, Some(&gtk::Label::new(Some("Macros"))));

        // ── Footer ─────────────────────────────────────────────────────
        let diagnostics_label = gtk::Label::new(None);
        diagnostics_label.set_xalign(0.0);
        diagnostics_label.set_wrap(true);
        diagnostics_label.set_selectable(true);
        let status_label = gtk::Label::new(None);
        status_label.set_xalign(0.0);
        status_label.set_wrap(true);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let defaults_button = gtk::Button::with_label("Defaults");
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        let cancel_button = gtk::Button::with_label("Cancel");
        let apply_button = gtk::Button::with_label("Apply");
        buttons.append(&defaults_button);
        buttons.append(&spacer);
        buttons.append(&cancel_button);
        buttons.append(&apply_button);

        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_margin_top(8);
        root.set_margin_bottom(10);
        root.set_margin_start(10);
        root.set_margin_end(10);
        root.append(&notebook);
        root.append(&diagnostics_label);
        root.append(&status_label);
        root.append(&buttons);
        window.set_child(Some(&root));

        Rc::new(Self {
            window,
            transient_parent,
            wiring: Rc::downgrade(wiring),
            updating: Cell::new(false),
            closing: Cell::new(false),
            notebook,
            syntax_check,
            line_numbers_check,
            word_wrap_check,
            tab_size_spin,
            insert_spaces_check,
            auto_indent_check,
            smart_home_check,
            show_whitespace_check,
            highlight_line_check,
            bracket_check,
            trim_spaces_check,
            final_newline_check,
            default_language_dropdown,
            theme_dropdown,
            font_family_entry,
            font_size_spin,
            show_toolbar_check,
            toolbar_box,
            reset_toolbar_button,
            preview_holder,
            preview: RefCell::new(None),
            custom_theme: custom_theme_panel,
            shortcuts_panel,
            json_formatter_check,
            xml_formatter_check,
            commands_box,
            command_id_entry,
            command_label_entry,
            command_program_entry,
            command_args_view,
            command_args_json,
            command_timeout_spin,
            command_output_spin,
            command_message,
            command_save_button: save_command_button,
            command_cancel_button: cancel_commands_button,
            macro_name_entry,
            macro_repetitions_spin,
            macros_box,
            macro_status,
            record_button,
            cancel_macro_button,
            apply_button,
            cancel_button,
            defaults_button,
            status_label,
            diagnostics_label,
        })
    }

    fn connect_signals(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.command_args_json.connect_toggled(move |check| {
            if let Some(dialog) = weak.upgrade().filter(|dialog| !dialog.updating.get()) {
                dialog.change_command_arg_format(check.is_active());
            }
        });

        // Editor checkboxes.
        type EditorToggle = fn(&mut EditorSettings, bool);
        let toggles: Vec<(&gtk::CheckButton, EditorToggle)> = vec![
            (&self.syntax_check, |e, v| e.syntax_highlighting = v),
            (&self.line_numbers_check, |e, v| e.show_line_numbers = v),
            (&self.word_wrap_check, |e, v| e.word_wrap = v),
            (&self.insert_spaces_check, |e, v| e.insert_spaces = v),
            (&self.auto_indent_check, |e, v| e.auto_indent = v),
            (&self.smart_home_check, |e, v| e.smart_home = v),
            (&self.show_whitespace_check, |e, v| e.show_whitespace = v),
            (&self.highlight_line_check, |e, v| {
                e.highlight_current_line = v
            }),
            (&self.bracket_check, |e, v| e.bracket_matching = v),
            (&self.trim_spaces_check, |e, v| {
                e.trim_trailing_whitespace_on_save = v
            }),
            (&self.final_newline_check, |e, v| e.ensure_final_newline = v),
        ];
        for (check, setter) in toggles {
            let weak = Rc::downgrade(self);
            check.connect_toggled(move |check| {
                let Some(dialog) = weak.upgrade() else {
                    return;
                };
                if dialog.updating.get() {
                    return;
                }
                if let Some(wiring) = dialog.wiring() {
                    let active = check.is_active();
                    wiring.update_editor(|editor| setter(editor, active));
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.tab_size_spin.connect_value_changed(move |spin| {
                let Some(dialog) = weak.upgrade() else {
                    return;
                };
                if dialog.updating.get() {
                    return;
                }
                if let Some(wiring) = dialog.wiring() {
                    let size = (spin.value().round() as usize).clamp(1, 16);
                    wiring.update_editor(|editor| editor.tab_size = size);
                }
            });
        }

        {
            let weak = Rc::downgrade(self);
            self.default_language_dropdown
                .connect_selected_notify(move |dropdown| {
                    let Some(dialog) = weak.upgrade().filter(|dialog| !dialog.updating.get())
                    else {
                        return;
                    };
                    if let (Some(wiring), Some((id, _))) = (
                        dialog.wiring(),
                        DEFAULT_LANGUAGES.get(dropdown.selected() as usize),
                    ) {
                        wiring.update_editor(|editor| editor.default_language = (*id).to_owned());
                    }
                });
        }

        // Theme and font previews.
        {
            let weak = Rc::downgrade(self);
            self.theme_dropdown
                .connect_selected_notify(move |dropdown| {
                    let Some(dialog) = weak.upgrade() else {
                        return;
                    };
                    if dialog.updating.get() {
                        return;
                    }
                    if let Some(wiring) = dialog.wiring() {
                        wiring.preview_theme(theme_from_index(dropdown.selected()));
                    }
                });
        }
        {
            let weak = Rc::downgrade(self);
            self.font_family_entry.connect_changed(move |_| {
                let Some(dialog) = weak.upgrade() else {
                    return;
                };
                if dialog.updating.get() {
                    return;
                }
                dialog.apply_font_controls();
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.font_size_spin.connect_value_changed(move |_| {
                let Some(dialog) = weak.upgrade() else {
                    return;
                };
                if dialog.updating.get() {
                    return;
                }
                dialog.apply_font_controls();
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.show_toolbar_check.connect_toggled(move |check| {
                let Some(dialog) = weak.upgrade() else {
                    return;
                };
                if dialog.updating.get() {
                    return;
                }
                if let Some(wiring) = dialog.wiring() {
                    wiring.set_show_toolbar(check.is_active());
                    dialog.refresh_toolbar_list();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.reset_toolbar_button.connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    if let Some(wiring) = dialog.wiring() {
                        wiring.reset_toolbar();
                    }
                    dialog.refresh_from_wiring();
                }
            });
        }

        // Tools formatters and commands.
        {
            let weak = Rc::downgrade(self);
            self.json_formatter_check.connect_toggled(move |check| {
                let Some(dialog) = weak.upgrade() else {
                    return;
                };
                if dialog.updating.get() {
                    return;
                }
                if let Some(wiring) = dialog.wiring() {
                    wiring.set_formatter_enabled(FormatterKind::Json, check.is_active());
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.xml_formatter_check.connect_toggled(move |check| {
                let Some(dialog) = weak.upgrade() else {
                    return;
                };
                if dialog.updating.get() {
                    return;
                }
                if let Some(wiring) = dialog.wiring() {
                    wiring.set_formatter_enabled(FormatterKind::Xml, check.is_active());
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.command_save_button.connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    dialog.save_command_from_fields();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.command_cancel_button.connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    if let Some(wiring) = dialog.wiring() {
                        let count = wiring.cancel_user_commands();
                        dialog
                            .command_message
                            .set_text(&format!("Cancelling {count} running command(s)"));
                    }
                }
            });
        }

        // Footer buttons.
        {
            let weak = Rc::downgrade(self);
            self.apply_button.connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    dialog.apply_now();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.cancel_button.connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    dialog.cancel_and_close();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.defaults_button.connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    dialog.reset_defaults_now();
                }
            });
        }

        // Macro controls.
        {
            let weak = Rc::downgrade(self);
            self.record_button.connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    dialog.toggle_recording();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.cancel_macro_button.connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    if let Some(wiring) = dialog.wiring() {
                        wiring.cancel_macro();
                        dialog.refresh_macros_list();
                    }
                }
            });
        }

        // Window close reverts unapplied previews (Cancel semantics).
        {
            let weak = Rc::downgrade(self);
            self.window.connect_close_request(move |window| {
                window.set_transient_for(None::<&gtk::Window>);
                if let Some(dialog) = weak.upgrade() {
                    if !dialog.closing.get() {
                        dialog.closing.set(true);
                        if let Some(wiring) = dialog.wiring() {
                            wiring.clear_dialog(&dialog);
                            wiring.cancel();
                        }
                    }
                }
                glib::Propagation::Proceed
            });
        }
    }

    pub fn window(&self) -> &gtk::Window {
        &self.window
    }

    pub fn notebook(&self) -> &gtk::Notebook {
        &self.notebook
    }

    pub fn wiring(&self) -> Option<Rc<PreferencesWiring>> {
        self.wiring.upgrade()
    }

    pub fn apply_button(&self) -> &gtk::Button {
        &self.apply_button
    }

    pub fn cancel_button(&self) -> &gtk::Button {
        &self.cancel_button
    }

    pub fn defaults_button(&self) -> &gtk::Button {
        &self.defaults_button
    }

    pub fn defaults_control(&self) -> &gtk::Button {
        &self.defaults_button
    }

    pub fn toolbar_box(&self) -> &gtk::Box {
        &self.toolbar_box
    }

    pub fn reset_toolbar_button(&self) -> &gtk::Button {
        &self.reset_toolbar_button
    }

    pub fn theme_dropdown(&self) -> &gtk::DropDown {
        &self.theme_dropdown
    }

    #[cfg(test)]
    pub(super) fn default_language_dropdown(&self) -> &gtk::DropDown {
        &self.default_language_dropdown
    }

    pub fn custom_theme_panel(&self) -> Rc<super::custom_theme::CustomThemePanel> {
        self.custom_theme.clone()
    }

    pub fn custom_theme_text(&self) -> String {
        self.custom_theme.text()
    }

    pub fn set_custom_theme_text(&self, text: &str) {
        self.custom_theme.set_text(text);
    }

    pub fn custom_theme_status_text(&self) -> String {
        self.custom_theme.status_text()
    }

    pub fn custom_theme_preview_button(&self) -> &gtk::Button {
        self.custom_theme.preview_button()
    }

    pub fn custom_theme_apply_button(&self) -> &gtk::Button {
        self.custom_theme.apply_button()
    }

    pub fn custom_theme_import_button(&self) -> &gtk::Button {
        self.custom_theme.import_button()
    }

    pub fn custom_theme_export_button(&self) -> &gtk::Button {
        self.custom_theme.export_button()
    }

    pub fn custom_theme_restore_button(&self) -> &gtk::Button {
        self.custom_theme.restore_button()
    }

    pub fn shortcuts_panel(&self) -> Rc<crate::keymap::ShortcutsPanel> {
        self.shortcuts_panel.clone()
    }

    pub fn macro_name_entry(&self) -> &gtk::Entry {
        &self.macro_name_entry
    }

    pub fn macro_repetitions_spin(&self) -> &gtk::SpinButton {
        &self.macro_repetitions_spin
    }

    pub fn record_button(&self) -> &gtk::Button {
        &self.record_button
    }

    pub fn cancel_macro_button(&self) -> &gtk::Button {
        &self.cancel_macro_button
    }

    pub fn command_id_entry(&self) -> &gtk::Entry {
        &self.command_id_entry
    }

    pub fn command_label_entry(&self) -> &gtk::Entry {
        &self.command_label_entry
    }

    pub fn command_program_entry(&self) -> &gtk::Entry {
        &self.command_program_entry
    }

    pub fn command_args_view(&self) -> &gtk::TextView {
        &self.command_args_view
    }

    pub fn command_message_text(&self) -> String {
        self.command_message.text().to_string()
    }

    pub fn add_command_button(&self) -> &gtk::Button {
        &self.command_save_button
    }

    pub fn cancel_commands_button(&self) -> &gtk::Button {
        &self.command_cancel_button
    }

    pub fn commands_box(&self) -> &gtk::Box {
        &self.commands_box
    }

    pub fn macros_box(&self) -> &gtk::Box {
        &self.macros_box
    }

    /// Open the preferences dialog through the same path as `win.preferences`.
    pub fn show(wiring: &Rc<PreferencesWiring>) -> Rc<Self> {
        show_dialog(wiring)
    }

    pub fn status_text(&self) -> String {
        self.status_label.text().to_string()
    }

    pub fn macro_status_text(&self) -> String {
        self.macro_status.text().to_string()
    }

    pub fn diagnostics_text(&self) -> String {
        self.diagnostics_label.text().to_string()
    }

    pub fn show_page(&self, page: usize) {
        let pages = self.notebook.n_pages();
        if pages > 0 {
            let page = page.min((pages - 1) as usize) as u32;
            self.notebook.set_current_page(Some(page));
        }
    }

    fn apply_font_controls(&self) {
        let Some(wiring) = self.wiring() else {
            return;
        };
        let family = self.font_family_entry.text().to_string();
        let size = (self.font_size_spin.value().round() as u32).clamp(6, 72);
        if !family.trim().is_empty() {
            wiring.set_font(family.trim().to_owned(), size);
        }
    }

    /// Select a theme in the visible dropdown and preview it.
    pub fn select_theme(&self, theme: SettingsTheme) {
        self.theme_dropdown.set_selected(theme_index(theme));
        if let Some(wiring) = self.wiring() {
            wiring.preview_theme(theme);
        }
    }

    /// Move one toolbar action using the same live preview as the Up/Down
    /// buttons.
    pub fn move_toolbar_action(self: &Rc<Self>, action: &str, delta: isize) -> bool {
        let changed = self
            .wiring()
            .is_some_and(|wiring| wiring.move_toolbar_action(action, delta));
        if changed {
            self.refresh_toolbar_list();
        }
        changed
    }

    /// Toggle toolbar action visibility through the live preview.
    pub fn set_toolbar_action_visible(self: &Rc<Self>, action: &str, visible: bool) -> bool {
        let changed = self
            .wiring()
            .is_some_and(|wiring| wiring.toggle_toolbar_action(action, visible));
        if changed {
            self.refresh_toolbar_list();
        }
        changed
    }

    /// Click Apply through the same code path as the button.
    pub fn apply_now(self: &Rc<Self>) {
        let Some(wiring) = self.wiring() else {
            return;
        };
        match wiring.apply() {
            Ok(()) => {
                self.status_label.set_text("Preferences applied");
                self.status_label.remove_css_class("error");
            }
            Err(error) => {
                self.status_label
                    .set_text(&format!("Could not apply: {error}"));
                self.status_label.add_css_class("error");
            }
        }
        self.refresh_from_wiring();
    }

    /// Discard unapplied changes and close the dialog.
    pub fn cancel_and_close(self: &Rc<Self>) {
        self.closing.set(true);
        if let Some(wiring) = self.wiring() {
            wiring.clear_dialog(self);
            wiring.cancel();
        }
        self.window.close();
    }

    pub fn reset_defaults_now(self: &Rc<Self>) {
        if let Some(wiring) = self.wiring() {
            wiring.reset_defaults();
            self.status_label
                .set_text("Defaults restored in the draft; Apply to save");
            self.status_label.remove_css_class("error");
        }
        self.refresh_from_wiring();
    }

    fn toggle_recording(self: &Rc<Self>) {
        let Some(wiring) = self.wiring() else {
            return;
        };
        if wiring.macro_is_recording() {
            let name = self.macro_name_entry.text().trim().to_owned();
            let result = if name.is_empty() {
                wiring.toggle_macro_recording().map(|_| ())
            } else {
                wiring.stop_macro_recording(&name).map(|_| ())
            };
            if let Err(error) = result {
                self.macro_status.set_text(&error.to_string());
            }
            self.macro_name_entry.set_text("");
        } else if let Err(error) = wiring.start_macro_recording_with_owner(true) {
            self.macro_status.set_text(&error.to_string());
        }
        self.refresh_macros_list();
    }

    fn change_command_arg_format(&self, as_json: bool) {
        let raw = command_args_text(&self.command_args_view);
        let converted = parse_command_args(&raw, !as_json).and_then(|args| {
            if as_json {
                Ok(json_arguments(&args))
            } else {
                line_arguments(&args).ok_or_else(|| {
                    "This command needs a JSON array to preserve its arguments".to_owned()
                })
            }
        });
        match converted {
            Ok(text) => {
                self.command_args_view.buffer().set_text(&text);
                self.command_message.set_text("");
                self.command_message.remove_css_class("error");
            }
            Err(error) => {
                self.updating.set(true);
                self.command_args_json.set_active(!as_json);
                self.updating.set(false);
                self.command_message.set_text(&error);
                self.command_message.add_css_class("error");
            }
        }
    }

    fn set_command_args_fields(&self, args: &[String]) {
        let previous = self.updating.replace(true);
        let plain = line_arguments(args);
        self.command_args_json.set_active(plain.is_none());
        let text = plain.unwrap_or_else(|| json_arguments(args));
        self.command_args_view.buffer().set_text(&text);
        self.updating.set(previous);
    }

    fn save_command_from_fields(self: &Rc<Self>) {
        let Some(wiring) = self.wiring() else {
            return;
        };
        let raw = command_args_text(&self.command_args_view);
        let args = match parse_command_args(&raw, self.command_args_json.is_active()) {
            Ok(args) => args,
            Err(error) => {
                self.command_message
                    .set_text(&format!("Could not parse arguments: {error}"));
                self.command_message.add_css_class("error");
                return;
            }
        };
        let command = SettingsUserCommand {
            id: self.command_id_entry.text().to_string(),
            label: self.command_label_entry.text().to_string(),
            program: self.command_program_entry.text().to_string(),
            args,
            timeout_ms: self.command_timeout_spin.value().round().max(1.0) as u64,
            max_output_bytes: self.command_output_spin.value().round().max(1.0) as u64,
        };
        match wiring.upsert_user_command(command) {
            Ok(()) => {
                self.command_message
                    .set_text("Command saved in the draft; Apply to persist");
                self.command_message.remove_css_class("error");
                self.command_id_entry.set_text("");
                self.command_label_entry.set_text("");
                self.command_program_entry.set_text("");
                self.set_command_args_fields(&[]);
            }
            Err(error) => {
                self.command_message.set_text(&error);
                self.command_message.add_css_class("error");
            }
        }
        self.refresh_commands_list();
    }

    fn load_command_into_fields(&self, id: &str) {
        let Some(wiring) = self.wiring() else {
            return;
        };
        let Some(command) = wiring
            .user_commands()
            .into_iter()
            .find(|command| command.id == id)
        else {
            return;
        };
        let previous = self.updating.replace(true);
        self.command_id_entry.set_text(&command.id);
        self.command_label_entry.set_text(&command.label);
        self.command_program_entry.set_text(&command.program);
        self.set_command_args_fields(&command.args);
        self.command_timeout_spin
            .set_value(command.timeout_ms as f64);
        self.command_output_spin
            .set_value(command.max_output_bytes as f64);
        self.updating.set(previous);
    }

    /// Refresh every control from the wiring draft/committed state.
    pub fn refresh_from_wiring(self: &Rc<Self>) {
        let Some(wiring) = self.wiring() else {
            return;
        };
        let previous = self.updating.replace(true);
        let draft = wiring.draft_settings();
        let editor = &draft.editor;
        self.syntax_check.set_active(editor.syntax_highlighting);
        self.line_numbers_check.set_active(editor.show_line_numbers);
        self.word_wrap_check.set_active(editor.word_wrap);
        self.tab_size_spin.set_value(editor.tab_size as f64);
        self.insert_spaces_check.set_active(editor.insert_spaces);
        self.auto_indent_check.set_active(editor.auto_indent);
        self.smart_home_check.set_active(editor.smart_home);
        self.show_whitespace_check
            .set_active(editor.show_whitespace);
        self.highlight_line_check
            .set_active(editor.highlight_current_line);
        self.bracket_check.set_active(editor.bracket_matching);
        self.trim_spaces_check
            .set_active(editor.trim_trailing_whitespace_on_save);
        self.final_newline_check
            .set_active(editor.ensure_final_newline);
        self.default_language_dropdown.set_selected(
            DEFAULT_LANGUAGES
                .iter()
                .position(|(id, _)| *id == editor.default_language)
                .unwrap_or_default() as u32,
        );

        self.theme_dropdown
            .set_selected(theme_index(draft.appearance.theme));
        self.font_family_entry
            .set_text(&draft.appearance.font_family);
        self.font_size_spin
            .set_value(draft.appearance.font_size as f64);
        self.show_toolbar_check
            .set_active(draft.appearance.show_toolbar);
        self.json_formatter_check
            .set_active(draft.tools.json_formatter);
        self.xml_formatter_check
            .set_active(draft.tools.xml_formatter);
        if self.command_timeout_spin.value() == 10_000.0 {
            self.command_timeout_spin
                .set_value(draft.performance.command_timeout_ms as f64);
            self.command_output_spin
                .set_value(draft.performance.max_output_bytes as f64);
        }
        self.diagnostics_label.set_text(&wiring.diagnostics_text());
        self.record_button
            .set_label(if wiring.macro_is_recording() {
                "Stop && Save"
            } else {
                "Record Macro"
            });
        if let Some(command_status) = wiring.user_command_status() {
            self.command_message.set_text(&command_status);
        }
        self.updating.set(previous);

        self.shortcuts_panel.refresh();
        self.refresh_toolbar_list();
        self.refresh_commands_list();
        self.refresh_macros_list();
        self.show_theme_preview(draft.appearance.theme);
        self.custom_theme.refresh(&wiring);
    }

    fn refresh_toolbar_list(self: &Rc<Self>) {
        let Some(wiring) = self.wiring() else {
            return;
        };
        let model = wiring.toolbar_model();
        let previous = self.updating.replace(true);
        while let Some(child) = self.toolbar_box.first_child() {
            self.toolbar_box.remove(&child);
        }
        for entry in model.entries() {
            if !entry.known {
                // Compatible future actions are preserved in settings but are
                // neither rendered in nor toggleable from this toolbar editor.
                continue;
            }
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let check = gtk::CheckButton::with_label("");
            check.set_active(entry.visible);
            let label = gtk::Label::new(Some(&entry.label));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            let up = gtk::Button::with_label("Up");
            up.set_focus_on_click(false);
            let down = gtk::Button::with_label("Down");
            down.set_focus_on_click(false);
            row.append(&check);
            row.append(&label);
            row.append(&up);
            row.append(&down);
            self.toolbar_box.append(&row);

            {
                let weak = Rc::downgrade(self);
                let action = entry.action.clone();
                check.connect_toggled(move |check| {
                    let Some(dialog) = weak.upgrade() else {
                        return;
                    };
                    if dialog.updating.get() {
                        return;
                    }
                    if let Some(wiring) = dialog.wiring() {
                        wiring.toggle_toolbar_action(&action, check.is_active());
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                let action = entry.action.clone();
                up.connect_clicked(move |_| {
                    if let Some(dialog) = weak.upgrade() {
                        dialog.move_toolbar_action(&action, -1);
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                let action = entry.action.clone();
                down.connect_clicked(move |_| {
                    if let Some(dialog) = weak.upgrade() {
                        dialog.move_toolbar_action(&action, 1);
                    }
                });
            }
        }
        self.updating.set(previous);
    }

    fn refresh_commands_list(self: &Rc<Self>) {
        let Some(wiring) = self.wiring() else {
            return;
        };
        let commands = wiring.user_commands();
        let previous = self.updating.replace(true);
        while let Some(child) = self.commands_box.first_child() {
            self.commands_box.remove(&child);
        }
        if commands.is_empty() {
            let empty = gtk::Label::new(Some("No user commands configured"));
            empty.set_xalign(0.0);
            self.commands_box.append(&empty);
        }
        for command in commands {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let label = gtk::Label::new(Some(&format!(
                "{} ({}) — {} {}",
                command.label,
                command.id,
                command.program,
                command.args.join(" ")
            )));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            label.set_wrap(true);
            let load = gtk::Button::with_label("Edit");
            let remove = gtk::Button::with_label("Remove");
            row.append(&label);
            row.append(&load);
            row.append(&remove);
            self.commands_box.append(&row);
            {
                let weak = Rc::downgrade(self);
                let id = command.id.clone();
                load.connect_clicked(move |_| {
                    if let Some(dialog) = weak.upgrade() {
                        dialog.load_command_into_fields(&id);
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                let id = command.id.clone();
                remove.connect_clicked(move |_| {
                    if let Some(dialog) = weak.upgrade() {
                        if let Some(wiring) = dialog.wiring() {
                            wiring.remove_user_command(&id);
                            dialog.refresh_commands_list();
                        }
                    }
                });
            }
        }
        self.updating.set(previous);
    }

    fn refresh_macros_list(self: &Rc<Self>) {
        let Some(wiring) = self.wiring() else {
            return;
        };
        let names = wiring.macro_names();
        let recording = wiring.macro_is_recording();
        let previous = self.updating.replace(true);
        while let Some(child) = self.macros_box.first_child() {
            self.macros_box.remove(&child);
        }
        self.record_button.set_label(if recording {
            "Stop && Save"
        } else {
            "Record Macro"
        });
        let status = if recording {
            "Recording macro…".to_owned()
        } else {
            wiring.macro_status().unwrap_or_else(|| {
                "No macro is recording. Name and record a macro to replay it.".to_owned()
            })
        };
        self.macro_status.set_text(&status);
        if names.is_empty() {
            let empty = gtk::Label::new(Some("No saved macros"));
            empty.set_xalign(0.0);
            self.macros_box.append(&empty);
        }
        for name in names {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let commands = wiring
                .macro_entry(&name)
                .map(|macro_| {
                    macro_
                        .action_names()
                        .into_iter()
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let label = gtk::Label::new(Some(&format!("{name} — {commands}")));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            let replay = gtk::Button::with_label("Replay");
            let remove = gtk::Button::with_label("Delete");
            row.append(&label);
            row.append(&replay);
            row.append(&remove);
            self.macros_box.append(&row);
            {
                let weak = Rc::downgrade(self);
                let name = name.clone();
                replay.connect_clicked(move |_| {
                    if let Some(dialog) = weak.upgrade() {
                        if let Some(wiring) = dialog.wiring() {
                            let repetitions =
                                dialog.macro_repetitions_spin.value().round().max(1.0) as usize;
                            if let Err(error) =
                                wiring.start_macro_replay_with_owner(&name, repetitions, true)
                            {
                                dialog
                                    .macro_status
                                    .set_text(&format!("Macro `{name}`: {error}"));
                            }
                        }
                        dialog.refresh_macros_list();
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                let name = name.clone();
                remove.connect_clicked(move |_| {
                    if let Some(dialog) = weak.upgrade() {
                        if let Some(wiring) = dialog.wiring() {
                            wiring.delete_macro(&name);
                        }
                        dialog.refresh_macros_list();
                    }
                });
            }
        }
        self.updating.set(previous);
    }

    fn show_theme_preview(&self, theme: SettingsTheme) {
        while let Some(child) = self.preview_holder.first_child() {
            self.preview_holder.remove(&child);
        }
        *self.preview.borrow_mut() = None;
        let Some(wiring) = self.wiring() else {
            return;
        };
        let Some(shell) = wiring.shell() else {
            return;
        };
        let Some(controller) = shell.theme_controller() else {
            return;
        };
        let mode = super::theme_mode(theme);
        let preview = controller.preview(mode);
        self.preview_holder.append(preview.widget());
        *self.preview.borrow_mut() = Some(preview);
    }
}

impl PreferencesWiring {
    pub(super) fn clear_dialog(&self, dialog: &Rc<PreferencesDialog>) {
        let mut slot = self.dialog.borrow_mut();
        if slot
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(current, dialog))
        {
            slot.take();
        }
    }
}

pub(super) fn show_dialog(wiring: &Rc<PreferencesWiring>) -> Rc<PreferencesDialog> {
    if let Some(existing) = wiring.dialog.borrow().clone() {
        existing.window.present();
        return existing;
    }
    let dialog = PreferencesDialog::build(wiring);
    dialog.connect_signals();
    wiring.refresh_user_command_menu();
    *wiring.dialog.borrow_mut() = Some(dialog.clone());
    dialog.refresh_from_wiring();
    dialog.window.present();
    dialog
}

#[cfg(test)]
mod command_args_tests {
    use super::*;

    #[test]
    fn t098_editor_preserves_ordinary_and_json_argument_arrays() {
        let ordinary = [
            "first".to_owned(),
            "two words".to_owned(),
            r"\n literal".to_owned(),
        ];
        let text = line_arguments(&ordinary).unwrap();
        assert_eq!(parse_command_args(&text, false).unwrap(), ordinary);
        let complex = [
            "".to_owned(),
            "one\ntwo".to_owned(),
            "İzmir".to_owned(),
            r"\n".to_owned(),
            "".to_owned(),
        ];
        assert!(line_arguments(&complex).is_none());
        assert_eq!(
            parse_command_args(&json_arguments(&complex), true).unwrap(),
            complex
        );
        assert!(parse_command_args("[42]", true).is_err());
    }
}
