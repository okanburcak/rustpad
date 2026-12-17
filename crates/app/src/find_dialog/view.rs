//! GTK widgets for the Find and Replace dialog. All state lives in
//! [`FindDialogModel`]; the view mirrors it and forwards user input. The
//! dialog is an embeddable `gtk::Box` so the shell (T049) can host it in a
//! window, popover or revealer. Must be used on the GTK thread.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;

use super::keys::{command_for, Field, Key, KeyCommand, Mods};
use super::model::{
    CommandEffect, FindAction, FindContext, FindDialogModel, FindOutcome, ScopeKind, SearchService,
    StatusKind,
};
use rustpad_search::SearchError;

type CloseListener = Rc<dyn Fn()>;

pub struct FindDialog {
    model: RefCell<FindDialogModel>,
    root: gtk::Box,
    query_entry: gtk::Entry,
    replace_entry: gtk::Entry,
    case_check: gtk::CheckButton,
    word_check: gtk::CheckButton,
    regex_check: gtk::CheckButton,
    multiline_check: gtk::CheckButton,
    scope_dropdown: gtk::DropDown,
    folder_entry: gtk::Entry,
    find_next: gtk::Button,
    find_previous: gtk::Button,
    find_all: gtk::Button,
    replace: gtk::Button,
    replace_all: gtk::Button,
    clear_history: gtk::Button,
    close: gtk::Button,
    status: gtk::Label,
    /// Set while the view writes model state into widgets so the widgets'
    /// change signals do not write it back.
    syncing: Cell<bool>,
    on_close: RefCell<Option<CloseListener>>,
}

impl FindDialog {
    pub fn new(service: SearchService) -> Rc<Self> {
        Self::with_model(FindDialogModel::new(service))
    }

    pub fn with_model(model: FindDialogModel) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.add_css_class("rustpad-find-dialog");
        root.set_margin_top(6);
        root.set_margin_bottom(6);
        root.set_margin_start(6);
        root.set_margin_end(6);

        let query_entry = gtk::Entry::new();
        query_entry.set_placeholder_text(Some("Find"));
        query_entry.set_hexpand(true);
        let replace_entry = gtk::Entry::new();
        replace_entry.set_placeholder_text(Some("Replace with"));
        replace_entry.set_hexpand(true);

        let grid = gtk::Grid::new();
        grid.set_row_spacing(6);
        grid.set_column_spacing(6);
        let find_label = gtk::Label::with_mnemonic("_Find:");
        find_label.set_mnemonic_widget(Some(&query_entry));
        find_label.set_xalign(1.0);
        let replace_label = gtk::Label::with_mnemonic("Re_place:");
        replace_label.set_mnemonic_widget(Some(&replace_entry));
        replace_label.set_xalign(1.0);
        grid.attach(&find_label, 0, 0, 1, 1);
        grid.attach(&query_entry, 1, 0, 1, 1);
        grid.attach(&replace_label, 0, 1, 1, 1);
        grid.attach(&replace_entry, 1, 1, 1, 1);

        let scope_labels: Vec<&str> = ScopeKind::ALL.iter().map(|kind| kind.label()).collect();
        let scope_dropdown = gtk::DropDown::from_strings(&scope_labels);
        let scope_label = gtk::Label::with_mnemonic("_In:");
        scope_label.set_mnemonic_widget(Some(&scope_dropdown));
        scope_label.set_xalign(1.0);
        let folder_entry = gtk::Entry::new();
        folder_entry.set_placeholder_text(Some("Folder"));
        folder_entry.set_hexpand(true);
        let scope_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        scope_row.append(&scope_dropdown);
        scope_row.append(&folder_entry);
        grid.attach(&scope_label, 0, 2, 1, 1);
        grid.attach(&scope_row, 1, 2, 1, 1);
        root.append(&grid);

        let case_check = gtk::CheckButton::with_mnemonic("Match _case");
        let word_check = gtk::CheckButton::with_mnemonic("_Whole word");
        let regex_check = gtk::CheckButton::with_mnemonic("_Regular expression");
        let multiline_check = gtk::CheckButton::with_mnemonic("_Multiline");
        let options = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        for check in [&case_check, &word_check, &regex_check, &multiline_check] {
            options.append(check);
        }
        root.append(&options);

