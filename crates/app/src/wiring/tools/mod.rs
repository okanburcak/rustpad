//! T078 developer-tools wiring.
//!
//! Every tool in `rustpad_tools` is exposed through the real GTK Tools menu.
//! The immutable snapshot operations run on the GTK thread; approved edits are
//! committed as one native editor action through `EditorEngine::replace`, so
//! one Undo reverses a tool edit. Read-only tools (validation, previews,
//! checksums, JWT inspection, tab/external diff and log filtering) never touch
//! the document, undo history, watcher baselines, session state or disk.
//!
//! Parameterized `win.*` actions exist alongside the registry-backed
//! parameterless actions for choices that the menu cannot infer: URL mode,
//! checksum algorithm/input mode, timestamp unit/direction, and UUID batch
//! options. All entry points share the same implementation and guards.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::mpsc;
use std::time::Duration;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use rustpad_contracts::{Command, CommandError, DocumentId, Snapshot, Version};
use rustpad_search::regex::RegexLimits;
use rustpad_search::Cancellation;
use rustpad_tools::json_tree::{JsonTreeModel, Refresh};
use rustpad_tools::lines::LineOperation;
use rustpad_tools::log_filter::{FilterPattern, FilteredLog, LogFilterSpec, FILTER_HIGHLIGHT_TAG};
use rustpad_tools::timestamp::{
    EpochUnit, NoLocalOffsets, TimestampError, TimestampOperation, UtcOffset, Zone,
};
use rustpad_tools::url::{UrlMode, UrlOperation};
use rustpad_tools::uuid::{UuidFormat, UuidOptions, UuidSeparator};
use rustpad_tools::{base64, checksum, diff, jwt, lines, sql, timestamp, url, uuid};

use crate::jobs::{JobError, JobSpec};
use crate::ports::{EditorEngine, StatusKind};
use crate::shell::{Shell, Tab};

mod diff_preview;
mod timestamp_controls;

pub use diff_preview::DiffPreview;
pub use timestamp_controls::TimestampControls;

pub const SQL_FORMAT: &str = "sql-format";
pub const SQL_MINIFY: &str = "sql-minify";
pub const SQL_VALIDATE: &str = "sql-validate";
pub const BASE64_ENCODE: &str = "base64-encode";
pub const BASE64_DECODE: &str = "base64-decode";
pub const URL_ENCODE_COMPONENT: &str = "url-encode-component";
pub const URL_ENCODE_FORM: &str = "url-encode-form";
pub const URL_DECODE_COMPONENT: &str = "url-decode-component";
pub const URL_DECODE_FORM: &str = "url-decode-form";
pub const URL_ENCODE: &str = "url-encode";
pub const URL_DECODE: &str = "url-decode";
pub const TIMESTAMP_EPOCH_TO_TIMESTAMP: &str = "timestamp-epoch-to-timestamp";
pub const TIMESTAMP_TIMESTAMP_TO_EPOCH: &str = "timestamp-timestamp-to-epoch";
pub const TIMESTAMP_CONVERT: &str = "timestamp-convert";
pub const TIMESTAMP_OPTIONS: &str = "timestamp-options";
pub const UUID_INSERT: &str = "uuid-insert";
pub const UUID_COPY: &str = "uuid-copy";
pub const UUID_BATCH: &str = "uuid-batch";
pub const CHECKSUM_EDITOR_SHA256: &str = "checksum-editor-sha256";
pub const CHECKSUM_EDITOR_CRC32: &str = "checksum-editor-crc32";
pub const CHECKSUM_FILE_SHA256: &str = "checksum-file-sha256";
pub const CHECKSUM_FILE_CRC32: &str = "checksum-file-crc32";
pub const CHECKSUM: &str = "checksum";
pub const JWT_INSPECT: &str = "jwt-inspect";
pub const JSON_TREE: &str = "json-tree";
pub const DIFF_TABS: &str = "diff-tabs";
pub const COMPARE_EXTERNAL: &str = "compare-external";
pub const FILTER_LOG: &str = "filter-log";

/// One non-modal output viewer reused by read-only tools.
struct OutputPreview {
    window: gtk::Window,
    heading: gtk::Label,
    view: gtk::TextView,
}

impl OutputPreview {
    fn new(shell: &Shell, title: &str) -> Rc<Self> {
        let window = gtk::Window::builder()
            .title(title)
            .transient_for(shell.window())
            .modal(false)
            .destroy_with_parent(true)
            .default_width(760)
            .default_height(520)
            .build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_margin_top(10);
        root.set_margin_bottom(10);
        root.set_margin_start(10);
        root.set_margin_end(10);
        let heading = gtk::Label::new(None);
        heading.set_xalign(0.0);
        heading.set_wrap(true);
        heading.add_css_class("rustpad-tool-heading");
        let view = gtk::TextView::new();
        view.set_editable(false);
        view.set_cursor_visible(false);
        view.set_monospace(true);
        view.set_wrap_mode(gtk::WrapMode::WordChar);
        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_hexpand(true);
        scrolled.set_vexpand(true);
        scrolled.set_child(Some(&view));
        root.append(&heading);
        root.append(&scrolled);
        window.set_child(Some(&root));
        let preview = Rc::new(Self {
            window,
            heading,
            view,
        });
        let weak = Rc::downgrade(&preview);
        preview.window.connect_close_request(move |window| {
            if let Some(preview) = weak.upgrade() {
                preview.clear();
            }
            window.set_visible(false);
            glib::Propagation::Stop
        });
        preview
    }

    fn show(&self, title: &str, heading: &str, body: &str) {
        self.window.set_title(Some(title));
        self.heading.set_text(heading);
        self.view.buffer().set_text(body);
        // Keep editor focus: a read-only viewer must not steal keyboard focus.
        self.window.set_visible(true);
    }

    /// Clear every displayed claim before the window is hidden. The preview
    /// buffer is the only storage for its text; closing drops it eagerly so a
    /// later reopening never exposes a previous read-only result.
    fn clear(&self) {
        self.heading.set_text("");
        self.view.buffer().set_text("");
        self.window.set_title(Some(""));
    }

    fn body(&self) -> String {
        let buffer = self.view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .to_string()
    }

    fn heading_text(&self) -> String {
        self.heading.text().to_string()
    }
}

/// Interactive JSON tree preview. Rows are real buttons that select the exact
/// source node range through the revision-checked model.
pub struct JsonTreePreview {
    window: gtk::Window,
    heading: gtk::Label,
    list: gtk::ListBox,
    model: Rc<RefCell<JsonTreeModel>>,
    document: DocumentId,
    labels: RefCell<Vec<String>>,
    buttons: RefCell<Vec<gtk::Button>>,
    toggles: RefCell<Vec<Option<gtk::Button>>>,
}

impl JsonTreePreview {
    pub fn window(&self) -> &gtk::Window {
        &self.window
    }

    pub fn heading_text(&self) -> String {
        self.heading.text().to_string()
    }

    pub fn model(&self) -> Rc<RefCell<JsonTreeModel>> {
        self.model.clone()
    }

    pub fn row_count(&self) -> usize {
        self.labels.borrow().len()
    }

    pub fn row_label(&self, index: usize) -> Option<String> {
        self.labels.borrow().get(index).cloned()
    }

    pub fn row_button(&self, index: usize) -> Option<gtk::Button> {
        self.buttons.borrow().get(index).cloned()
    }

    /// Expand/collapse button for an expandable row. Scalar rows have none.
    pub fn row_toggle(&self, index: usize) -> Option<gtk::Button> {
        self.toggles.borrow().get(index).cloned().flatten()
    }

    pub fn toggle_button(&self, index: usize) -> Option<gtk::Button> {
        self.row_toggle(index)
    }

    pub fn expand_button(&self, index: usize) -> Option<gtk::Button> {
        self.row_toggle(index)
    }

    pub fn row_expanded(&self, index: usize) -> Option<bool> {
        let model = self.model.borrow();
        model.rows().get(index).map(|row| row.expanded)
    }
}

/// Interactive log filter preview. It never modifies the source document:
/// filtering only updates this read-only numbered preview.
pub struct LogFilterPreview {
    window: gtk::Window,
    source_label: gtk::Label,
    include_entry: gtk::Entry,
    exclude_entry: gtk::Entry,
    regex_check: gtk::CheckButton,
    apply_button: gtk::Button,
    clear_button: gtk::Button,
    status_label: gtk::Label,
    preview_view: gtk::TextView,
    highlight_tag: gtk::TextTag,
    source: RefCell<String>,
    filtered: RefCell<FilteredLog>,
    follow_source: Cell<bool>,
    document: DocumentId,
    shell: Weak<Shell>,
}

impl LogFilterPreview {
    pub fn window(&self) -> &gtk::Window {
        &self.window
    }

    pub fn include_entry(&self) -> &gtk::Entry {
        &self.include_entry
    }

    pub fn exclude_entry(&self) -> &gtk::Entry {
        &self.exclude_entry
    }

    pub fn regex_check(&self) -> &gtk::CheckButton {
        &self.regex_check
    }

    pub fn apply_button(&self) -> &gtk::Button {
        &self.apply_button
    }

    pub fn clear_button(&self) -> &gtk::Button {
        &self.clear_button
    }

    pub fn status_text(&self) -> String {
        self.status_label.text().to_string()
    }

    pub fn source_label_text(&self) -> String {
        self.source_label.text().to_string()
    }

    pub fn visible_line_count(&self) -> usize {
        self.filtered.borrow().visible_line_count()
    }

    pub fn preview_text(&self) -> String {
        let buffer = self.preview_view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .to_string()
    }

    pub fn preview_view(&self) -> &gtk::TextView {
        &self.preview_view
    }

    pub fn preview_buffer(&self) -> gtk::TextBuffer {
        self.preview_view.buffer()
    }

    pub fn highlight_tag(&self) -> gtk::TextTag {
        self.highlight_tag.clone()
    }

    pub fn match_tag(&self) -> gtk::TextTag {
        self.highlight_tag.clone()
    }

    /// Set the visible controls and click the real Apply button.
    pub fn apply_patterns(&self, include: &str, exclude: &str, regex: bool) {
        self.include_entry.set_text(include);
        self.exclude_entry.set_text(exclude);
        self.regex_check.set_active(regex);
        self.apply_button.emit_clicked();
    }

    pub fn clear_filter(&self) {
        self.clear_button.emit_clicked();
    }

    fn current_source(&self) -> String {
        if self.follow_source.get() {
            let retained = self
                .shell
                .upgrade()
                .and_then(|shell| shell.tabs().tab(self.document))
                .and_then(|tab| tab.follow_mode())
                .map(|mode| mode.retained_text());
            if let Some(text) = retained {
                return text;
            }
        }
        self.source.borrow().clone()
    }

