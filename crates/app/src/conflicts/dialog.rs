//! Embeddable GTK conflict prompt for T060.
//!
//! All state changes happen through the callbacks; the dialog itself never
//! touches an editor, file or undo history. It is a plain `gtk::Box` so the
//! shell can host it in a window, popover or revealer. Must be used on the GTK
//! thread.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use gtk::prelude::*;

use super::{Conflict, ConflictChoice, ConflictComparison, ExternalChange};

type ChoiceCallback = Rc<dyn Fn(ConflictChoice)>;

pub struct ConflictDialog {
    root: gtk::Box,
    title: gtk::Label,
    detail: gtk::Label,
    compare_button: gtk::Button,
    keep_button: gtk::Button,
    reload_button: gtk::Button,
    cancel_button: gtk::Button,
    compare_area: gtk::Box,
    local_view: gtk::TextView,
    external_view: gtk::TextView,
    diff_label: gtk::Label,
    conflict: RefCell<Option<Conflict>>,
    on_choice: RefCell<Option<ChoiceCallback>>,
}

impl ConflictDialog {
    pub fn new() -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.add_css_class("rustpad-conflict-dialog");
        root.set_margin_top(8);
        root.set_margin_bottom(8);
        root.set_margin_start(8);
        root.set_margin_end(8);

        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.add_css_class("rustpad-conflict-title");

        let detail = gtk::Label::new(None);
        detail.set_xalign(0.0);
        detail.set_wrap(true);
        detail.add_css_class("rustpad-conflict-detail");

        let compare_button = gtk::Button::with_label("Compare");
        let keep_button = gtk::Button::with_label("Keep Local");
        let reload_button = gtk::Button::with_label("Reload from Disk");
        let cancel_button = gtk::Button::with_label("Cancel");
        keep_button.add_css_class("suggested-action");
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.append(&compare_button);
        buttons.append(&keep_button);
        buttons.append(&reload_button);
        buttons.append(&cancel_button);

        let local_label = gtk::Label::new(Some("Local buffer"));
        local_label.set_xalign(0.0);
        let external_label = gtk::Label::new(Some("Disk version"));
        external_label.set_xalign(0.0);
        let local_view = gtk::TextView::new();
        local_view.set_monospace(true);
        local_view.set_editable(false);
        local_view.set_cursor_visible(false);
        let external_view = gtk::TextView::new();
        external_view.set_monospace(true);
        external_view.set_editable(false);
        external_view.set_cursor_visible(false);
        let local_scroll = gtk::ScrolledWindow::new();
        local_scroll.set_min_content_height(120);
        local_scroll.set_min_content_width(180);
        local_scroll.set_child(Some(&local_view));
        let external_scroll = gtk::ScrolledWindow::new();
        external_scroll.set_min_content_height(120);
        external_scroll.set_min_content_width(180);
        external_scroll.set_child(Some(&external_view));

        let local_column = gtk::Box::new(gtk::Orientation::Vertical, 4);
        local_column.append(&local_label);
        local_column.append(&local_scroll);
        let external_column = gtk::Box::new(gtk::Orientation::Vertical, 4);
        external_column.append(&external_label);
        external_column.append(&external_scroll);
        let columns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        columns.set_homogeneous(true);
        columns.append(&local_column);
        columns.append(&external_column);

        let diff_label = gtk::Label::new(None);
        diff_label.set_xalign(0.0);
        diff_label.set_wrap(true);
        diff_label.add_css_class("rustpad-conflict-diff");

        let compare_area = gtk::Box::new(gtk::Orientation::Vertical, 4);
        compare_area.append(&columns);
        compare_area.append(&diff_label);
        compare_area.set_visible(false);

        root.append(&title);
        root.append(&detail);
        root.append(&buttons);
        root.append(&compare_area);