        let find_previous = gtk::Button::with_label(FindAction::FindPrevious.label());
        let find_next = gtk::Button::with_label(FindAction::FindNext.label());
        let find_all = gtk::Button::with_label(FindAction::FindAll.label());
        let replace = gtk::Button::with_label(FindAction::Replace.label());
        let replace_all = gtk::Button::with_label(FindAction::ReplaceAll.label());
        let clear_history = gtk::Button::with_label("Clear History");
        let close = gtk::Button::with_label("Close");
        find_next.add_css_class("suggested-action");
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        for button in [
            &find_previous,
            &find_next,
            &find_all,
            &replace,
            &replace_all,
            &clear_history,
            &close,
        ] {
            buttons.append(button);
        }
        root.append(&buttons);

        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.add_css_class("rustpad-find-status");
        root.append(&status);

        let dialog = Rc::new(Self {
            model: RefCell::new(model),
            root,
            query_entry,
            replace_entry,
            case_check,
            word_check,
            regex_check,
            multiline_check,
            scope_dropdown,
            folder_entry,
            find_next,
            find_previous,
            find_all,
            replace,
            replace_all,
            clear_history,
            close,
            status,
            syncing: Cell::new(false),
            on_close: RefCell::default(),
        });
        dialog.connect_signals();
        dialog.refresh();
        dialog
    }

    // ── accessors (widgets are exposed for hosting and tests) ──

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn query_entry(&self) -> &gtk::Entry {
        &self.query_entry
    }

    pub fn replace_entry(&self) -> &gtk::Entry {
        &self.replace_entry
    }

    pub fn case_check(&self) -> &gtk::CheckButton {
        &self.case_check
    }

    pub fn word_check(&self) -> &gtk::CheckButton {
        &self.word_check
    }

    pub fn regex_check(&self) -> &gtk::CheckButton {
        &self.regex_check
    }

    pub fn multiline_check(&self) -> &gtk::CheckButton {
        &self.multiline_check
    }

    pub fn scope_dropdown(&self) -> &gtk::DropDown {
        &self.scope_dropdown
    }

    pub fn folder_entry(&self) -> &gtk::Entry {
        &self.folder_entry
    }

    pub fn action_button(&self, action: FindAction) -> &gtk::Button {
        match action {
            FindAction::FindNext => &self.find_next,
            FindAction::FindPrevious => &self.find_previous,
            FindAction::FindAll => &self.find_all,
            FindAction::Replace => &self.replace,
            FindAction::ReplaceAll => &self.replace_all,
        }
    }

    pub fn clear_history_button(&self) -> &gtk::Button {
        &self.clear_history
    }

    pub fn close_button(&self) -> &gtk::Button {
        &self.close
    }

    pub fn status_label(&self) -> &gtk::Label {
        &self.status
    }

    /// Read access to the state. Do not hold the borrow across GTK calls.
    pub fn model(&self) -> std::cell::Ref<'_, FindDialogModel> {
        self.model.borrow()
    }

    /// Change state directly, then mirror it into the widgets.
    pub fn update(&self, change: impl FnOnce(&mut FindDialogModel)) {
        change(&mut self.model.borrow_mut());
        self.refresh();
    }

    pub fn set_on_close(&self, listener: CloseListener) {
        *self.on_close.borrow_mut() = Some(listener);
    }

    // ── behaviour ───────────────────────────────────────────

    /// Show the dialog for the current editor state and focus the query.
    pub fn open(&self, context: &FindContext) {
        self.model.borrow_mut().open(context);
        self.refresh();
        self.root.set_visible(true);
        self.query_entry.grab_focus();
        self.query_entry.select_region(0, -1);
    }

    pub fn hide(&self) {
        self.model.borrow_mut().close();
        self.root.set_visible(false);
        let listener = self.on_close.borrow().clone();
        if let Some(listener) = listener {
            listener();
        }
    }

    /// Request `action` from the service. The service is called without any
    /// dialog borrow held, so it may call back into the dialog.
    pub fn run(&self, action: FindAction) -> Option<FindOutcome> {
        self.pull_from_widgets();
        let prepared = {
            let mut model = self.model.borrow_mut();
            model
                .prepare(action)
                .map(|request| (request, model.service()))
        };
        let outcome = match prepared {
            Ok((request, service)) => {
                let result = service(&request);
                let outcome = result.as_ref().ok().cloned();
                self.model.borrow_mut().complete(request.id, result);
                outcome
            }
            Err(_) => None,
        };
        self.refresh();
        outcome
    }

    /// Report a background result for request `id` (on the GTK thread).
    pub fn complete(&self, id: u64, result: Result<FindOutcome, SearchError>) -> bool {
        let applied = self.model.borrow_mut().complete(id, result);
        if applied {
            self.refresh();
        }
        applied
    }

    /// The field that currently holds keyboard focus.
    pub fn focused_field(&self) -> Field {
        let Some(focus) = self
            .root
            .root()
            .and_then(|root| gtk::prelude::RootExt::focus(&root))
        else {
            return Field::Other;
        };
        if focus.is_ancestor(&self.query_entry)
            || focus == *self.query_entry.upcast_ref::<gtk::Widget>()
        {
            Field::Query
        } else if focus.is_ancestor(&self.replace_entry)
            || focus == *self.replace_entry.upcast_ref::<gtk::Widget>()
        {
            Field::Replacement
        } else {
            Field::Other
        }
    }

    /// Handle a key chord as if pressed with the current focus. Returns
    /// whether the key was consumed.
    pub fn press(&self, key: Key, mods: Mods) -> bool {
        self.press_in(self.focused_field(), key, mods)
    }

    /// Handle a key chord for an explicit field.
    pub fn press_in(&self, field: Field, key: Key, mods: Mods) -> bool {
        let Some(command) = command_for(key, mods, field) else {
            return false;
        };
        match command {
            KeyCommand::Action(action) => {
                self.run(action);
            }
            KeyCommand::Close => self.hide(),
            other => {
                self.pull_from_widgets();
                let effect = self.model.borrow_mut().execute(other, field);
                self.refresh();
                if effect == CommandEffect::Handled {
                    let entry = match field {
                        Field::Query => Some(&self.query_entry),
                        Field::Replacement => Some(&self.replace_entry),
                        Field::Other => None,
                    };
                    if let Some(entry) = entry {
                        if matches!(other, KeyCommand::HistoryOlder | KeyCommand::HistoryNewer) {
                            entry.set_position(-1);
                        }
                    }
                }
            }
        }
        true
    }

    /// Copy widget values into the model (normally kept current by signals).
    fn pull_from_widgets(&self) {
        let mut model = self.model.borrow_mut();
        model.set_query_text(&self.query_entry.text());
        model.set_replacement(&self.replace_entry.text());
    }

    /// Mirror the model into the widgets.
    pub fn refresh(&self) {
        self.syncing.set(true);
        {
            let model = self.model.borrow();
            if self.query_entry.text().as_str() != model.query_text() {
                self.query_entry.set_text(model.query_text());
            }
            if self.replace_entry.text().as_str() != model.replacement() {
                self.replace_entry.set_text(model.replacement());
            }
            self.case_check.set_active(model.case_sensitive());
            self.word_check.set_active(model.whole_word());
            self.regex_check.set_active(model.regex());
            self.multiline_check.set_active(model.multiline());
            let scope = model.scope_kind();
            self.scope_dropdown.set_selected(scope.index() as u32);
            // Only overwrite when the model differs, so the entry never
            // rewrites a path while the user is typing it.
            let shown = self.folder_entry.text();
            let shown = (!shown.is_empty()).then_some(PathBuf::from(shown.as_str()));
            if shown.as_ref() != model.folder() {
                let folder_text = model
                    .folder()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.folder_entry.set_text(&folder_text);
            }
            self.folder_entry.set_visible(scope == ScopeKind::Folder);
            for action in FindAction::ALL {
                self.action_button(action)
                    .set_sensitive(model.action_available(action));
            }
            self.clear_history.set_sensitive(model.has_history());
            set_class(&self.query_entry, "error", model.query_error().is_some());
            set_class(
                &self.replace_entry,
                "error",
                model.replacement_error().is_some(),
            );
            self.query_entry.set_tooltip_text(model.query_error());
            self.replace_entry
                .set_tooltip_text(model.replacement_error());
            match model.status() {
                Some(status) => {
                    self.status.set_text(&status.text);
                    set_class(&self.status, "error", status.kind == StatusKind::Error);
                }
                None => {
                    self.status.set_text("");
                    set_class(&self.status, "error", false);
                }
            }
        }
        self.syncing.set(false);
    }

    fn connect_signals(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.query_entry.connect_changed(move |entry| {
            with(&weak, |dialog| {
                let text = entry.text();
                dialog.model.borrow_mut().set_query_text(&text);
            });
        });
        let weak = Rc::downgrade(self);
        self.replace_entry.connect_changed(move |entry| {
            with(&weak, |dialog| {
                let text = entry.text();
                dialog.model.borrow_mut().set_replacement(&text);
            });
        });
        let weak = Rc::downgrade(self);
        self.folder_entry.connect_changed(move |entry| {
            with(&weak, |dialog| {
                let text = entry.text();
                let folder = (!text.is_empty()).then_some(PathBuf::from(text.as_str()));
                dialog.model.borrow_mut().set_folder(folder);
            });
        });
        let weak = Rc::downgrade(self);
        connect_check(&weak, &self.case_check, FindDialogModel::set_case_sensitive);
        connect_check(&weak, &self.word_check, FindDialogModel::set_whole_word);
        connect_check(&weak, &self.regex_check, FindDialogModel::set_regex);
        connect_check(&weak, &self.multiline_check, FindDialogModel::set_multiline);
        let weak = Rc::downgrade(self);
        self.scope_dropdown
            .connect_selected_notify(move |dropdown| {
                with(&weak, |dialog| {
                    if let Some(kind) = ScopeKind::from_index(dropdown.selected() as usize) {
                        dialog.model.borrow_mut().set_scope_kind(kind);
                    }
                });
            });
        for action in FindAction::ALL {
            let weak = Rc::downgrade(self);
            self.action_button(action).connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    dialog.run(action);
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.clear_history.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.update(FindDialogModel::clear_history);
            }
        });
        let weak = Rc::downgrade(self);
        self.close.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.hide();
            }
        });

        // Capture phase: the dialog sees Enter/Up/Down before the entries.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(dialog) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let Some((key, mods)) = chord_from_gdk(key, state) else {
                return glib::Propagation::Proceed;
            };
            if dialog.press(key, mods) {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        self.root.add_controller(keys);
    }
}