    fn apply_current(&self) {
        let source = self.current_source();
        let regex = self.regex_check.is_active();
        let mut spec = LogFilterSpec::new();
        let include = self.include_entry.text().to_string();
        let exclude = self.exclude_entry.text().to_string();
        if !include.is_empty() {
            spec.push_include(if regex {
                FilterPattern::regex(include)
            } else {
                FilterPattern::literal(include)
            });
        }
        if !exclude.is_empty() {
            spec.push_exclude(if regex {
                FilterPattern::regex(exclude)
            } else {
                FilterPattern::literal(exclude)
            });
        }
        let cancel = Cancellation::default();
        let outcome = match spec.compile_with_limits(RegexLimits::default()) {
            Ok(filter) if !filter.is_empty() => {
                filter.apply_with_cancel(&source, &cancel).map(Some)
            }
            Ok(_) => Ok(None),
            Err(error) => Err(error),
        };
        match outcome {
            Ok(Some(result)) => {
                self.source.replace(source);
                let shown = result.visible_line_count();
                let total = result.total_source_lines();
                self.status_label
                    .set_text(&format!("{shown} of {total} lines shown"));
                self.render_result(&result);
                self.filtered.replace(result);
            }
            Ok(None) => {
                let unfiltered = FilteredLog::unfiltered(&source);
                let total = unfiltered.total_source_lines();
                self.source.replace(source);
                self.status_label
                    .set_text(&format!("Filter cleared — {total} lines shown"));
                self.render_result(&unfiltered);
                self.filtered.replace(unfiltered);
            }
            Err(error) => {
                self.status_label
                    .set_text(&format!("Invalid filter: {error}"));
            }
        }
    }

    fn clear_current(&self) {
        let source = self.current_source();
        let unfiltered = FilteredLog::unfiltered(&source);
        self.source.replace(source);
        self.render_result(&unfiltered);
        self.status_label.set_text("Filter cleared");
        self.filtered.replace(unfiltered);
    }

