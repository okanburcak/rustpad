//! Visible timestamp conversion controls.
//!
//! The window exposes direction, explicit epoch unit (automatic, seconds or
//! milliseconds) and zone (UTC or a fixed offset parsed with the tools crate's
//! [`UtcOffset::parse`]). An ambiguous automatic conversion is never guessed:
//! the window keeps the document untouched and tells the user to choose a
//! unit. Approved edits still go through the editor's revision-checked
//! `replace` transaction, so one conversion is one Undo step.

use std::rc::{Rc, Weak};

use gtk::prelude::*;

use rustpad_contracts::Snapshot;
use rustpad_tools::timestamp::{
    self, EpochUnit, NoLocalOffsets, TimestampError, TimestampOperation, UtcOffset, Zone,
};

use crate::ports::{EditorEngine, StatusKind};
use crate::shell::Shell;

/// Interactive timestamp options window attached to one shell.
pub struct TimestampControls {
    window: gtk::Window,
    direction: gtk::DropDown,
    unit: gtk::DropDown,
    zone: gtk::DropDown,
    offset_entry: gtk::Entry,
    convert_button: gtk::Button,
    status_label: gtk::Label,
    shell: Weak<Shell>,
}

impl TimestampControls {
    pub(super) fn new(
        shell: &Rc<Shell>,
        initial: Option<TimestampOperation>,
        message: Option<String>,
    ) -> Rc<Self> {
        let window = gtk::Window::builder()
            .title("Timestamp Options")
            .transient_for(shell.window())
            .modal(false)
            .destroy_with_parent(true)
            .default_width(560)
            .default_height(260)
            .build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_margin_top(10);
        root.set_margin_bottom(10);
        root.set_margin_start(10);
        root.set_margin_end(10);

        let direction =
            gtk::DropDown::from_strings(&["Unix time to timestamp", "Timestamp to Unix time"]);
        let unit = gtk::DropDown::from_strings(&[
            "Automatic (ask when ambiguous)",
            "Seconds",
            "Milliseconds",
        ]);
        let zone = gtk::DropDown::from_strings(&["UTC", "Fixed UTC offset"]);
        let offset_entry = gtk::Entry::new();
        offset_entry.set_placeholder_text(Some("+03:00 or -05:30"));
        offset_entry.set_width_chars(12);
        offset_entry.set_text("+00:00");

        let grid = gtk::Grid::new();
        grid.set_row_spacing(6);
        grid.set_column_spacing(8);
        grid.attach(&gtk::Label::new(Some("Direction")), 0, 0, 1, 1);
        grid.attach(&direction, 1, 0, 1, 1);
        grid.attach(&gtk::Label::new(Some("Epoch unit")), 0, 1, 1, 1);
        grid.attach(&unit, 1, 1, 1, 1);
        grid.attach(&gtk::Label::new(Some("Zone")), 0, 2, 1, 1);
        grid.attach(&zone, 1, 2, 1, 1);
        grid.attach(&gtk::Label::new(Some("Fixed offset")), 0, 3, 1, 1);
        grid.attach(&offset_entry, 1, 3, 1, 1);
        root.append(&grid);

        let convert_button = gtk::Button::with_label("Convert");
        convert_button.set_halign(gtk::Align::Start);
        root.append(&convert_button);

        let status_label = gtk::Label::new(Some(
            "Choose an explicit unit and zone when the value is ambiguous",
        ));
        status_label.set_xalign(0.0);
        status_label.set_wrap(true);
        root.append(&status_label);
        window.set_child(Some(&root));

        let controls = Rc::new(Self {
            window,
            direction,
            unit,
            zone,
            offset_entry,
            convert_button,
            status_label,
            shell: Rc::downgrade(shell),
        });

        let weak = Rc::downgrade(&controls);
        controls.convert_button.connect_clicked(move |_| {
            if let Some(controls) = weak.upgrade() {
                controls.convert();
            }
        });
        let weak = Rc::downgrade(&controls);
        controls.window.connect_close_request(move |_| {
            if let Some(controls) = weak.upgrade() {
                controls.window.set_visible(false);
            }
            gtk::glib::Propagation::Stop
        });

        if let Some(operation) = initial {
            controls.configure(operation);
        }
        if let Some(message) = message {
            controls.status_label.set_text(&message);
        }
        controls.window.set_visible(true);
        controls
    }

    pub fn window(&self) -> &gtk::Window {
        &self.window
    }

    pub fn direction_dropdown(&self) -> &gtk::DropDown {
        &self.direction
    }

    pub fn unit_dropdown(&self) -> &gtk::DropDown {
        &self.unit
    }

    pub fn zone_dropdown(&self) -> &gtk::DropDown {
        &self.zone
    }

    pub fn offset_entry(&self) -> &gtk::Entry {
        &self.offset_entry
    }

    pub fn convert_button(&self) -> &gtk::Button {
        &self.convert_button
    }

    pub fn apply_button(&self) -> &gtk::Button {
        &self.convert_button
    }

    pub fn unit_control(&self) -> &gtk::DropDown {
        &self.unit
    }

    pub fn zone_control(&self) -> &gtk::DropDown {
        &self.zone
    }