        let dialog = Rc::new(Self {
            root,
            title,
            detail,
            compare_button,
            keep_button,
            reload_button,
            cancel_button,
            compare_area,
            local_view,
            external_view,
            diff_label,
            conflict: RefCell::new(None),
            on_choice: RefCell::new(None),
        });
        dialog.connect_signals();
        dialog
    }

    fn connect_signals(self: &Rc<Self>) {
        let weak: Weak<Self> = Rc::downgrade(self);
        self.compare_button.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                if let Some(conflict) = dialog.conflict.borrow().clone() {
                    dialog.show_comparison(&conflict.comparison());
                }
                dialog.emit_choice(ConflictChoice::Compare);
            }
        });

        let weak = Rc::downgrade(self);
        self.keep_button.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.emit_choice(ConflictChoice::KeepLocal);
            }
        });

        let weak = Rc::downgrade(self);
        self.reload_button.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.emit_choice(ConflictChoice::ReloadDisk);
            }
        });

        let weak = Rc::downgrade(self);
        self.cancel_button.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.emit_choice(ConflictChoice::Cancel);
            }
        });
    }

    fn emit_choice(&self, choice: ConflictChoice) {
        let callback = self.on_choice.borrow().clone();
        if let Some(callback) = callback {
            callback(choice);
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn connect_choice(&self, callback: impl Fn(ConflictChoice) + 'static) {
        *self.on_choice.borrow_mut() = Some(Rc::new(callback));
    }

    /// Button accessors for hosting and tests.
    pub fn compare_button(&self) -> &gtk::Button {
        &self.compare_button
    }

    pub fn keep_button(&self) -> &gtk::Button {
        &self.keep_button
    }

    pub fn reload_button(&self) -> &gtk::Button {
        &self.reload_button
    }

    pub fn cancel_button(&self) -> &gtk::Button {
        &self.cancel_button
    }

    pub fn title_text(&self) -> String {
        self.title.text().to_string()
    }

    pub fn detail_text(&self) -> String {
        self.detail.text().to_string()
    }

    pub fn comparison_visible(&self) -> bool {
        self.compare_area.is_visible()
    }

    pub fn local_text(&self) -> String {
        let buffer = self.local_view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .to_string()
    }

    pub fn external_text(&self) -> String {
        let buffer = self.external_view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .to_string()
    }

    /// Display a pending conflict without choosing anything yet.
    pub fn offer(&self, conflict: Conflict) {
        let name = conflict
            .destination_path()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| conflict.destination_path().display().to_string());
        self.title
            .set_text(&format!("{name} {}", conflict.change.label()));

        let detail = match (&conflict.change, &conflict.disk_error) {
            _ if conflict.disk_too_large() => {
                "The disk version is above the large-file viewer limit and was not loaded, so it cannot be compared or reloaded here. Keep Local keeps your text without reading it; Reload discards your edits and opens the file in the read-only large-file viewer. Nothing will be overwritten."
            }
            (_, Some(error)) if error.contains("NUL") => {
                "The disk version contains a NUL character (U+0000) and cannot be shown in the editable editor. Nothing will be overwritten."
            }
            (ExternalChange::Removed, _) => {
                "The file was deleted on disk. Keep Local keeps the buffer; a later save recreates the file."
            }
            (ExternalChange::Renamed { to: _ }, _) => {
                if conflict.disk.is_some() {
                    "The file was renamed on disk. Reload follows the new name; Keep Local keeps your buffer under the new name."
                } else {
                    "The file was renamed on disk, but the new path could not be read."
                }
            }
            (ExternalChange::Unreadable, _) | (_, Some(_)) => {
                "The disk version could not be decoded or read. Nothing will be overwritten."
            }
            _ if conflict.dirty => {
                "The file changed on disk while this tab has unsaved changes. Both versions are kept until you choose."
            }
            _ => {
                "The file changed on disk and cannot be reloaded automatically. Both versions are kept until you choose."
            }
        };
        self.detail.set_text(detail);

        // An oversized disk version "reloads" by switching the tab to the
        // read-only viewer (handled by the file-mode wiring), never by
        // loading the text into the editable buffer.
        self.reload_button
            .set_sensitive(conflict.can_reload() || conflict.disk_too_large());
        self.compare_area.set_visible(false);
        self.local_view.buffer().set_text(&conflict.local);
        self.external_view
            .buffer()
            .set_text(conflict.disk.as_ref().map_or("", |disk| disk.text.as_str()));
        *self.conflict.borrow_mut() = Some(conflict);
    }

    /// Show a prepared comparison in the two read-only panes.
    pub fn show_comparison(&self, comparison: &ConflictComparison) {
        self.local_view.buffer().set_text(&comparison.local);
        self.external_view
            .buffer()
            .set_text(comparison.external.as_deref().unwrap_or(""));
        self.diff_label.set_text(&format!(
            "{} · {}",
            comparison.diff.status_message(),
            if comparison.diff.limited {
                "approximate comparison"
            } else {
                "line comparison"
            }
        ));
        self.compare_area.set_visible(true);
    }

    /// Summary text shown under a comparison (from the shared diff model).
    pub fn diff_summary(&self) -> String {
        self.diff_label.text().to_string()
    }

    pub fn hide_comparison(&self) {
        self.compare_area.set_visible(false);
    }

    /// Take back the offered conflict (for example after a resolution).
    pub fn clear(&self) {
        *self.conflict.borrow_mut() = None;
        self.compare_area.set_visible(false);
        self.reload_button.set_sensitive(false);
    }
}