    /// Walk sorted, non-overlapping UTF-8 ranges in preview order, advancing
    /// the GTK iterator by Unicode scalars without rescanning the prefix.
    fn render_result(&self, result: &FilteredLog) {
        let numbered = result.numbered_text();
        let buffer = self.preview_view.buffer();
        buffer.set_text(&numbered);
        let mut end = buffer.start_iter();
        let mut previous_byte = 0;
        for range in result.numbered_highlights() {
            let (Some(between), Some(matched)) = (
                numbered.get(previous_byte..range.start),
                numbered.get(range.clone()),
            ) else {
                continue;
            };
            let (Ok(between), Ok(matched)) = (
                i32::try_from(between.chars().count()),
                i32::try_from(matched.chars().count()),
            ) else {
                break;
            };
            end.forward_chars(between);
            let start = end;
            end.forward_chars(matched);
            buffer.apply_tag(&self.highlight_tag, &start, &end);
            previous_byte = range.end;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputKind {
    None,
    Generic,
    Diff,
}

/// Live developer-tools state attached to one shell window.
pub struct ToolsWiring {
    shell: Weak<Shell>,
    output: RefCell<Option<Rc<OutputPreview>>>,
    diff_preview: RefCell<Option<Rc<DiffPreview>>>,
    timestamp_controls: RefCell<Option<Rc<TimestampControls>>>,
    json_tree: RefCell<Option<Rc<JsonTreePreview>>>,
    filter: RefCell<Option<Rc<LogFilterPreview>>>,
    last_output_kind: Cell<OutputKind>,
    checksum_generation: Cell<u64>,
    checksum_activity: Cell<Option<(u64, u64)>>,
}

impl ToolsWiring {
    pub fn shell(&self) -> Option<Rc<Shell>> {
        self.shell.upgrade()
    }

    /// The text currently shown in the active read-only viewer, read directly
    /// from its preview buffer. Nothing is retained after the viewer closes.
    pub fn last_output(&self) -> Option<String> {
        self.output_text()
    }

    pub fn output_window(&self) -> Option<gtk::Window> {
        match self.last_output_kind.get() {
            OutputKind::Generic => self
                .output
                .borrow()
                .as_ref()
                .filter(|preview| preview.window.is_visible())
                .map(|preview| preview.window.clone()),
            OutputKind::Diff => self
                .diff_preview
                .borrow()
                .as_ref()
                .filter(|preview| preview.window().is_visible())
                .map(|preview| preview.window().clone()),
            OutputKind::None => None,
        }
    }

    pub fn output_text(&self) -> Option<String> {
        match self.last_output_kind.get() {
            OutputKind::Generic => self
                .output
                .borrow()
                .as_ref()
                .filter(|preview| preview.window.is_visible())
                .map(|preview| preview.body()),
            OutputKind::Diff => self
                .diff_preview
                .borrow()
                .as_ref()
                .filter(|preview| preview.window().is_visible())
                .map(|preview| preview.body_text()),
            OutputKind::None => None,
        }
    }

    pub fn output_heading(&self) -> Option<String> {
        match self.last_output_kind.get() {
            OutputKind::Generic => self
                .output
                .borrow()
                .as_ref()
                .filter(|preview| preview.window.is_visible())
                .map(|preview| preview.heading_text()),
            OutputKind::Diff => self
                .diff_preview
                .borrow()
                .as_ref()
                .filter(|preview| preview.window().is_visible())
                .map(|preview| preview.heading_text()),
            OutputKind::None => None,
        }
    }

    pub fn json_tree_preview(&self) -> Option<Rc<JsonTreePreview>> {
        self.json_tree.borrow().clone()
    }

    pub fn filter_preview(&self) -> Option<Rc<LogFilterPreview>> {
        self.filter.borrow().clone()
    }

    pub fn diff_preview(&self) -> Option<Rc<DiffPreview>> {
        self.diff_preview.borrow().clone()
    }

    pub fn timestamp_preview(&self) -> Option<Rc<TimestampControls>> {
        self.timestamp_controls.borrow().clone()
    }

    pub fn timestamp_controls(&self) -> Option<Rc<TimestampControls>> {
        self.timestamp_preview()
    }

    pub fn last_diff(&self) -> Option<diff::Diff> {
        self.diff_preview
            .borrow()
            .as_ref()
            .map(|preview| preview.diff().clone())
    }

    fn show_output(&self, shell: &Shell, title: &str, heading: &str, body: &str) {
        let existing = self.output.borrow().clone();
        let preview = match existing {
            Some(existing) => existing,
            None => {
                let created = OutputPreview::new(shell, title);
                self.output.borrow_mut().replace(created.clone());
                created
            }
        };
        preview.show(title, heading, body);
        self.last_output_kind.set(OutputKind::Generic);
    }

    fn show_diff_preview(
        &self,
        shell: &Shell,
        title: &str,
        heading: &str,
        model: diff::Diff,
        linked_sides: (bool, bool),
        navigate: diff_preview::DiffNavigate,
    ) {
        if let Some(old) = self.diff_preview.borrow_mut().take() {
            old.window().destroy();
        }
        let preview = DiffPreview::new(
            shell.window(),
            title,
            heading,
            model,
            linked_sides.0,
            linked_sides.1,
            navigate,
        );
        self.diff_preview.borrow_mut().replace(preview);
        self.last_output_kind.set(OutputKind::Diff);
    }

    fn open_timestamp_controls(
        &self,
        shell: &Rc<Shell>,
        operation: TimestampOperation,
        message: Option<String>,
    ) {
        let existing = self.timestamp_controls.borrow().clone();
        if let Some(preview) = existing {
            preview.configure(operation);
            match message {
                Some(message) => preview.set_status(&message),
                None => preview
                    .set_status("Choose an explicit unit and zone when the value is ambiguous"),
            }
            preview.window().set_visible(true);
        } else {
            let preview = TimestampControls::new(shell, Some(operation), message);
            self.timestamp_controls.borrow_mut().replace(preview);
        }
    }
}

/// Install all T078 tools into a shell. Idempotent.
pub fn install_tools(shell: &Rc<Shell>) -> Rc<ToolsWiring> {
    if let Some(existing) = shell.tools() {
        return existing;
    }
    let wiring = Rc::new(ToolsWiring {
        shell: Rc::downgrade(shell),
        output: RefCell::default(),
        diff_preview: RefCell::default(),
        timestamp_controls: RefCell::default(),
        json_tree: RefCell::default(),
        filter: RefCell::default(),
        last_output_kind: Cell::new(OutputKind::None),
        checksum_generation: Cell::new(0),
        checksum_activity: Cell::new(None),
    });
    shell.attach_tools(wiring.clone());
    install_sql(shell, &wiring);
    install_lines(shell, &wiring);
    install_base64(shell, &wiring);
    install_url(shell, &wiring);
    install_timestamp(shell, &wiring);
    install_uuid(shell, &wiring);
    install_checksum(shell, &wiring);
    install_inspection(shell, &wiring);
    install_json_tree(shell, &wiring);
    install_diff(shell, &wiring);
    install_filter_log(shell, &wiring);
    install_menu_options(shell);
    wiring
}

/// Alias consistent with the other wiring modules.
pub fn install(shell: &Rc<Shell>) -> Rc<ToolsWiring> {
    install_tools(shell)
}

fn on_action(
    shell: &Rc<Shell>,
    wiring: &Rc<ToolsWiring>,
    action: &'static str,
    run: impl Fn(&Rc<Shell>, &Rc<ToolsWiring>) + 'static,
) {
    if shell.registry().spec(action).is_none() {
        return;
    }
    let weak_shell = Rc::downgrade(shell);
    let weak_wiring = Rc::downgrade(wiring);
    let handler: crate::shell::Handler = Rc::new(move || {
        if let (Some(shell), Some(wiring)) = (weak_shell.upgrade(), weak_wiring.upgrade()) {
            run(&shell, &wiring);
            shell.focus_editor();
        }
    });
    let _ = shell.registry().set_handler(action, handler);
}

fn add_string_action(
    shell: &Rc<Shell>,
    wiring: &Rc<ToolsWiring>,
    name: &'static str,
    run: impl Fn(&Rc<Shell>, &Rc<ToolsWiring>, &str) + 'static,
) {
    if shell.actions().lookup_action(name).is_some() {
        return;
    }
    let action = gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
    let weak_shell = Rc::downgrade(shell);
    let weak_wiring = Rc::downgrade(wiring);
    action.connect_activate(move |_, parameter| {
        let (Some(shell), Some(wiring)) = (weak_shell.upgrade(), weak_wiring.upgrade()) else {
            return;
        };
        let target = parameter
            .and_then(|value| value.get::<String>())
            .unwrap_or_default();
        if !shell.guard_large_view_parameterized_action(name, Some(&target)) {
            return;
        }
        run(&shell, &wiring, &target);
        shell.focus_editor();
    });
    shell.actions().add_action(&action);
}

fn service_unavailable(shell: &Shell, what: &str) {
    shell.show_status(StatusKind::Error, format!("{what}: no document is open"));
}

fn require_writable(shell: &Shell, tool: &str) -> bool {
    if shell.current().is_some_and(|tab| tab.is_read_only()) {
        shell.show_status(
            StatusKind::Error,
            format!("{tool}: the document is read-only"),
        );
        false
    } else {
        true
    }
}

fn copy_to_clipboard(tab: &Tab, text: &str) {
    tab.engine().view().clipboard().set_text(text);
}

fn focus_snapshot(engine: &dyn EditorEngine) -> (String, Version, Option<std::ops::Range<usize>>) {
    let text = engine.text();
    let version = engine.version();
    let selection = engine.selection();
    (text, version, selection)
}

// ---------------------------------------------------------------------------
// SQL format / minify / validate
// ---------------------------------------------------------------------------

fn install_sql(shell: &Rc<Shell>, wiring: &Rc<ToolsWiring>) {
    for (action, command, label) in [
        (SQL_FORMAT, Command::PrettyPrint, "Format SQL"),
        (SQL_MINIFY, Command::Minify, "Minify SQL"),
        (SQL_VALIDATE, Command::Validate, "Validate SQL"),
    ] {
        on_action(shell, wiring, action, move |shell, _wiring| {
            if command.may_edit() && !require_writable(shell, label) {
                return;
            }
            let Some(tab) = shell.current() else {
                service_unavailable(shell, label);
                return;
            };
            let engine = tab.engine();
            let (text, version, selection) = focus_snapshot(engine);
            let snapshot = Snapshot {
                version,
                text: &text,
                selection,
            };
            match sql::run_sql(&snapshot, command) {
                Ok(outcome) => {
                    let message = outcome.status_message();
                    let kind = if matches!(&outcome, sql::SqlOutcome::Rejected { .. }) {
                        StatusKind::Error
                    } else {
                        StatusKind::Info
                    };
                    match outcome.into_edit(version) {
                        Ok(Some(edit)) => match engine.replace(version, &edit) {
                            Ok(_) => {
                                shell.tabs().changed();
                                shell.schedule_state_after_change();
                                shell.show_status(kind, message);
                            }
                            Err(error) => {
                                shell.show_status(StatusKind::Error, format!("{label}: {error}"))
                            }
                        },
                        Ok(None) => shell.show_status(kind, message),
                        Err(error) => {
                            shell.show_status(StatusKind::Error, format!("{label}: {error}"))
                        }
                    }
                }
                Err(error) => shell.show_status(StatusKind::Error, format!("{label}: {error}")),
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Line operations
// ---------------------------------------------------------------------------

fn install_lines(shell: &Rc<Shell>, wiring: &Rc<ToolsWiring>) {
    for operation in LineOperation::ALL {
        let action = operation.action_name();
        let label = operation.label().replace('_', "");
        on_action(shell, wiring, action, move |shell, _wiring| {
            if operation.may_edit() && !require_writable(shell, &label) {
                return;
            }
            let Some(tab) = shell.current() else {
                service_unavailable(shell, &label);
                return;
            };
            let engine = tab.engine();
            let (text, version, selection) = focus_snapshot(engine);
            let had_selection = selection.is_some();
            let snapshot = Snapshot {
                version,
                text: &text,
                selection,
            };
            match lines::run_lines(&snapshot, operation) {
                Ok(outcome) => {
                    let message = outcome.status_message();
                    let after = outcome.after.clone();
                    match outcome.into_edit(version) {
                        Ok(Some(edit)) => match engine.replace(version, &edit) {
                            Ok(_) => {
                                if had_selection {
                                    let _ = engine.select(after);
                                }
                                shell.tabs().changed();
                                shell.schedule_state_after_change();
                                shell.show_status(StatusKind::Info, message);
                            }
                            Err(error) => {
                                shell.show_status(StatusKind::Error, format!("{label}: {error}"))
                            }
                        },
                        Ok(None) => shell.show_status(StatusKind::Info, message),
                        Err(error) => {
                            shell.show_status(StatusKind::Error, format!("{label}: {error}"))
                        }
                    }
                }
                Err(error) => shell.show_status(StatusKind::Error, format!("{label}: {error}")),
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Base64
// ---------------------------------------------------------------------------

fn run_base64(shell: &Rc<Shell>, operation: base64::Base64Operation, label: &'static str) {
    if !require_writable(shell, label) {
        return;
    }
    let Some(tab) = shell.current() else {
        service_unavailable(shell, label);
        return;
    };
    let engine = tab.engine();
    let (text, version, selection) = focus_snapshot(engine);
    let snapshot = Snapshot {
        version,
        text: &text,
        selection,
    };
    match base64::run_snapshot(&snapshot, operation) {
        Ok(result) => match result.into_edit(version) {
            Ok(Some(edit)) => match engine.replace(version, &edit) {
                Ok(_) => {
                    shell.tabs().changed();
                    shell.schedule_state_after_change();
                    shell.show_status(
                        StatusKind::Info,
                        match operation {
                            base64::Base64Operation::Encode => "Encoded Base64",
                            base64::Base64Operation::Decode => "Decoded Base64",
                        },
                    );
                }
                Err(error) => shell.show_status(StatusKind::Error, format!("{label}: {error}")),
            },
            Ok(None) => shell.show_status(
                StatusKind::Info,
                match operation {
                    base64::Base64Operation::Encode => "Base64 selection is empty",
                    base64::Base64Operation::Decode => "Base64 decoded text is unchanged",
                },
            ),
            Err(error) => shell.show_status(StatusKind::Error, format!("{label}: {error}")),
        },
        Err(error) => shell.show_status(StatusKind::Error, format!("{label}: {error}")),
    }
}

fn install_base64(shell: &Rc<Shell>, wiring: &Rc<ToolsWiring>) {
    on_action(shell, wiring, BASE64_ENCODE, |shell, _wiring| {
        run_base64(shell, base64::Base64Operation::Encode, "Encode Base64");
    });
    on_action(shell, wiring, BASE64_DECODE, |shell, _wiring| {
        run_base64(shell, base64::Base64Operation::Decode, "Decode Base64");
    });
}

// ---------------------------------------------------------------------------
// URL percent encoding
// ---------------------------------------------------------------------------

fn url_mode_from_target(target: &str) -> Option<UrlMode> {
    match target.trim().to_ascii_lowercase().as_str() {
        "component" | "uri" | "uri-component" | "percent" | "percent-encoding" => {
            Some(UrlMode::Component)
        }
        "form" | "form-urlencoded" | "application/x-www-form-urlencoded" => Some(UrlMode::Form),
        _ => None,
    }
}

fn encoded_url_suffix(operation: UrlOperation, mode: UrlMode) -> &'static str {
    match (operation, mode) {
        (UrlOperation::Encode, UrlMode::Component) => "URL component encoded",
        (UrlOperation::Encode, UrlMode::Form) => "Form URL encoded",
        (UrlOperation::Decode, UrlMode::Component) => "URL component decoded",
        (UrlOperation::Decode, UrlMode::Form) => "Form URL decoded",
    }
}

fn run_url(shell: &Rc<Shell>, operation: UrlOperation, mode: UrlMode) {
    let label = encoded_url_suffix(operation, mode);
    if !require_writable(shell, label) {
        return;
    }
    let Some(tab) = shell.current() else {
        service_unavailable(shell, label);
        return;
    };
    let engine = tab.engine();
    let (text, version, selection) = focus_snapshot(engine);
    let snapshot = Snapshot {
        version,
        text: &text,
        selection,
    };
    match url::run_snapshot(&snapshot, operation, mode) {
        Ok(result) => match result.into_edit(version) {
            Ok(Some(edit)) => match engine.replace(version, &edit) {
                Ok(_) => {
                    shell.tabs().changed();
                    shell.schedule_state_after_change();
                    shell.show_status(StatusKind::Info, label);
                }
                Err(error) => shell.show_status(StatusKind::Error, format!("{label}: {error}")),
            },
            Ok(None) => shell.show_status(StatusKind::Info, format!("{label}: unchanged")),
            Err(error) => shell.show_status(StatusKind::Error, format!("{label}: {error}")),
        },
        Err(error) => shell.show_status(StatusKind::Error, format!("{label}: {error}")),
    }
}

fn install_url(shell: &Rc<Shell>, wiring: &Rc<ToolsWiring>) {
    on_action(shell, wiring, URL_ENCODE_COMPONENT, |shell, _wiring| {
        run_url(shell, UrlOperation::Encode, UrlMode::Component);
    });
    on_action(shell, wiring, URL_ENCODE_FORM, |shell, _wiring| {
        run_url(shell, UrlOperation::Encode, UrlMode::Form);
    });
    on_action(shell, wiring, URL_DECODE_COMPONENT, |shell, _wiring| {
        run_url(shell, UrlOperation::Decode, UrlMode::Component);
    });
    on_action(shell, wiring, URL_DECODE_FORM, |shell, _wiring| {
        run_url(shell, UrlOperation::Decode, UrlMode::Form);
    });
    add_string_action(
        shell,
        wiring,
        URL_ENCODE,
        |shell, _wiring, target| match url_mode_from_target(target) {
            Some(mode) => run_url(shell, UrlOperation::Encode, mode),
            None => shell.show_status(
                StatusKind::Error,
                format!("URL Encode: unknown mode {target:?}"),
            ),
        },
    );
    add_string_action(
        shell,
        wiring,
        URL_DECODE,
        |shell, _wiring, target| match url_mode_from_target(target) {
            Some(mode) => run_url(shell, UrlOperation::Decode, mode),
            None => shell.show_status(
                StatusKind::Error,
                format!("URL Decode: unknown mode {target:?}"),
            ),
        },
    );
}

// ---------------------------------------------------------------------------
// Timestamp conversion
// ---------------------------------------------------------------------------

fn run_timestamp(
    shell: &Rc<Shell>,
    wiring: &Rc<ToolsWiring>,
    operation: TimestampOperation,
    label: &str,
) {
    if !require_writable(shell, label) {
        return;
    }
    let Some(tab) = shell.current() else {
        service_unavailable(shell, label);
        return;
    };
    let engine = tab.engine();
    let (text, version, selection) = focus_snapshot(engine);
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
                    shell.show_status(StatusKind::Info, label);
                }
                Err(error) => shell.show_status(StatusKind::Error, format!("{label}: {error}")),
            },
            Ok(None) => shell.show_status(StatusKind::Info, format!("{label}: unchanged")),
            Err(error) => shell.show_status(StatusKind::Error, format!("{label}: {error}")),
        },
        Err(TimestampError::AmbiguousUnit {
            diagnostic,
            as_seconds,
            as_milliseconds,
        }) => {
            let message = format!(
                "ambiguous unit; as seconds: {as_seconds}; as milliseconds: {as_milliseconds}; \
                 choose Seconds or Milliseconds ({diagnostic})"
            );
            shell.show_status(StatusKind::Error, format!("{label}: {message}"));
            wiring.open_timestamp_controls(shell, operation, Some(message));
        }
        Err(error) => shell.show_status(StatusKind::Error, format!("{label}: {error}")),
    }
}

fn timestamp_unit_token(token: &str) -> Option<Option<EpochUnit>> {
    match token.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Some(None),
        "s" | "sec" | "second" | "seconds" => Some(Some(EpochUnit::Seconds)),
        "ms" | "milli" | "millis" | "millisecond" | "milliseconds" => {
            Some(Some(EpochUnit::Milliseconds))
        }
        _ => None,
    }
}

fn timestamp_zone_token(token: &str) -> Option<Zone> {
    let lower = token.trim().to_ascii_lowercase();
    if lower == "fixed" {
        return Some(Zone::Utc);
    }
    let offset_text = lower
        .strip_prefix("fixed-")
        .or_else(|| lower.strip_prefix("fixed:"))
        .or_else(|| lower.strip_prefix("fixed"))
        .unwrap_or(lower.as_str());
    match offset_text {
        "utc" | "z" => Some(Zone::Utc),
        _ => UtcOffset::parse(offset_text).map(Zone::Fixed),
    }
}

fn timestamp_operation_from_parts(
    timestamp_to_epoch: bool,
    unit: Option<EpochUnit>,
    zone: Zone,
) -> TimestampOperation {
    if timestamp_to_epoch {
        TimestampOperation::TimestampToEpoch {
            unit,
            assume: Some(zone),
        }
    } else {
        TimestampOperation::EpochToTimestamp { unit, zone }
    }
}

fn timestamp_operation_from_target(target: &str) -> Option<TimestampOperation> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let colon_direction = if lower.starts_with("epoch:") {
        Some(false)
    } else if lower.starts_with("timestamp:") {
        Some(true)
    } else {
        None
    };
    if let Some(timestamp_to_epoch) = colon_direction {
        let rest = &trimmed[trimmed.find(':')? + 1..];
        let (unit_token, zone_token) = rest.split_once(':')?;
        let unit = timestamp_unit_token(unit_token)?;
        let zone = timestamp_zone_token(zone_token)?;
        return Some(timestamp_operation_from_parts(
            timestamp_to_epoch,
            unit,
            zone,
        ));
    }

    let (timestamp_to_epoch, rest) = if lower.starts_with("epoch-") {
        (false, &trimmed["epoch-".len()..])
    } else if lower.starts_with("timestamp-") {
        (true, &trimmed["timestamp-".len()..])
    } else {
        return None;
    };
    let rest_lower = rest.to_ascii_lowercase();
    let (unit, zone_text) = if rest_lower == "auto" {
        (None, "utc")
    } else if rest_lower == "seconds" {
        (Some(EpochUnit::Seconds), "utc")
    } else if rest_lower == "milliseconds" {
        (Some(EpochUnit::Milliseconds), "utc")
    } else if let Some(zone) = rest_lower
        .strip_prefix("auto-")
        .or_else(|| rest_lower.strip_prefix("auto:"))
    {
        (None, zone)
    } else if let Some(zone) = rest_lower
        .strip_prefix("seconds-")
        .or_else(|| rest_lower.strip_prefix("seconds:"))
    {
        (Some(EpochUnit::Seconds), zone)
    } else {
        let zone = rest_lower
            .strip_prefix("milliseconds-")
            .or_else(|| rest_lower.strip_prefix("milliseconds:"))?;
        (Some(EpochUnit::Milliseconds), zone)
    };
    let zone = timestamp_zone_token(zone_text)?;
    Some(timestamp_operation_from_parts(
        timestamp_to_epoch,
        unit,
        zone,
    ))
}

fn install_timestamp(shell: &Rc<Shell>, wiring: &Rc<ToolsWiring>) {
    on_action(
        shell,
        wiring,
        TIMESTAMP_EPOCH_TO_TIMESTAMP,
        |shell, wiring| {
            run_timestamp(
                shell,
                wiring,
                TimestampOperation::EpochToTimestamp {
                    unit: None,
                    zone: Zone::Utc,
                },
                "Convert Unix Time to Timestamp",
            );
        },
    );
    on_action(
        shell,
        wiring,
        TIMESTAMP_TIMESTAMP_TO_EPOCH,
        |shell, wiring| {
            run_timestamp(
                shell,
                wiring,
                TimestampOperation::TimestampToEpoch {
                    unit: None,
                    assume: Some(Zone::Utc),
                },
                "Convert Timestamp to Unix Time",
            );
        },
    );
    on_action(shell, wiring, TIMESTAMP_OPTIONS, |shell, wiring| {
        wiring.open_timestamp_controls(
            shell,
            TimestampOperation::EpochToTimestamp {
                unit: None,
                zone: Zone::Utc,
            },
            None,
        );
    });
    add_string_action(shell, wiring, TIMESTAMP_CONVERT, |shell, wiring, target| {
        match timestamp_operation_from_target(target) {
            Some(operation) => run_timestamp(shell, wiring, operation, operation.label()),
            None => shell.show_status(
                StatusKind::Error,
                format!("Timestamp conversion: unknown option {target:?}"),
            ),
        }
    });
}

// ---------------------------------------------------------------------------
// UUID v4
// ---------------------------------------------------------------------------

fn parse_uuid_format(value: &str) -> Option<UuidFormat> {
    match value.to_ascii_lowercase().as_str() {
        "hyphenated" | "hyphenated-lower" | "h" => Some(UuidFormat::Hyphenated),
        "hyphenated-upper" | "hyphenated-uppercase" | "hu" => Some(UuidFormat::HyphenatedUpper),
        "simple" | "simple-lower" | "s" => Some(UuidFormat::Simple),
        "simple-upper" | "simple-uppercase" | "su" => Some(UuidFormat::SimpleUpper),
        "braced" | "braced-lower" | "b" => Some(UuidFormat::Braced),
        "braced-upper" | "braced-uppercase" | "bu" => Some(UuidFormat::BracedUpper),
        "urn" | "urn-lower" | "u" => Some(UuidFormat::Urn),
        "urn-upper" | "urn-uppercase" | "uu" => Some(UuidFormat::UrnUpper),
        _ => None,
    }
}

fn parse_uuid_separator(value: &str) -> Option<UuidSeparator> {
    match value.to_ascii_lowercase().as_str() {
        "newline" | "new-line" | "lf" => Some(UuidSeparator::Newline),
        "crlf" => Some(UuidSeparator::CrLf),
        "space" => Some(UuidSeparator::Space),
        "comma" => Some(UuidSeparator::Comma),
        "comma-space" | "commaandspace" => Some(UuidSeparator::CommaSpace),
        _ => None,
    }
}

fn parse_uuid_batch_target(target: &str) -> Result<(bool, UuidOptions), String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("missing UUID batch options".to_owned());
    }
    let (copy_only, count, format, separator) = if trimmed.contains(':') {
        let tokens: Vec<&str> = trimmed.split(':').collect();
        if !(2..=4).contains(&tokens.len()) {
            return Err("UUID batch target must be insert|copy:count[:format[:separator]]".into());
        }
        let copy = match tokens[0].to_ascii_lowercase().as_str() {
            "insert" => false,
            "copy" => true,
            other => return Err(format!("unknown UUID mode {other:?}")),
        };
        let count: usize = tokens[1]
            .parse()
            .map_err(|_| format!("invalid UUID count {:?}", tokens[1]))?;
        let format = match tokens.get(2) {
            Some(value) => {
                parse_uuid_format(value).ok_or_else(|| format!("unknown UUID format {value:?}"))?
            }
            None => UuidFormat::Hyphenated,
        };
        let separator = match tokens.get(3) {
            Some(value) => parse_uuid_separator(value)
                .ok_or_else(|| format!("unknown UUID separator {value:?}"))?,
            None => UuidSeparator::Newline,
        };
        (copy, count, format, separator)
    } else {
        // Menu targets use simple dash slugs: insert-5 / copy-5.
        let tokens: Vec<&str> = trimmed.split('-').collect();
        if tokens.len() != 2 {
            return Err("UUID batch target must be insert|copy:count[:format[:separator]]".into());
        }
        let copy = match tokens[0].to_ascii_lowercase().as_str() {
            "insert" => false,
            "copy" => true,
            other => return Err(format!("unknown UUID mode {other:?}")),
        };
        let count: usize = tokens[1]
            .parse()
            .map_err(|_| format!("invalid UUID count {:?}", tokens[1]))?;
        (copy, count, UuidFormat::Hyphenated, UuidSeparator::Newline)
    };
    let mut options = UuidOptions::new(count, format).with_separator(separator);
    if copy_only {
        options = options.copy_only();
    }
    Ok((copy_only, options))
}

fn run_uuid(shell: &Rc<Shell>, mut options: UuidOptions) {
    let copy_only = options.copy_only;
    if !copy_only && !require_writable(shell, "Insert UUID") {
        return;
    }
    let Some(tab) = shell.current() else {
        service_unavailable(shell, "Generate UUID");
        return;
    };
    if tab.is_read_only() {
        options.read_only = true;
    }
    if !copy_only && options.read_only {
        shell.show_status(
            StatusKind::Error,
            "Insert UUID: the document is read-only; UUIDs can only be copied",
        );
        return;
    }
    let engine = tab.engine();
    let (text, version, selection) = focus_snapshot(engine);
    // A collapsed caret is a real insertion point for UUID generation; an
    // absent caret falls back to the module's append-at-end behavior.
    let selection = selection.or_else(|| engine.caret().map(|caret| caret..caret));
    let snapshot = Snapshot {
        version,
        text: &text,
        selection,
    };
    match uuid::run_snapshot(&snapshot, &options) {
        Ok(result) => {
            let batch_text = result.clipboard_text().to_owned();
            let count = options.count;
            if copy_only {
                copy_to_clipboard(&tab, &batch_text);
                shell.show_status(StatusKind::Info, format!("Copied {count} UUID v4 value(s)"));
                if let Some(wiring) = shell.tools() {
                    wiring.show_output(
                        shell,
                        "UUID v4 (copy only)",
                        &format!("{count} UUID v4 value(s) — copied to clipboard"),
                        &batch_text,
                    );
                }
                return;
            }
            match result.into_edit(version) {
                Ok(Some(edit)) => match engine.replace(version, &edit) {
                    Ok(_) => {
                        shell.tabs().changed();
                        shell.schedule_state_after_change();
                        shell.show_status(
                            StatusKind::Info,
                            format!(
                                "Inserted {count} UUID v4 value(s); one Undo reverses the batch"
                            ),
                        );
                    }
                    Err(error) => {
                        shell.show_status(StatusKind::Error, format!("Insert UUID: {error}"))
                    }
                },
                Ok(None) => shell.show_status(StatusKind::Info, "No UUID inserted"),
                Err(error) => shell.show_status(StatusKind::Error, format!("Insert UUID: {error}")),
            }
        }
        Err(error) => shell.show_status(StatusKind::Error, format!("UUID: {error}")),
    }
}

fn install_uuid(shell: &Rc<Shell>, wiring: &Rc<ToolsWiring>) {
    on_action(shell, wiring, UUID_INSERT, |shell, _wiring| {
        run_uuid(shell, UuidOptions::default());
    });
    on_action(shell, wiring, UUID_COPY, |shell, _wiring| {
        run_uuid(shell, UuidOptions::default().copy_only());
    });
    add_string_action(shell, wiring, UUID_BATCH, |shell, _wiring, target| {
        match parse_uuid_batch_target(target) {
            Ok((_copy, options)) => run_uuid(shell, options),
            Err(message) => shell.show_status(StatusKind::Error, format!("UUID batch: {message}")),
        }
    });
}

// ---------------------------------------------------------------------------
// Checksums
// ---------------------------------------------------------------------------

const CHECKSUM_FILE_JOB_KEY: &str = "checksum:raw-file";

fn run_checksum(
    shell: &Rc<Shell>,
    wiring: &Rc<ToolsWiring>,
    algorithm: checksum::ChecksumAlgorithm,
    raw_file_bytes: bool,
) {
    let label = match (raw_file_bytes, algorithm) {
        (false, checksum::ChecksumAlgorithm::Sha256) => "SHA-256 of Editor Text",
        (false, checksum::ChecksumAlgorithm::Crc32) => "CRC-32 of Editor Text",
        (true, checksum::ChecksumAlgorithm::Sha256) => "SHA-256 of Raw File Bytes",
        (true, checksum::ChecksumAlgorithm::Crc32) => "CRC-32 of Raw File Bytes",
    };
    let Some(tab) = shell.current() else {
        service_unavailable(shell, label);
        return;
    };
    let generation = wiring.checksum_generation.get().wrapping_add(1);
    wiring.checksum_generation.set(generation);
    // Any new checksum action supersedes a raw-file worker that is still
    // streaming, including an editor-text checksum action. Clear its activity
    // immediately so rapid repetitions keep a single visible entry.
    if let Some(performance) = shell.performance() {
        performance.scheduler().cancel_key(CHECKSUM_FILE_JOB_KEY);
        if let Some((activity, seen_generation)) = wiring.checksum_activity.get() {
            wiring.checksum_activity.set(None);
            if seen_generation != generation {
                performance.finish_activity(activity);
            }
        }
    }
    if raw_file_bytes {
        let Some(path) = tab.path() else {
            shell.show_status(
                StatusKind::Error,
                format!("{label}: the document has no file on disk; save it first"),
            );
            return;
        };
        let performance = match shell.performance() {
            Some(performance) => performance,
            None => crate::wiring::performance::install_performance(shell),
        };
        let document = tab.id();
        let expected_path: PathBuf = path;
        let worker_path = expected_path.clone();
        let (sender, receiver) = mpsc::channel();
        let worker_label = label.to_owned();
        let name = expected_path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| expected_path.display().to_string());
        let activity = performance.begin_activity(format!("{worker_label}: {name}"));
        let submitted = performance.scheduler().submit(
            JobSpec::background("checksum-file").with_supersede_key(CHECKSUM_FILE_JOB_KEY),
            move |ctx| {
                let progress = ctx.progress();
                let result = checksum::report_file_cancellable(
                    &worker_path,
                    |done, total| progress.set_bytes(done, total),
                    || ctx.is_cancelled(),
                );
                match result {
                    Ok(Some(report)) => {
                        if ctx.is_cancelled() {
                            return Err(JobError::Cancelled);
                        }
                        let _ = sender.send(Ok(report));
                        Ok(())
                    }
                    Ok(None) => Err(JobError::Cancelled),
                    Err(error) => {
                        if ctx.is_cancelled() {
                            return Err(JobError::Cancelled);
                        }
                        let _ = sender.send(Err(error));
                        Ok(())
                    }
                }
            },
        );
        let handle = match submitted {
            Ok(handle) => handle,
            Err(error) => {
                performance.finish_activity(activity);
                shell.show_status(
                    StatusKind::Error,
                    format!("{label}: could not start the file checksum worker ({error})"),
                );
                return;
            }
        };
        let job_id = handle.id();
        let token = handle.token();
        drop(handle);
        wiring.checksum_activity.set(Some((activity, generation)));
        shell.show_status(
            StatusKind::Info,
            format!("{label}: hashing raw file bytes…"),
        );
        let weak_shell = Rc::downgrade(shell);
        let weak_wiring = Rc::downgrade(wiring);
        let weak_performance = Rc::downgrade(&performance);
        let _ = glib::timeout_add_local(Duration::from_millis(5), move || {
            let (Some(shell), Some(wiring), Some(performance)) = (
                weak_shell.upgrade(),
                weak_wiring.upgrade(),
                weak_performance.upgrade(),
            ) else {
                return glib::ControlFlow::Break;
            };
            let finish_activity = || {
                if wiring.checksum_activity.get() == Some((activity, generation)) {
                    wiring.checksum_activity.set(None);
                }
                performance.finish_activity(activity);
            };
            if wiring.checksum_generation.get() != generation {
                performance.scheduler().cancel(job_id);
                finish_activity();
                return glib::ControlFlow::Break;
            }
            let current_tab = shell.tabs().tab(document);
            let tab_matches = current_tab
                .as_ref()
                .is_some_and(|tab| tab.path().as_deref() == Some(expected_path.as_path()));
            if !tab_matches {
                performance.scheduler().cancel(job_id);
                finish_activity();
                let message = match current_tab {
                    None => format!(
                        "{worker_label}: the requested document was closed; result discarded"
                    ),
                    Some(_) => format!(
                        "{worker_label}: the requested document path changed; result discarded"
                    ),
                };
                shell.show_status(StatusKind::Error, message);
                return glib::ControlFlow::Break;
            }
            if token.is_cancelled() || !performance.jobs_ui().contains_activity(activity) {
                finish_activity();
                return glib::ControlFlow::Break;
            }
            if let Some(progress) = performance.scheduler().progress(job_id) {
                let fraction = progress
                    .bytes_total
                    .filter(|total| *total > 0)
                    .map(|total| progress.bytes_done as f64 / total as f64);
                let detail = match progress.bytes_total.filter(|total| *total > 0) {
                    Some(total) => format!("{} of {} bytes", progress.bytes_done, total),
                    None => format!("{} bytes", progress.bytes_done),
                };
                performance.update_activity(activity, fraction, Some(detail));
            }
            match receiver.try_recv() {
                Ok(Ok(report)) => {
                    finish_activity();
                    let Some(current_tab) = shell.tabs().tab(document) else {
                        return glib::ControlFlow::Break;
                    };
                    if current_tab.path().as_deref() != Some(expected_path.as_path()) {
                        return glib::ControlFlow::Break;
                    }
                    copy_to_clipboard(&current_tab, &report.copy_text());
                    let heading = format!(
                        "{} — {} ({})",
                        checksum::ChecksumInputMode::RawFileBytes.label(),
                        expected_path.display(),
                        report.scope_label()
                    );
                    wiring.show_output(
                        &shell,
                        "Checksum — Raw File Bytes",
                        &heading,
                        &report.render(),
                    );
                    shell.show_status(
                        StatusKind::Info,
                        format!("{worker_label} computed for raw file bytes and copied"),
                    );
                    glib::ControlFlow::Break
                }
                Ok(Err(error)) => {
                    finish_activity();
                    shell.show_status(StatusKind::Error, format!("{worker_label}: {error}"));
                    glib::ControlFlow::Break
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if token.is_cancelled() {
                        finish_activity();
                        return glib::ControlFlow::Break;
                    }
                    glib::ControlFlow::Continue
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    finish_activity();
                    if !token.is_cancelled() && wiring.checksum_generation.get() == generation {
                        shell.show_status(
                            StatusKind::Error,
                            format!("{worker_label}: file checksum worker stopped unexpectedly"),
                        );
                    }
                    glib::ControlFlow::Break
                }
            }
        });
        return;
    }
    let engine = tab.engine();
    let (text, version, selection) = focus_snapshot(engine);
    let snapshot = Snapshot {
        version,
        text: &text,
        selection,
    };
    match checksum::report_snapshot(&snapshot) {
        Ok(report) => {
            copy_to_clipboard(&tab, &report.copy_text());
            let heading = format!(
                "{} — {}",
                checksum::ChecksumInputMode::EditorText.label(),
                report.scope_label()
            );
            wiring.show_output(shell, "Checksum — Editor Text", &heading, &report.render());
            shell.show_status(StatusKind::Info, format!("{label} computed and copied"));
        }
        Err(error) => shell.show_status(StatusKind::Error, format!("{label}: {error}")),
    }
}

/// True when a `win.checksum::<target>` parameter selects raw-file bytes
/// (`file:*`, `raw:*`, `raw-file:*` or `raw-file-bytes:*`), the only checksum
/// mode safe to run against a large-file viewer tab.
pub(crate) fn checksum_target_is_raw_file(target: &str) -> bool {
    matches!(checksum_target(target), Some((_, true)))
}

fn checksum_target(target: &str) -> Option<(checksum::ChecksumAlgorithm, bool)> {
    let normalized = target.trim().to_ascii_lowercase();
    let parts: Vec<&str> = normalized.split(':').collect();
    let (prefix, algorithm_token) = match parts.as_slice() {
        [single] => match *single {
            "sha256" | "sha256sum" => {
                return Some((checksum::ChecksumAlgorithm::Sha256, false));
            }
            "crc32" | "crc32sum" => {
                return Some((checksum::ChecksumAlgorithm::Crc32, false));
            }
            // Hyphenated targets such as `file-sha256` or `raw-file-bytes:crc32`.
            _ => match (*single).rsplit_once('-') {
                Some((prefix, algorithm)) => (prefix, algorithm),
                None => return None,
            },
        },
        [prefix, algorithm] => (*prefix, *algorithm),
        _ => return None,
    };
    let algorithm = match algorithm_token {
        "sha256" | "sha256sum" => checksum::ChecksumAlgorithm::Sha256,
        "crc32" | "crc32sum" => checksum::ChecksumAlgorithm::Crc32,
        _ => return None,
    };
    let raw = match prefix {
        "text" | "editor" | "editor-text" => false,
        "file" | "raw" | "raw-file" | "raw-file-bytes" => true,
        _ => return None,
    };
    Some((algorithm, raw))
}

fn install_checksum(shell: &Rc<Shell>, wiring: &Rc<ToolsWiring>) {
    on_action(shell, wiring, CHECKSUM_EDITOR_SHA256, |shell, wiring| {
        run_checksum(shell, wiring, checksum::ChecksumAlgorithm::Sha256, false);
    });
    on_action(shell, wiring, CHECKSUM_EDITOR_CRC32, |shell, wiring| {
        run_checksum(shell, wiring, checksum::ChecksumAlgorithm::Crc32, false);
    });
    on_action(shell, wiring, CHECKSUM_FILE_SHA256, |shell, wiring| {
        run_checksum(shell, wiring, checksum::ChecksumAlgorithm::Sha256, true);
    });
    on_action(shell, wiring, CHECKSUM_FILE_CRC32, |shell, wiring| {
        run_checksum(shell, wiring, checksum::ChecksumAlgorithm::Crc32, true);
    });
    add_string_action(
        shell,
        wiring,
        CHECKSUM,
        |shell, wiring, target| match checksum_target(target) {
            Some((algorithm, raw)) => run_checksum(shell, wiring, algorithm, raw),
            None => shell.show_status(
                StatusKind::Error,
                format!("Checksum: unknown option {target:?}"),
            ),
        },
    );
}

// ---------------------------------------------------------------------------
// JWT inspection (local, read-only, unverified)
// ---------------------------------------------------------------------------

fn install_inspection(shell: &Rc<Shell>, wiring: &Rc<ToolsWiring>) {
    on_action(shell, wiring, JWT_INSPECT, |shell, wiring| {
        let Some(tab) = shell.current() else {
            service_unavailable(shell, "Inspect JWT");
            return;
        };
        let engine = tab.engine();
        let (text, version, selection) = focus_snapshot(engine);
        let snapshot = Snapshot {
            version,
            text: &text,
            selection,
        };
        match jwt::inspect_snapshot(&snapshot) {
            Ok(view) => {
                let body = view.render_unverified();
                wiring.show_output(
                    shell,
                    "JWT Inspector (Unverified)",
                    jwt::UNVERIFIED_LABEL,
                    &body,
                );
                // Never put the token or decoded claims into the status line.
                shell.show_status(
                    StatusKind::Info,
                    "JWT inspected locally (unverified; signature not checked)",
                );
            }
            Err(error) => shell.show_status(StatusKind::Error, format!("Inspect JWT: {error}")),
        }
    });
}

// ---------------------------------------------------------------------------
// JSON tree preview
// ---------------------------------------------------------------------------

fn populate_json_rows(
    shell: &Rc<Shell>,
    wiring: &Rc<ToolsWiring>,
    preview: &Rc<JsonTreePreview>,
    model: &JsonTreeModel,
) {
    while let Some(child) = preview.list.first_child() {
        preview.list.remove(&child);
    }
    preview.labels.borrow_mut().clear();
    preview.buttons.borrow_mut().clear();
    preview.toggles.borrow_mut().clear();
    for row in model.rows() {
        let label = format!(
            "{}{} {} = {} @ {}",
            "  ".repeat(row.depth),
            row.key_label(),
            row.type_label(),
            row.value,
            row.location_label()
        );
        let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let toggle = if row.expandable {
            let toggle = gtk::Button::builder()
                .label(if row.expanded { "▾" } else { "▸" })
                .focus_on_click(false)
                .build();
            toggle.set_tooltip_text(Some(if row.expanded {
                "Collapse this JSON node"
            } else {
                "Expand this JSON node"
            }));
            let node = row.node;
            let weak_preview = Rc::downgrade(preview);
            let weak_shell = Rc::downgrade(shell);
            let weak_wiring = Rc::downgrade(wiring);
            toggle.connect_clicked(move |_| {
                let Some(preview) = weak_preview.upgrade() else {
                    return;
                };
                {
                    let mut model = preview.model.borrow_mut();
                    let _ = model.toggle(node);
                }
                if let (Some(shell), Some(wiring)) = (weak_shell.upgrade(), weak_wiring.upgrade()) {
                    let model = preview.model.borrow();
                    populate_json_rows(&shell, &wiring, &preview, &model);
                }
            });
            row_box.append(&toggle);
            Some(toggle)
        } else {
            let spacer = gtk::Label::new(Some("  "));
            row_box.append(&spacer);
            None
        };
        let button = gtk::Button::builder()
            .label(&label)
            .focus_on_click(false)
            .build();
        button.set_halign(gtk::Align::Fill);
        button.set_hexpand(true);
        if let Some(child) = button.child().and_then(|c| c.downcast::<gtk::Label>().ok()) {
            child.set_xalign(0.0);
        }
        let node = row.node;
        let weak_shell = Rc::downgrade(shell);
        let weak_wiring = Rc::downgrade(wiring);
        let document = preview.document;
        button.connect_clicked(move |_| {
            if let (Some(shell), Some(wiring)) = (weak_shell.upgrade(), weak_wiring.upgrade()) {
                wiring.navigate_json_row(&shell, document, node);
                shell.focus_editor();
            }
        });
        row_box.append(&button);
        preview.list.append(&row_box);
        preview.labels.borrow_mut().push(label);
        preview.buttons.borrow_mut().push(button);
        preview.toggles.borrow_mut().push(toggle);
    }
}

fn install_json_tree(shell: &Rc<Shell>, wiring: &Rc<ToolsWiring>) {
    on_action(shell, wiring, JSON_TREE, |shell, wiring| {
        let Some(tab) = shell.current() else {
            service_unavailable(shell, "JSON Tree");
            return;
        };
        let engine = tab.engine();
        let (text, version, selection) = focus_snapshot(engine);
        let snapshot = Snapshot {
            version,
            text: &text,
            selection,
        };
        if let Some(old) = wiring.json_tree.borrow_mut().take() {
            old.window.destroy();
        }
        let model = Rc::new(RefCell::new(JsonTreeModel::new()));
        let refresh = model.borrow_mut().open(&snapshot);
        let built = match refresh {
            Ok(Refresh::Built { nodes }) => {
                format!("JSON tree: {nodes} value(s) — click a row to select it")
            }
            Ok(Refresh::Unchanged) => "JSON tree unchanged".to_owned(),
            Ok(Refresh::Invalid(diagnostic)) => {
                shell.show_status(StatusKind::Error, format!("Invalid JSON: {diagnostic}"));
                wiring.show_output(shell, "JSON Tree", "Invalid JSON", &diagnostic.to_string());
                return;
            }
            Err(error) => {
                shell.show_status(StatusKind::Error, format!("JSON Tree: {error}"));
                return;
            }
        };
        let window = gtk::Window::builder()
            .title("JSON Tree")
            .transient_for(shell.window())
            .modal(false)
            .destroy_with_parent(true)
            .default_width(680)
            .default_height(480)
            .build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_margin_top(10);
        root.set_margin_bottom(10);
        root.set_margin_start(10);
        root.set_margin_end(10);
        let heading = gtk::Label::new(Some(&built));
        heading.set_xalign(0.0);
        heading.set_wrap(true);
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_hexpand(true);
        scrolled.set_vexpand(true);
        scrolled.set_child(Some(&list));
        root.append(&heading);
        root.append(&scrolled);
        window.set_child(Some(&root));
        let preview = Rc::new(JsonTreePreview {
            window,
            heading,
            list,
            model,
            document: tab.id(),
            labels: RefCell::default(),
            buttons: RefCell::default(),
            toggles: RefCell::default(),
        });
        {
            let model = preview.model.borrow();
            populate_json_rows(shell, wiring, &preview, &model);
        }
        preview.window.set_visible(true);
        wiring.json_tree.borrow_mut().replace(preview);
        shell.show_status(
            StatusKind::Info,
            format!("JSON tree opened for {} (read-only)", tab.title()),
        );
    });
}

impl ToolsWiring {
    fn navigate_json_row(
        &self,
        shell: &Rc<Shell>,
        document: DocumentId,
        node: rustpad_tools::json_tree::NodeRef,
    ) {
        let Some(preview) = self.json_tree.borrow().clone() else {
            shell.show_status(StatusKind::Error, "JSON Tree: preview is not open");
            return;
        };
        if preview.document != document {
            shell.show_status(StatusKind::Error, "JSON Tree: document mismatch");
            return;
        }
        let Some(tab) = shell.tabs().tab(document) else {
            shell.show_status(StatusKind::Error, "JSON Tree: document is closed");
            return;
        };
        let engine = tab.engine();
        let current = engine.version();
        enum NavResult {
            Ok(rustpad_tools::json_tree::Navigation, bool),
            Diagnostic(String),
            Error(CommandError),
        }
        let result = {
            let mut model = preview.model.borrow_mut();
            match model.navigate(node, current) {
                Ok(navigation) => NavResult::Ok(navigation, false),
                Err(CommandError::StaleRevision) => {
                    let remembered = model.path(node);
                    let text = engine.text();
                    let snapshot = Snapshot {
                        version: current,
                        text: &text,
                        selection: None,
                    };
                    match model.refresh(&snapshot, None) {
                        Ok(Refresh::Invalid(diagnostic)) => {
                            NavResult::Diagnostic(format!("Invalid JSON: {diagnostic}"))
                        }
                        Ok(_) => match remembered.and_then(|path| model.find(&path)) {
                            Some(fresh) => match model.navigate(fresh, current) {
                                Ok(navigation) => NavResult::Ok(navigation, true),
                                Err(error) => NavResult::Error(error),
                            },
                            None => NavResult::Error(CommandError::StaleRevision),
                        },
                        Err(error) => NavResult::Error(error),
                    }
                }
                Err(CommandError::Diagnostic(diagnostic)) => {
                    NavResult::Diagnostic(diagnostic.to_string())
                }
                Err(other) => NavResult::Error(other),
            }
        };
        match result {
            NavResult::Ok(navigation, refreshed) => {
                if refreshed {
                    let model = preview.model.borrow();
                    preview.heading.set_text(&format!(
                        "JSON tree refreshed: {} value(s) — click a row to select it",
                        model.node_count()
                    ));
                    if let Some(wiring) = shell.tools() {
                        populate_json_rows(shell, &wiring, &preview, &model);
                    }
                }
                match engine.select(navigation.select.clone()) {
                    Ok(()) => {
                        shell.show_status(
                            StatusKind::Info,
                            format!(
                                "Selected JSON node at {}:{}",
                                navigation.location.line, navigation.location.column
                            ),
                        );
                    }
                    Err(error) => {
                        shell.show_status(StatusKind::Error, format!("JSON Tree: {error}"))
                    }
                }
            }
            NavResult::Diagnostic(message) => {
                shell.show_status(StatusKind::Error, format!("JSON Tree: {message}"))
            }
            NavResult::Error(error) => {
                shell.show_status(StatusKind::Error, format!("JSON Tree: {error}"))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tab diff and external-change comparison (shared immutable diff model)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct DiffSource {
    document: DocumentId,
    version: Version,
    label: String,
}

fn install_diff(shell: &Rc<Shell>, wiring: &Rc<ToolsWiring>) {
    on_action(shell, wiring, DIFF_TABS, |shell, wiring| {
        let tabs = shell.tabs().tabs();
        if tabs.len() < 2 {
            shell.show_status(
                StatusKind::Error,
                "Compare Tabs: open at least two tabs to compare",
            );
            return;
        }
        let Some(current) = shell.current() else {
            service_unavailable(shell, "Compare Tabs");
            return;
        };
        let index = tabs
            .iter()
            .position(|tab| tab.id() == current.id())
            .unwrap_or(0);
        let other = tabs[(index + 1) % tabs.len()].clone();
        if !current.has_editor_document() || !other.has_editor_document() {
            shell.refuse_large_view_command("Compare Tabs");
            return;
        }
        let left_version = current.engine().version();
        let right_version = other.engine().version();
        let left = current.engine().text();
        let right = other.engine().text();
        let options = diff::DiffOptions::new()
            .with_max_lines(diff::DEFAULT_MAX_LINES)
            .with_max_cells(diff::DEFAULT_MAX_CELLS);
        let model = diff::diff_with_options(&left, &right, &options);
        let status = model.status_message();
        let heading = format!(
            "{} (left) ↔ {} (right) — read-only",
            current.title(),
            other.title()
        );
        let left_source = DiffSource {
            document: current.id(),
            version: left_version,
            label: current.title(),
        };
        let right_source = DiffSource {
            document: other.id(),
            version: right_version,
            label: other.title(),
        };
        let weak_shell = Rc::downgrade(shell);
        let weak_wiring = Rc::downgrade(wiring);
        let navigate: diff_preview::DiffNavigate = Rc::new(move |side, range| {
            if let (Some(shell), Some(wiring)) = (weak_shell.upgrade(), weak_wiring.upgrade()) {
                let source = match side {
                    diff::DiffSide::Left => &left_source,
                    diff::DiffSide::Right => &right_source,
                };
                wiring.navigate_diff_source(&shell, source, range);
            }
        });
        wiring.show_diff_preview(
            shell,
            "Compare Tabs",
            &heading,
            model,
            (true, true),
            navigate,
        );
        shell.show_status(StatusKind::Info, format!("Compare Tabs: {status}"));
    });
    on_action(shell, wiring, COMPARE_EXTERNAL, |shell, wiring| {
        let Some(tab) = shell.current() else {
            service_unavailable(shell, "Compare with External Change");
            return;
        };
        let conflict = shell.conflict_manager().pending(tab.id()).cloned();
        let Some(conflict) = conflict else {
            shell.show_status(
                StatusKind::Error,
                "Compare with External Change: no pending conflict for this document",
            );
            return;
        };
        let local_version = tab.engine().version();
        let comparison = conflict.compare(tab.engine());
        let status = comparison.diff.status_message();
        let heading = format!(
            "{} — local buffer vs retained external version — read-only",
            comparison.path.display()
        );
        let left_source = DiffSource {
            document: tab.id(),
            version: local_version,
            label: tab.title(),
        };
        let weak_shell = Rc::downgrade(shell);
        let weak_wiring = Rc::downgrade(wiring);
        let navigate: diff_preview::DiffNavigate = Rc::new(move |side, range| {
            if let (Some(shell), Some(wiring)) = (weak_shell.upgrade(), weak_wiring.upgrade()) {
                match side {
                    diff::DiffSide::Left => {
                        wiring.navigate_diff_source(&shell, &left_source, range);
                    }
                    diff::DiffSide::Right => {
                        shell.show_status(
                            StatusKind::Error,
                            "Compare with External Change: the external version has no live source tab"
                                .to_owned(),
                        );
                        shell.focus_editor();
                    }
                }
            }
        });
        wiring.show_diff_preview(
            shell,
            "Compare with External Change",
            &heading,
            comparison.diff,
            (true, false),
            navigate,
        );
        shell.show_status(
            StatusKind::Info,
            format!("Compare with External Change: {status}"),
        );
    });
}

impl ToolsWiring {
    fn navigate_diff_source(
        &self,
        shell: &Rc<Shell>,
        source: &DiffSource,
        range: std::ops::Range<usize>,
    ) {
        let Some(tab) = shell.tabs().tab(source.document) else {
            shell.show_status(
                StatusKind::Error,
                format!("Diff source: {} is closed; no selection made", source.label),
            );
            shell.focus_editor();
            return;
        };
        if tab.engine().version() != source.version {
            shell.show_status(
                StatusKind::Error,
                format!(
                    "Diff source: {} changed since the comparison; refresh the diff",
                    source.label
                ),
            );
            shell.focus_editor();
            return;
        }
        shell.show_tab(&tab);
        shell.focus_editor();

        // Let the notebook finish switching pages and transferring the X11
        // primary selection before selecting text in the incoming buffer.
        let weak_shell = Rc::downgrade(shell);
        let source = source.clone();
        glib::idle_add_local_once(move || {
            let Some(shell) = weak_shell.upgrade() else {
                return;
            };
            let Some(tab) = shell.current().filter(|tab| tab.id() == source.document) else {
                return;
            };
            if tab.engine().version() != source.version {
                shell.show_status(
                    StatusKind::Error,
                    format!(
                        "Diff source: {} changed since the comparison; refresh the diff",
                        source.label
                    ),
                );
                return;
            }
            match tab.engine().select(range) {
                Ok(()) => shell.show_status(
                    StatusKind::Info,
                    format!("Selected source in {}", source.label),
                ),
                Err(error) => shell.show_status(StatusKind::Error, format!("Diff source: {error}")),
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Log filtering (also reachable from Tools > Follow Log)
// ---------------------------------------------------------------------------

fn install_filter_log(shell: &Rc<Shell>, wiring: &Rc<ToolsWiring>) {
    on_action(shell, wiring, FILTER_LOG, |shell, wiring| {
        let Some(tab) = shell.current() else {
            service_unavailable(shell, "Filter Log");
            return;
        };
        if let Some(old) = wiring.filter.borrow_mut().take() {
            old.window.destroy();
        }
        let engine = tab.engine();
        let (text, _version, selection) = focus_snapshot(engine);
        let following = tab.is_following();
        let (source, source_label) = if following {
            let retained = tab
                .follow_mode()
                .map(|mode| mode.retained_text())
                .unwrap_or_else(|| text.clone());
            (
                retained,
                format!("{} (followed log, read-only)", tab.title()),
            )
        } else if let Some(range) = selection {
            let selected = text.get(range).unwrap_or("").to_owned();
            (selected, format!("{} (selection)", tab.title()))
        } else {
            (text.clone(), format!("{} (document snapshot)", tab.title()))
        };
        let window = gtk::Window::builder()
            .title("Filter Log")
            .transient_for(shell.window())
            .modal(false)
            .destroy_with_parent(true)
            .default_width(720)
            .default_height(500)
            .build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_margin_top(10);
        root.set_margin_bottom(10);
        root.set_margin_start(10);
        root.set_margin_end(10);

        let source_label_widget = gtk::Label::new(Some(&source_label));
        source_label_widget.set_xalign(0.0);
        source_label_widget.set_wrap(true);
        root.append(&source_label_widget);

        let include_entry = gtk::Entry::new();
        include_entry.set_placeholder_text(Some("Include pattern (literal or regex)"));
        include_entry.set_hexpand(true);
        let exclude_entry = gtk::Entry::new();
        exclude_entry.set_placeholder_text(Some("Exclude pattern"));
        exclude_entry.set_hexpand(true);
        let regex_check = gtk::CheckButton::with_label("Regular expressions");
        let apply_button = gtk::Button::with_label("Apply Filter");
        let clear_button = gtk::Button::with_label("Clear Filter");
        let controls = gtk::Box::new(gtk::Orientation::Vertical, 4);
        controls.append(&include_entry);
        controls.append(&exclude_entry);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.append(&regex_check);
        row.append(&apply_button);
        row.append(&clear_button);
        controls.append(&row);
        root.append(&controls);

        let status_label = gtk::Label::new(Some("Preview only — the source document is unchanged"));
        status_label.set_xalign(0.0);
        status_label.set_wrap(true);
        root.append(&status_label);

        let preview_view = gtk::TextView::new();
        preview_view.set_editable(false);
        preview_view.set_cursor_visible(false);
        preview_view.set_monospace(true);
        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_hexpand(true);
        scrolled.set_vexpand(true);
        scrolled.set_child(Some(&preview_view));
        root.append(&scrolled);
        window.set_child(Some(&root));

        let highlight_tag = gtk::TextTag::new(Some(FILTER_HIGHLIGHT_TAG));
        let match_colour =
            gtk::gdk::RGBA::parse("rgba(255, 213, 79, 0.55)").expect("valid filter match colour");
        highlight_tag.set_background_rgba(Some(&match_colour));
        let _ = preview_view.buffer().tag_table().add(&highlight_tag);

        let unfiltered = FilteredLog::unfiltered(&source);
        preview_view.buffer().set_text(&unfiltered.numbered_text());
        let preview = Rc::new(LogFilterPreview {
            window,
            source_label: source_label_widget,
            include_entry,
            exclude_entry,
            regex_check,
            apply_button,
            clear_button,
            status_label,
            preview_view,
            highlight_tag,
            source: RefCell::new(source),
            filtered: RefCell::new(unfiltered),
            follow_source: Cell::new(following),
            document: tab.id(),
            shell: Rc::downgrade(shell),
        });
        let weak = Rc::downgrade(&preview);
        preview.apply_button.connect_clicked(move |_| {
            if let Some(preview) = weak.upgrade() {
                preview.apply_current();
            }
        });
        let weak = Rc::downgrade(&preview);
        preview.clear_button.connect_clicked(move |_| {
            if let Some(preview) = weak.upgrade() {
                preview.clear_current();
            }
        });
        preview.window.set_visible(true);
        wiring.filter.borrow_mut().replace(preview);
        shell.show_status(
            StatusKind::Info,
            format!("Filter Log preview opened for {} (read-only)", tab.title()),
        );
    });
}

// ---------------------------------------------------------------------------
// Parameterized menu entries and Follow Log entry point
// ---------------------------------------------------------------------------

fn menu_has_action(model: &gio::MenuModel, action: &str) -> bool {
    for index in 0..model.n_items() {
        if model
            .item_attribute_value(index, "action", None)
            .and_then(|value| value.str().map(str::to_owned))
            .is_some_and(|found| found == action)
        {
            return true;
        }
        for link in ["submenu", "section"] {
            if model
                .item_link(index, link)
                .is_some_and(|child| menu_has_action(&child, action))
            {
                return true;
            }
        }
    }
    false
}

fn install_menu_options(shell: &Rc<Shell>) {
    let Some(tools_menu) = super::session::slot_menu(shell, crate::shell::MenuSlot::Tools) else {
        return;
    };
    // Add Filter Log… to Tools > Follow Log so filtering is reachable while
    // log following is active, in addition to the top-level Tools entry.
    for index in 0..tools_menu.n_items() {
        let label = tools_menu
            .item_attribute_value(index, "label", None)
            .and_then(|value| value.str().map(str::to_owned))
            .unwrap_or_default();
        if label.replace('_', "") != "Follow Log" {
            continue;
        }
        let Some(submenu) = tools_menu
            .item_link(index, "submenu")
            .and_then(|link| link.downcast::<gio::Menu>().ok())
        else {
            continue;
        };
        let action = format!("win.{FILTER_LOG}");
        if !menu_has_action(submenu.upcast_ref(), &action) {
            submenu.append(Some("Filter Log…"), Some(action.as_str()));
        }
    }
    if !menu_has_action(tools_menu.upcast_ref(), &format!("win.{URL_ENCODE}")) {
        let options = gio::Menu::new();
        for (label, detailed) in [
            ("URL Encode (URI Component)", "win.url-encode::component"),
            ("URL Encode (Form)", "win.url-encode::form"),
            ("URL Decode (URI Component)", "win.url-decode::component"),
            ("URL Decode (Form)", "win.url-decode::form"),
            (
                "Checksum Editor Text (SHA-256)",
                "win.checksum::text-sha256",
            ),
            ("Checksum Editor Text (CRC-32)", "win.checksum::text-crc32"),
            (
                "Checksum Raw File Bytes (SHA-256)",
                "win.checksum::file-sha256",
            ),
            (
                "Checksum Raw File Bytes (CRC-32)",
                "win.checksum::file-crc32",
            ),
            (
                "Timestamp Epoch Seconds to UTC",
                "win.timestamp-convert::epoch-seconds-utc",
            ),
            (
                "Timestamp Epoch Milliseconds to UTC",
                "win.timestamp-convert::epoch-milliseconds-utc",
            ),
            (
                "Timestamp to Epoch (UTC)",
                "win.timestamp-convert::timestamp-auto-utc",
            ),
            (
                "Timestamp Epoch Seconds to +03:00",
                "win.timestamp-convert('epoch:seconds:+03:00')",
            ),
            (
                "Timestamp to Epoch (-05:30)",
                "win.timestamp-convert('timestamp:auto:-05:30')",
            ),
            ("Insert UUID Batch (5)", "win.uuid-batch::insert-5"),
            ("Copy UUID Batch (5)", "win.uuid-batch::copy-5"),
        ] {
            options.append(Some(label), Some(detailed));
        }
        let section = gio::Menu::new();
        section.append_submenu(Some("Tool _Options"), &options);
        tools_menu.append_section(None, &section);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t078_uuid_batch_targets_and_url_modes_parse() {
        let (copy, options) = parse_uuid_batch_target("copy:3:braced-upper:comma-space").unwrap();
        assert!(copy);
        assert_eq!(options.count, 3);
        assert_eq!(options.format, UuidFormat::BracedUpper);
        assert_eq!(options.separator, UuidSeparator::CommaSpace);
        assert!(options.copy_only);
        let (copy, options) = parse_uuid_batch_target("insert-5").unwrap();
        assert!(!copy);
        assert_eq!(options.count, 5);
        assert_eq!(options.format, UuidFormat::Hyphenated);
        assert_eq!(options.separator, UuidSeparator::Newline);
        assert!(parse_uuid_batch_target("").is_err());
        assert!(parse_uuid_batch_target("insert:0").is_ok());
        assert!(parse_uuid_batch_target("bogus:2").is_err());

        assert_eq!(url_mode_from_target("component"), Some(UrlMode::Component));
        assert_eq!(url_mode_from_target("FORM"), Some(UrlMode::Form));
        assert_eq!(url_mode_from_target("other"), None);
    }

    #[test]
    fn t078_checksum_and_timestamp_targets_parse() {
        assert_eq!(
            checksum_target("text-sha256"),
            Some((checksum::ChecksumAlgorithm::Sha256, false))
        );
        assert_eq!(
            checksum_target("file:crc32"),
            Some((checksum::ChecksumAlgorithm::Crc32, true))
        );
        assert_eq!(checksum_target("nope"), None);
        assert_eq!(
            timestamp_operation_from_target("epoch-seconds-utc"),
            Some(TimestampOperation::EpochToTimestamp {
                unit: Some(EpochUnit::Seconds),
                zone: Zone::Utc,
            })
        );
        assert_eq!(
            timestamp_operation_from_target("timestamp-auto-utc"),
            Some(TimestampOperation::TimestampToEpoch {
                unit: None,
                assume: Some(Zone::Utc),
            })
        );
        assert_eq!(
            timestamp_operation_from_target("epoch:seconds:+03:00"),
            Some(TimestampOperation::EpochToTimestamp {
                unit: Some(EpochUnit::Seconds),
                zone: Zone::Fixed(UtcOffset::parse("+03:00").unwrap()),
            })
        );
        assert_eq!(
            timestamp_operation_from_target("epoch-milliseconds-fixed:-05:30"),
            Some(TimestampOperation::EpochToTimestamp {
                unit: Some(EpochUnit::Milliseconds),
                zone: Zone::Fixed(UtcOffset::parse("-05:30").unwrap()),
            })
        );
        assert_eq!(
            timestamp_operation_from_target("timestamp:auto:+03:00"),
            Some(TimestampOperation::TimestampToEpoch {
                unit: None,
                assume: Some(Zone::Fixed(UtcOffset::parse("+03:00").unwrap())),
            })
        );
        assert!(timestamp_operation_from_target("epoch:seconds:+25:00").is_none());
        assert_eq!(timestamp_operation_from_target("bad"), None);
    }

    /// Regression (T091 fix-33): raw-file checksums run through the bounded
    /// shared scheduler with a JobsUi activity/progress entry, repeated
    /// invocations supersede old work, and the shared Cancel stops the worker.
    #[test]
    fn t091_checksum_raw_file_uses_scheduler_activity_and_shared_cancel() {
        crate::ports::gtk_thread::run(|| {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t091-checksum-{}-{stamp}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let big = dir.join("big.bin");
            let bytes = vec![0x5Au8; 4 * 1024 * 1024];
            std::fs::write(&big, &bytes).unwrap();
            let small = dir.join("small.txt");
            std::fs::write(&small, b"abc\n").unwrap();

            let window = gtk::Window::new();
            let shell = Shell::new(&window);
            crate::wiring::core::install_wiring(&shell);
            shell.present();
            let context = gtk::glib::MainContext::default();
            for _ in 0..5 {
                while context.iteration(false) {}
                std::thread::sleep(Duration::from_millis(5));
            }
            let tab = shell.open_path(&big).unwrap();
            assert_eq!(tab.path().as_deref(), Some(big.as_path()));
            let performance = shell.performance().expect("performance wiring");
            let before = performance.scheduler().stats().submitted;
            assert!(shell.registry().dispatch(CHECKSUM_FILE_SHA256));
            assert_eq!(performance.scheduler().stats().submitted, before + 1);
            assert!(
                performance.jobs_ui().is_active(),
                "raw file checksum must appear in JobsUi"
            );
            assert!(performance.jobs_ui().cancel_button().is_sensitive());
            assert!(
                performance
                    .jobs_ui()
                    .status_text()
                    .contains("SHA-256 of Raw File Bytes"),
                "{}",
                performance.jobs_ui().status_text()
            );

            for _ in 0..4 {
                assert!(shell.registry().dispatch(CHECKSUM_FILE_SHA256));
            }
            let stats = performance.scheduler().stats();
            assert!(stats.running <= performance.policy().job_budget.max_workers);
            assert!(stats.pending <= performance.policy().job_budget.max_pending_jobs);

            performance.jobs_ui().cancel_button().emit_clicked();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                while context.iteration(false) {}
                let stats = performance.scheduler().stats();
                if stats.running == 0 && stats.pending == 0 && !performance.jobs_ui().is_active() {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "checksum worker did not stop after shared Cancel: {stats:?}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }

            // Cancel also suppresses a result that is buffered but still
            // awaiting delivery to GTK. Let the worker complete without
            // draining the main context before clicking the active button.
            let small_tab = shell.open_path(&small).unwrap();
            assert_eq!(small_tab.path().as_deref(), Some(small.as_path()));
            let before = performance.scheduler().stats().completed;
            assert!(shell.registry().dispatch(CHECKSUM_FILE_SHA256));
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while performance.scheduler().stats().completed == before {
                assert!(
                    std::time::Instant::now() < deadline,
                    "worker did not produce its result"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(performance.jobs_ui().cancel_button().is_sensitive());
            performance.jobs_ui().cancel_button().emit_clicked();
            for _ in 0..5 {
                while context.iteration(false) {}
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(shell.tools().unwrap().output_text().is_none());

            // A new small raw-file checksum completes and copies its digest.
            assert!(shell.registry().dispatch(CHECKSUM_FILE_SHA256));
            let expected = checksum::sha256_hex(b"abc\n");
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                if shell
                    .tools()
                    .unwrap()
                    .output_text()
                    .is_some_and(|body| body.contains(&expected))
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "small checksum timed out"
                );
                while context.iteration(false) {}
                std::thread::sleep(Duration::from_millis(5));
            }
            window.destroy();
            drop(shell);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}