    pub fn offset_field(&self) -> &gtk::Entry {
        &self.offset_entry
    }

    pub fn status_text(&self) -> String {
        self.status_label.text().to_string()
    }

    pub fn set_status(&self, message: &str) {
        self.status_label.set_text(message);
    }

    /// Mirror an operation into the visible controls without editing text.
    pub fn configure(&self, operation: TimestampOperation) {
        match operation {
            TimestampOperation::EpochToTimestamp { unit, zone } => {
                self.direction.set_selected(0);
                self.choose_unit(unit);
                self.choose_zone(zone);
            }
            TimestampOperation::TimestampToEpoch { unit, assume } => {
                self.direction.set_selected(1);
                self.choose_unit(unit);
                match assume {
                    Some(zone) => self.choose_zone(zone),
                    None => {
                        self.zone.set_selected(0);
                        self.offset_entry.set_text("+00:00");
                    }
                }
            }
        }
    }

    pub fn choose_unit(&self, unit: Option<EpochUnit>) {
        let index = match unit {
            None => 0,
            Some(EpochUnit::Seconds) => 1,
            Some(EpochUnit::Milliseconds) => 2,
        };
        self.unit.set_selected(index);
    }

    pub fn choose_zone(&self, zone: Zone) {
        match zone {
            Zone::Utc => {
                self.zone.set_selected(0);
                self.offset_entry.set_text("+00:00");
            }
            Zone::Fixed(offset) => {
                self.zone.set_selected(1);
                self.offset_entry.set_text(&offset.to_string());
            }
            Zone::Local => {
                self.zone.set_selected(0);
                self.offset_entry.set_text("+00:00");
            }
        }
    }

    pub fn choose_direction(&self, timestamp_to_epoch: bool) {
        let index = if timestamp_to_epoch { 1 } else { 0 };
        self.direction.set_selected(index);
    }

    fn selected_unit(&self) -> Option<EpochUnit> {
        match self.unit.selected() {
            1 => Some(EpochUnit::Seconds),
            2 => Some(EpochUnit::Milliseconds),
            _ => None,
        }
    }

    fn selected_zone(&self) -> Result<Zone, String> {
        if self.zone.selected() == 0 {
            return Ok(Zone::Utc);
        }
        let text = self.offset_entry.text().to_string();
        UtcOffset::parse(text.trim())
            .map(Zone::Fixed)
            .ok_or_else(|| {
                "invalid fixed UTC offset; use +HH:MM or -HH:MM (for example +03:00)".to_owned()
            })
    }

    fn operation(&self, zone: Zone) -> TimestampOperation {
        let unit = self.selected_unit();
        if self.direction.selected() == 1 {
            TimestampOperation::TimestampToEpoch {
                unit,
                assume: Some(zone),
            }
        } else {
            TimestampOperation::EpochToTimestamp { unit, zone }
        }
    }

    fn convert(&self) {
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        let Some(tab) = shell.current() else {
            self.fail(&shell, "Timestamp conversion: no document is open");
            shell.focus_editor();
            return;
        };
        if tab.is_read_only() {
            self.fail(&shell, "Timestamp conversion: the document is read-only");
            shell.focus_editor();
            return;
        }
        let zone = match self.selected_zone() {
            Ok(zone) => zone,
            Err(message) => {
                self.fail(&shell, &format!("Timestamp conversion: {message}"));
                shell.focus_editor();
                return;
            }
        };
        let operation = self.operation(zone);
        let engine = tab.engine();
        let text = engine.text();
        let version = engine.version();
        let selection = engine.selection();
        let snapshot = Snapshot {
            version,
            text: &text,
            selection,
        };
        match timestamp::run_snapshot(&snapshot, operation, &NoLocalOffsets) {
            Ok(result) => match result.into_edit(version) {
                Ok(Some(edit)) => match engine.replace(version, &edit) {
                    Ok(_) => {
                        shell.tabs().changed();
                        shell.schedule_state_after_change();
                        let message = format!("{}: converted", operation.label());
                        self.status_label.set_text(&message);
                        shell.show_status(StatusKind::Info, message);
                    }
                    Err(error) => {
                        self.fail(&shell, &format!("{}: {error}", operation.label()));
                    }
                },
                Ok(None) => {
                    let message = format!("{}: unchanged", operation.label());
                    self.status_label.set_text(&message);
                    shell.show_status(StatusKind::Info, message);
                }
                Err(error) => {
                    self.fail(&shell, &format!("{}: {error}", operation.label()));
                }
            },
            Err(error) => {
                let message = match error {
                    TimestampError::AmbiguousUnit {
                        diagnostic,
                        as_seconds,
                        as_milliseconds,
                    } => format!(
                        "Ambiguous unit; as seconds: {as_seconds}; as milliseconds: {as_milliseconds}. \
                         {}. Choose Seconds or Milliseconds.",
                        diagnostic.message
                    ),
                    other => format!("{}: {other}", operation.label()),
                };
                self.fail(&shell, &message);
            }
        }
        shell.focus_editor();
    }

    fn fail(&self, shell: &Shell, message: &str) {
        self.status_label.set_text(message);
        shell.show_status(StatusKind::Error, message.to_owned());
    }
}