fn connect_check(
    weak: &Weak<FindDialog>,
    check: &gtk::CheckButton,
    apply: fn(&mut FindDialogModel, bool),
) {
    let weak = weak.clone();
    check.connect_toggled(move |check| {
        with(&weak, |dialog| {
            apply(&mut dialog.model.borrow_mut(), check.is_active());
        });
    });
}

/// Run `apply` for a widget signal unless the view itself is syncing.
fn with(weak: &Weak<FindDialog>, apply: impl FnOnce(&FindDialog)) {
    let Some(dialog) = weak.upgrade() else {
        return;
    };
    if dialog.syncing.get() {
        return;
    }
    apply(&dialog);
    dialog.refresh();
}

fn set_class(widget: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if on {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}

/// Translate a GDK key event into the toolkit-independent chord.
pub fn chord_from_gdk(key: gdk::Key, state: gdk::ModifierType) -> Option<(Key, Mods)> {
    let mods = Mods {
        shift: state.contains(gdk::ModifierType::SHIFT_MASK),
        ctrl: state.contains(gdk::ModifierType::CONTROL_MASK),
        alt: state.contains(gdk::ModifierType::ALT_MASK),
    };
    let key = if key == gdk::Key::Return || key == gdk::Key::KP_Enter || key == gdk::Key::ISO_Enter
    {
        Key::Enter
    } else if key == gdk::Key::Escape {
        Key::Escape
    } else if key == gdk::Key::Up || key == gdk::Key::KP_Up {
        Key::Up
    } else if key == gdk::Key::Down || key == gdk::Key::KP_Down {
        Key::Down
    } else if key == gdk::Key::F3 {
        Key::F3
    } else if key == gdk::Key::Delete || key == gdk::Key::KP_Delete {
        Key::Delete
    } else {
        Key::Char(key.to_lower().to_unicode()?)
    };
    Some((key, mods))
}
