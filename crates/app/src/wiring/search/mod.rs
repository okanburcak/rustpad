//! T049 – connects the search interface to the shell.
//!
//! * The Find dialog (T040) and the results panel (T041) are hosted in the
//!   shell's panel slot. The dialog's injectable `SearchService` is
//!   [`SearchWiring::handle`]; the panel's `ResultActivator` reveals results
//!   in the real tabs.
//! * Commands (registered in `shell::registry`): `find` (Ctrl+F),
//!   `find-next` (F3), `find-previous` (Shift+F3), `replace` (Ctrl+H) and
//!   `find-in-files` (Ctrl+Shift+F).
//! * Selection scope is held by two `GtkTextMark`s (left-gravity start,
//!   right-gravity end) created when the dialog opens, so the scope follows
//!   edits made by Replace and Replace All. Reopening the dialog while the
//!   selection is the match the search selected keeps the existing scope.
//! * Document operations run synchronously on snapshots of the live engine
//!   (see [`service`]). Open-tab searches, folder searches and folder
//!   replacement previews run on worker threads; results come back over a
//!   channel drained on the GTK thread. Every async run carries a generation
//!   number and a panel `RunId`, so a cancelled or superseded run can never
//!   publish into a newer panel or dialog state.
//! * Folder Replace All builds a read-only `ReplacePreview` off the GTK
//!   thread, asks for explicit per-file confirmation, rechecks open buffers,
//!   then hands that same preview (paths and fingerprints) to the real T048
//!   writer by default (or to an injected [`FolderWriter`] in tests). The
//!   default writer uses the preview's root/file identities and the live
//!   clean/dirty tab revisions, keeps backups in a private persistent state
//!   directory, and reports that location. Editor tabs are insensitive during
//!   the write.
//! * Open-tab Replace All builds the T044 per-tab replacement preview and asks
//!   for per-tab confirmation before applying; cancelling touches no buffer,
//!   unselected tabs stay untouched, and each edited tab is one undo step.
//! * Escape in the dialog (and every completed jump) returns keyboard focus
//!   to the tab and selection of the last match.

mod real_writer;
mod service;
mod writer;

#[cfg(test)]
mod tests;

pub use real_writer::default_backup_root;
pub use service::{
    combined_edit, current_range, document_hit, find_all_hits, find_step, replace_all_step,
    replace_in_open_tabs, replace_one_step, search_error, OpenTabsReplace, Step,
};
#[cfg(test)]
pub use writer::BackupWriter;
pub use writer::{FileWriteReport, FileWriteStatus, FolderWriter};

use rustpad_editor::search_marks::{LiveSearchMarks, SearchMarkAction, SearchMarkOutcome};

use std::cell::{Cell, RefCell};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use rustpad_contracts::{byte_to_char, char_to_byte, CommandError, DocumentId, Edit, Version};
use rustpad_search::in_files::{search_folder, InFilesRequest, SearchEvent};
use rustpad_search::literal::Direction;
use rustpad_search::open_tabs::{
    apply_approved, preview_replacements, search_open_tabs, search_open_tabs_batched,
    ReplacementPreview, TabApplyReport, TabApplyStatus, TabApproval, TabReplacementPlan,
    TabSnapshot, TabTransactions, DEFAULT_BATCH_SIZE,
};
use rustpad_search::replace_document::ReplaceScope;
use rustpad_search::walk::{self, WalkOptions};
use rustpad_search::{Cancellation, SearchError, SearchHit, SearchQuery, SearchScope};
use rustpad_storage::codec::Encoding as CodecEncoding;
use rustpad_storage::files::{is_read_only, regular_file_stamp};
use rustpad_storage::watch::FileVersion;

use crate::find_dialog::{
    Field, FindAction, FindContext, FindDialog, FindOutcome, FindRequest, ScopeKind, SearchService,
    StatusKind as DialogStatus,
};
use crate::jobs::{JobError, JobSpec};
use crate::ports::{EditorEngine, StatusKind};
use crate::replace_preview::{
    build_preview, OpenBuffer, PreviewFile, PreviewRequest, ReplacePreview,
};
use crate::results::{self, LiveTarget, ResultActivator, ResultsPanel, RunId, RunState, MAX_BATCH};
use crate::shell::{Shell, Tab};

/// Action names (without `win.`).
pub const FIND: &str = "find";
pub const FIND_NEXT: &str = "find-next";
pub const FIND_PREVIOUS: &str = "find-previous";
pub const REPLACE: &str = "replace";
pub const FIND_IN_FILES: &str = "find-in-files";
pub const SEARCH_MARK_ALL: &str = "search-mark-all";
pub const SEARCH_BOOKMARK_LINES: &str = "search-bookmark-lines";
pub const SEARCH_CLEAR_MARKS: &str = "search-clear-marks";

/// How the dialog is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// Ctrl+F: focus the query, document or selection scope.
    Find,
    /// Ctrl+H: focus the replacement, document or selection scope.
    Replace,
    /// Ctrl+Shift+F: folder scope, defaulting to the document's folder.
    Files,
}

/// The match (or selection) focus returns to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastMatch {
    pub document: DocumentId,
    pub version: Version,
    pub range: Range<usize>,
}

/// Selection scope that follows edits.
struct ScopeMarks {
    document: DocumentId,
    buffer: gtk::TextBuffer,
    start: gtk::TextMark,
    end: gtk::TextMark,
}

impl ScopeMarks {
    fn new(tab: &Tab, text: &str, range: Range<usize>) -> Option<Self> {
        let start = i32::try_from(byte_to_char(text, range.start)?).ok()?;
        let end = i32::try_from(byte_to_char(text, range.end)?).ok()?;
        let buffer: gtk::TextBuffer = tab.engine().buffer().clone().upcast();
        let start = buffer.create_mark(None, &buffer.iter_at_offset(start), true);
        let end = buffer.create_mark(None, &buffer.iter_at_offset(end), false);
        Some(Self {
            document: tab.id(),
            buffer,
            start,
            end,
        })
    }

    /// Current byte range in `text` (the live text of the same buffer).
    fn range(&self, text: &str) -> Option<Range<usize>> {
        let start = self.buffer.iter_at_mark(&self.start).offset();
        let end = self.buffer.iter_at_mark(&self.end).offset();
        let start = char_to_byte(text, usize::try_from(start).ok()?)?;
        let end = char_to_byte(text, usize::try_from(end).ok()?)?;
        (start < end).then_some(start..end)
    }
}

impl Drop for ScopeMarks {
    fn drop(&mut self) {
        for mark in [&self.start, &self.end] {
            if !mark.is_deleted() {
                self.buffer.delete_mark(mark);
            }
        }
    }
}

const QUEUED_SEARCH_MESSAGES: usize = 8;

pub(super) fn deliver_search_message<T>(
    sender: &mpsc::SyncSender<T>,
    cancel: &Cancellation,
    mut message: T,
) {
    while !cancel.is_cancelled() {
        match sender.try_send(message) {
            Ok(()) | Err(mpsc::TrySendError::Disconnected(_)) => return,
            Err(mpsc::TrySendError::Full(pending)) => {
                message = pending;
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

enum WorkerMsg {
    Hits(Vec<SearchHit>),
    Progress {
        searched: usize,
        total: Option<usize>,
    },
    Skipped,
    Finished(Result<usize, SearchError>),
}

/// The per-file confirmation shown before a folder write.
pub struct FolderConfirmation {
    request: u64,
    window: gtk::Window,
    preview: RefCell<ReplacePreview>,
    checks: Vec<(PathBuf, gtk::CheckButton)>,
    summary: gtk::Label,
    confirm: gtk::Button,
    cancel: gtk::Button,
}

impl FolderConfirmation {
    fn build(
        wiring: &Rc<SearchWiring>,
        shell: &Shell,
        request: u64,
        preview: ReplacePreview,
    ) -> Rc<Self> {
        let window = gtk::Window::builder()
            .title("Replace in Files")
            .transient_for(shell.window())
            .modal(true)
            .destroy_with_parent(true)
            .default_width(720)
            .default_height(480)
            .build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_margin_top(12);
        root.set_margin_bottom(12);
        root.set_margin_start(12);
        root.set_margin_end(12);
        let backup_root = wiring.backup_root();
        let heading = gtk::Label::new(Some(&format!(
            "Replace “{}” with “{}” in the selected files. A verified backup of every changed file is kept in {}.",
            preview.query().text,
            preview.replacement(),
            backup_root.display()
        )));
        heading.set_wrap(true);
        heading.set_xalign(0.0);
        root.append(&heading);

        let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let mut checks = Vec::new();
        for file in preview.files() {
            let count = file.replacement_count();
            let check = gtk::CheckButton::with_label(&format!(
                "{} — {count} replacement{}",
                file.label(),
                if count == 1 { "" } else { "s" }
            ));
            check.set_active(file.is_selected());
            check.set_tooltip_text(Some(&file.path().display().to_string()));
            list.append(&check);
            let hunks = gtk::Label::new(Some(&hunk_text(file)));
            hunks.set_xalign(0.0);
            hunks.set_margin_start(28);
            hunks.add_css_class("monospace");
            hunks.add_css_class("dim-label");
            list.append(&hunks);
            checks.push((file.path().to_path_buf(), check));
        }
        for excluded in preview.excluded() {
            let label = gtk::Label::new(Some(&format!(
                "Not changed: {} — {}",
                excluded.path.display(),
                excluded.reason
            )));
            label.set_xalign(0.0);
            label.set_wrap(true);
            label.add_css_class("dim-label");
            list.append(&label);
        }
        let scroller = gtk::ScrolledWindow::new();
        scroller.set_vexpand(true);
        scroller.set_child(Some(&list));
        root.append(&scroller);

        let summary = gtk::Label::new(None);
        summary.set_xalign(0.0);
        root.append(&summary);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_mnemonic("_Cancel");
        let confirm = gtk::Button::with_mnemonic("_Replace");
        confirm.add_css_class("destructive-action");
        buttons.append(&cancel);
        buttons.append(&confirm);
        root.append(&buttons);
        window.set_child(Some(&root));

        let confirmation = Rc::new(Self {
            request,
            window,
            preview: RefCell::new(preview),
            checks,
            summary,
            confirm,
            cancel,
        });
        for (_, check) in &confirmation.checks {
            let weak = Rc::downgrade(&confirmation);
            check.connect_toggled(move |_| {
                if let Some(confirmation) = weak.upgrade() {
                    confirmation.sync();
                }
            });
        }
        let weak = Rc::downgrade(wiring);
        confirmation.cancel.connect_clicked(move |_| {
            if let Some(wiring) = weak.upgrade() {
                wiring.finish_confirmation(false);
            }
        });
        let weak = Rc::downgrade(wiring);
        confirmation.confirm.connect_clicked(move |_| {
            if let Some(wiring) = weak.upgrade() {
                wiring.finish_confirmation(true);
            }
        });
        let weak = Rc::downgrade(wiring);
        confirmation.window.connect_close_request(move |_| {
            if let Some(wiring) = weak.upgrade() {
                wiring.finish_confirmation(false);
            }
            // `finish_confirmation` hides and destroys the window itself.
            glib::Propagation::Stop
        });
        confirmation.sync();
        confirmation
    }

    /// Copy the check boxes into the preview selection and update totals.
    fn sync(&self) {
        let mut preview = self.preview.borrow_mut();
        for (path, check) in &self.checks {
            preview.set_selected(path, check.is_active());
        }
        let totals = preview.totals();
        self.summary.set_text(&format!(
            "{} replacements in {} of {} files",
            totals.replacements,
            totals.files,
            preview.files().len()
        ));
        self.confirm.set_sensitive(totals.files > 0);
    }

    /// Full paths offered for replacement, in preview order.
    pub fn paths(&self) -> Vec<PathBuf> {
        self.checks.iter().map(|(path, _)| path.clone()).collect()
    }

    pub fn check(&self, path: &Path) -> Option<&gtk::CheckButton> {
        self.checks
            .iter()
            .find(|(candidate, _)| candidate == path)
            .map(|(_, check)| check)
    }

    pub fn preview(&self) -> ReplacePreview {
        self.preview.borrow().clone()
    }

    pub fn window(&self) -> &gtk::Window {
        &self.window
    }

    pub fn confirm_button(&self) -> &gtk::Button {
        &self.confirm
    }

    pub fn cancel_button(&self) -> &gtk::Button {
        &self.cancel
    }
}

/// Per-tab review of an open-tab Replace All (T044 model, T051 shell hook-up).
///
/// Every row is keyed by the snapshot document id; labels and paths are for
/// display only. The user can deselect whole tabs, and only checked tabs are
/// passed to [`rustpad_search::open_tabs::apply_approved`].
pub struct OpenTabsConfirmation {
    request: u64,
    window: gtk::Window,
    preview: ReplacementPreview,
    checks: Vec<(DocumentId, gtk::CheckButton)>,
    summary: gtk::Label,
    confirm: gtk::Button,
    cancel: gtk::Button,
}

impl OpenTabsConfirmation {
    fn build(
        wiring: &Rc<SearchWiring>,
        shell: &Shell,
        request: u64,
        preview: ReplacementPreview,
    ) -> Rc<Self> {
        let window = gtk::Window::builder()
            .title("Replace in Open Tabs")
            .transient_for(shell.window())
            .modal(true)
            .destroy_with_parent(true)
            .default_width(720)
            .default_height(480)
            .build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_margin_top(12);
        root.set_margin_bottom(12);
        root.set_margin_start(12);
        root.set_margin_end(12);
        let heading = gtk::Label::new(Some(&format!(
            "Replace “{}” with “{}” in the selected tabs. Each tab is one undo step.",
            preview.query().text,
            preview.replacement()
        )));
        heading.set_wrap(true);
        heading.set_xalign(0.0);
        root.append(&heading);

        let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let mut checks = Vec::new();
        for plan in &preview.tabs {
            let count = plan.edits.len();
            let label = if plan.snapshot.label.is_empty() {
                format!("Untitled ({})", plan.version().document.0)
            } else {
                plan.snapshot.label.clone()
            };
            let check = gtk::CheckButton::with_label(&format!(
                "{} — {count} replacement{}",
                label,
                if count == 1 { "" } else { "s" }
            ));
            check.set_active(true);
            match &plan.snapshot.path {
                Some(path) => check.set_tooltip_text(Some(&path.display().to_string())),
                None => check.set_tooltip_text(Some(&format!(
                    "Open document {}",
                    plan.version().document.0
                ))),
            }
            list.append(&check);
            let details = gtk::Label::new(Some(&tab_preview_text(plan)));
            details.set_xalign(0.0);
            details.set_margin_start(28);
            details.add_css_class("monospace");
            details.add_css_class("dim-label");
            list.append(&details);
            checks.push((plan.version().document, check));
        }
        let scroller = gtk::ScrolledWindow::new();
        scroller.set_vexpand(true);
        scroller.set_child(Some(&list));
        root.append(&scroller);

        let summary = gtk::Label::new(None);
        summary.set_xalign(0.0);
        root.append(&summary);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_mnemonic("_Cancel");
        let confirm = gtk::Button::with_mnemonic("_Replace");
        confirm.add_css_class("destructive-action");
        buttons.append(&cancel);
        buttons.append(&confirm);
        root.append(&buttons);
        window.set_child(Some(&root));

        let confirmation = Rc::new(Self {
            request,
            window,
            preview,
            checks,
            summary,
            confirm,
            cancel,
        });
        for (_, check) in &confirmation.checks {
            let weak = Rc::downgrade(&confirmation);
            check.connect_toggled(move |_| {
                if let Some(confirmation) = weak.upgrade() {
                    confirmation.sync();
                }
            });
        }
        let weak = Rc::downgrade(wiring);
        confirmation.cancel.connect_clicked(move |_| {
            if let Some(wiring) = weak.upgrade() {
                wiring.finish_tabs_confirmation(false);
            }
        });
        let weak = Rc::downgrade(wiring);
        confirmation.confirm.connect_clicked(move |_| {
            if let Some(wiring) = weak.upgrade() {
                wiring.finish_tabs_confirmation(true);
            }
        });
        let weak = Rc::downgrade(wiring);
        confirmation.window.connect_close_request(move |_| {
            if let Some(wiring) = weak.upgrade() {
                wiring.finish_tabs_confirmation(false);
            }
            glib::Propagation::Stop
        });
        confirmation.sync();
        confirmation
    }

    fn is_selected(&self, document: DocumentId) -> bool {
        self.checks
            .iter()
            .any(|entry| entry.0 == document && entry.1.is_active())
    }

    fn sync(&self) {
        let total = self.preview.tabs.len();
        let mut selected = 0usize;
        let mut replacements = 0usize;
        for plan in &self.preview.tabs {
            if self.is_selected(plan.version().document) {
                selected += 1;
                replacements += plan.edits.len();
            }
        }
        self.summary.set_text(&format!(
            "{replacements} replacements in {selected} of {total} tabs"
        ));
        self.confirm.set_sensitive(selected > 0);
    }

    pub fn preview(&self) -> &ReplacementPreview {
        &self.preview
    }

    /// Documents whose tab checkbox is currently checked, in preview order.
    pub fn selected_documents(&self) -> Vec<DocumentId> {
        self.checks
            .iter()
            .filter(|entry| entry.1.is_active())
            .map(|entry| entry.0)
            .collect()
    }

    /// The checkbox for one tab, identified by its document id.
    pub fn checkbox(&self, document: DocumentId) -> Option<&gtk::CheckButton> {
        self.checks
            .iter()
            .find(|entry| entry.0 == document)
            .map(|entry| &entry.1)
    }

    /// Alias matching the folder confirmation naming.
    pub fn check(&self, document: DocumentId) -> Option<&gtk::CheckButton> {
        self.checkbox(document)
    }

    pub fn window(&self) -> &gtk::Window {
        &self.window
    }

    pub fn confirm_button(&self) -> &gtk::Button {
        &self.confirm
    }

    pub fn cancel_button(&self) -> &gtk::Button {
        &self.cancel
    }
}

/// A bounded preview of the planned edits in one tab.
fn tab_preview_text(plan: &TabReplacementPlan) -> String {
    const SHOWN: usize = 3;
    fn bounded(text: &str) -> String {
        let mut out: String = text.chars().take(120).collect();
        if text.chars().count() > 120 {
            out.push('…');
        }
        out
    }
    let mut parts: Vec<String> = plan
        .edits
        .iter()
        .take(SHOWN)
        .map(|edit| {
            format!(
                "{:>5}: - {}\n       + {}",
                edit.line,
                bounded(&edit.original),
                bounded(&edit.replacement)
            )
        })
        .collect();
    if plan.edits.len() > SHOWN {
        parts.push(format!("       … {} more", plan.edits.len() - SHOWN));
    }
    parts.join("\n")
}

/// A bounded before/after summary of a file's hunks.
fn hunk_text(file: &PreviewFile) -> String {
    const SHOWN: usize = 3;
    fn line(text: &str) -> String {
        let first = text.lines().next().unwrap_or("");
        let mut out: String = first.chars().take(100).collect();
        if first.chars().count() > 100 || text.lines().nth(1).is_some() {
            out.push('…');
        }
        out
    }
    let mut parts: Vec<String> = file
        .hunks()
        .iter()
        .take(SHOWN)
        .map(|hunk| {
            format!(
                "{:>5}: - {}\n       + {}",
                hunk.first_line,
                line(&hunk.before),
                line(&hunk.after)
            )
        })
        .collect();
    if file.hunks().len() > SHOWN {
        parts.push(format!("       … {} more", file.hunks().len() - SHOWN));
    }
    parts.join("\n")
}

/// Bridge from the results panel to the real tabs.
struct ShellActivator {
    shell: Weak<Shell>,
    last: Rc<RefCell<Option<LastMatch>>>,
    generation: Rc<Cell<u64>>,
}

impl ShellActivator {
    fn result_tab(&self, path: &Path) -> Result<(Rc<Shell>, Rc<Tab>), String> {
        let shell = self
            .shell
            .upgrade()
            .ok_or_else(|| "the window was closed".to_owned())?;
        let identity = canonical(path);
        let tab = shell.tabs().tabs().into_iter().find(|tab| {
            shell
                .open_or_pending_path(tab)
                .is_some_and(|open| canonical(&open) == identity)
        });
        let tab = match tab {
            Some(tab) => tab,
            None => {
                let encoding = shell
                    .recents()
                    .and_then(|recents| recents.encoding_for(path));
                shell.open_path_routed(path, encoding)?
            }
        };
        Ok((shell, tab))
    }
}

fn result_target(tab: &Tab) -> LiveTarget {
    LiveTarget {
        version: tab.engine().version(),
        text: tab.engine().text(),
    }
}

fn reveal_result(shell: &Shell, tab: &Tab, range: Range<usize>, last: &RefCell<Option<LastMatch>>) {
    shell.show_tab(tab);
    if tab.engine().select(range.clone()).is_ok() {
        scroll_to_cursor(tab);
        *last.borrow_mut() = Some(LastMatch {
            document: tab.id(),
            version: tab.engine().version(),
            range,
        });
    }
    shell.focus_editor();
}

impl ResultActivator for ShellActivator {
    fn document(&self, id: DocumentId) -> Option<LiveTarget> {
        let tab = self.shell.upgrade()?.tabs().tab(id)?;
        Some(result_target(&tab))
    }

    fn begin_activation(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
    }

    fn open_file(&self, path: &Path) -> Result<LiveTarget, String> {
        let (shell, tab) = self.result_tab(path)?;
        if shell.is_open_pending(&tab) {
            return Err("the result file is still opening".to_owned());
        }
        Ok(result_target(&tab))
    }

    fn open_file_for_hit(
        &self,
        path: &Path,
        row: results::RowId,
        hit: &SearchHit,
    ) -> Result<Option<LiveTarget>, String> {
        let (shell, tab) = self.result_tab(path)?;
        if tab.is_large_view() {
            return Err("the file opened in the read-only viewer; use its search".to_owned());
        }
        if !shell.is_open_pending(&tab) {
            return Ok(Some(result_target(&tab)));
        }
        shell.show_tab(&tab);
        let hit = hit.clone();
        let last = self.last.clone();
        let generation = self.generation.clone();
        let requested = generation.get();
        let performance = shell
            .performance()
            .ok_or_else(|| "the open was cancelled".to_owned())?;
        let registered = performance.when_opened(tab.id(), move |shell, tab| {
            if generation.get() != requested
                || !shell
                    .current()
                    .is_some_and(|active| active.id() == tab.id())
            {
                return;
            }
            let Some(search) = shell.search() else {
                return;
            };
            let panel = search.panel();
            if !panel.with_model(|model| model.row(row).is_some()) {
                return;
            }
            let result = if tab.is_large_view() {
                Err(results::StaleReason::Unavailable(
                    "the file opened in the read-only viewer; use its search".to_owned(),
                ))
            } else {
                let live = result_target(tab);
                results::verify(&hit, &live).map(|()| {
                    let range = hit.range.clone();
                    reveal_result(shell, tab, range.clone(), &last);
                    results::Activated {
                        row,
                        version: live.version,
                        range,
                    }
                })
            }
            .map_err(|reason| results::ActivationError::Stale { row, reason });
            panel.finish_activation(row, &result);
        });
        if !registered {
            return Err("the open was cancelled".to_owned());
        }
        Ok(None)
    }

    fn reveal(&self, version: Version, range: Range<usize>) {
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        let Some(tab) = shell.tabs().tab(version.document) else {
            return;
        };
        if tab.engine().version() == version {
            reveal_result(&shell, &tab, range, &self.last);
        }
    }
}

/// Live tabs for open-tab Replace All.
struct LiveTabs(Weak<Shell>);

impl TabTransactions for LiveTabs {
    fn live_version(&self, document: DocumentId) -> Option<Version> {
        let tab = self.0.upgrade()?.tabs().tab(document)?;
        Some(tab.engine().version())
    }

    fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError> {
        let shell = self.0.upgrade().ok_or(CommandError::WrongDocument)?;
        let tab = shell
            .tabs()
            .tab(expected.document)
            .ok_or(CommandError::WrongDocument)?;
        if tab.is_read_only() {
            return Err(CommandError::WrongDocument);
        }
        tab.engine().replace(expected, edit)
    }
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Every open tab showing `path`, compared by canonical path.
pub(super) fn tabs_for_path(shell: &Shell, path: &Path) -> Vec<Rc<Tab>> {
    let key = canonical(path);
    shell
        .tabs()
        .tabs()
        .into_iter()
        .filter(|tab| tab.path().is_some_and(|own| canonical(&own) == key))
        .collect()
}

fn scroll_to_cursor(tab: &Tab) {
    let buffer = tab.engine().buffer();
    tab.engine()
        .view()
        .scroll_to_mark(&buffer.get_insert(), 0.1, false, 0.0, 0.0);
}

fn tab_snapshots(shell: &Shell) -> Vec<TabSnapshot> {
    shell
        .tabs()
        .tabs()
        .iter()
        .filter(|tab| !tab.is_read_only())
        .map(|tab| {
            TabSnapshot::new(
                tab.engine().version(),
                tab.path(),
                tab.title(),
                tab.is_dirty(),
                tab.engine().text(),
            )
        })
        .collect()
}

fn open_buffers(shell: &Shell) -> Vec<OpenBuffer> {
    shell
        .tabs()
        .tabs()
        .iter()
        .filter_map(|tab| {
            Some(OpenBuffer {
                path: tab.path()?,
                version: tab.engine().version(),
                dirty: tab.is_dirty(),
                text: tab.engine().text(),
                encoding: tab.document_encoding().decoded_as(),
            })
        })
        .collect()
}

pub struct SearchWiring {
    shell: Weak<Shell>,
    dialog: Rc<FindDialog>,
    panel: ResultsPanel,
    /// `None` means the production T048 writer in `real_writer`.
    writer: RefCell<Option<Rc<dyn FolderWriter>>>,
    /// Optional override for the persistent backup parent (used by tests).
    backup_root: RefCell<Option<PathBuf>>,
    last_backup_dir: RefCell<Option<PathBuf>>,
    scope_marks: RefCell<Option<ScopeMarks>>,
    last_match: Rc<RefCell<Option<LastMatch>>>,
    origin: Cell<Option<DocumentId>>,
    generation: Cell<u64>,
    active: RefCell<Option<Cancellation>>,
    /// Job progress activity id in the shared jobs/perf UI for the running
    /// asynchronous search or folder preview (T088).
    activity: Cell<Option<u64>>,
    /// Dialog request id being completed asynchronously, so shared
    /// cancellation can settle the dialog status instead of leaving it
    /// "Searching…".
    pending_request: Cell<Option<u64>>,
    skipped: Cell<usize>,
    confirmation: RefCell<Option<Rc<FolderConfirmation>>>,
    tabs_confirmation: RefCell<Option<Rc<OpenTabsConfirmation>>>,
    last_reports: RefCell<Vec<FileWriteReport>>,
    last_tab_reports: RefCell<Vec<TabApplyReport>>,
}

/// Install search with the production T048 folder writer and persistent
/// private state-directory backups.
pub fn install_search(shell: &Rc<Shell>) -> Rc<SearchWiring> {
    install_search_impl(shell, None)
}

/// Install search with an injected final writer. Installing twice keeps the
/// first wiring and only replaces its writer.
pub fn install_search_with(shell: &Rc<Shell>, writer: Rc<dyn FolderWriter>) -> Rc<SearchWiring> {
    install_search_impl(shell, Some(writer))
}

fn install_search_impl(
    shell: &Rc<Shell>,
    writer: Option<Rc<dyn FolderWriter>>,
) -> Rc<SearchWiring> {
    if let Some(existing) = shell.search() {
        *existing.writer.borrow_mut() = writer;
        return existing;
    }
    let last_match = Rc::new(RefCell::new(None));
    let placeholder: SearchService = Rc::new(|_: &FindRequest| Err(SearchError::Cancelled));
    let dialog = FindDialog::new(placeholder);
    dialog.widget().set_visible(false);
    let panel = ResultsPanel::new(Rc::new(ShellActivator {
        shell: Rc::downgrade(shell),
        last: last_match.clone(),
        generation: Rc::new(Cell::new(0)),
    }));
    let namer = Rc::downgrade(shell);
    panel.set_document_namer(move |id| Some(namer.upgrade()?.tabs().tab(id)?.title()));
    let status = Rc::downgrade(shell);
    panel.connect_activated(move |result| {
        if let (Err(error), Some(shell)) = (result, status.upgrade()) {
            shell.show_status(StatusKind::Error, error.to_string());
        }
    });
    // The panel never grabs the editor's space; it keeps a modest height.
    panel.widget().set_vexpand(false);
    panel.widget().set_size_request(-1, 200);
    panel.widget().set_visible(false);
    shell.add_panel(dialog.widget());
    shell.add_panel(panel.widget());

    let wiring = Rc::new(SearchWiring {
        shell: Rc::downgrade(shell),
        dialog,
        panel,
        writer: RefCell::new(writer),
        backup_root: RefCell::default(),
        last_backup_dir: RefCell::default(),
        scope_marks: RefCell::default(),
        last_match,
        origin: Cell::new(None),
        generation: Cell::new(0),
        active: RefCell::default(),
        activity: Cell::new(None),
        pending_request: Cell::new(None),
        skipped: Cell::new(0),
        confirmation: RefCell::default(),
        tabs_confirmation: RefCell::default(),
        last_reports: RefCell::default(),
        last_tab_reports: RefCell::default(),
    });
    let weak = Rc::downgrade(&wiring);
    let service: SearchService = Rc::new(move |request: &FindRequest| match weak.upgrade() {
        Some(wiring) => wiring.handle(request),
        None => Err(SearchError::Cancelled),
    });
    wiring.dialog.update(|model| model.set_service(service));
    let weak = Rc::downgrade(&wiring);
    wiring.dialog.set_on_close(Rc::new(move || {
        if let Some(wiring) = weak.upgrade() {
            wiring.restore_editor();
        }
    }));
    let weak = Rc::downgrade(&wiring);
    wiring.panel.connect_cancel(move || {
        if let Some(wiring) = weak.upgrade() {
            wiring.cancel_active();
        }
    });
    wiring.install_handlers(shell);
    wiring.connect_dialog_mark_sync();
    // Attach a LiveSearchMarks controller to every existing tab and to tabs
    // created later. Tabs own the controller, so closing a tab drops its
    // overlay and bookmark state with it.
    let weak = Rc::downgrade(&wiring);
    shell
        .tabs()
        .notebook()
        .connect_page_added(move |_, page, _| {
            if let Some(wiring) = weak.upgrade() {
                if let Some(shell) = wiring.shell.upgrade() {
                    if let Some(tab) = shell.tabs().tab_for_page(page) {
                        wiring.ensure_search_marks(&tab);
                    }
                }
            }
        });
    for tab in shell.tabs().tabs() {
        wiring.ensure_search_marks(&tab);
    }
    shell.set_search(wiring.clone());
    wiring
}

impl SearchWiring {
    pub fn dialog(&self) -> &Rc<FindDialog> {
        &self.dialog
    }

    pub fn panel(&self) -> &ResultsPanel {
        &self.panel
    }

    /// Replace the final folder writer (tests/custom integration).
    pub fn set_writer(&self, writer: Rc<dyn FolderWriter>) {
        *self.writer.borrow_mut() = Some(writer);
    }

    /// Restore the default production T048 writer.
    pub fn use_default_writer(&self) {
        *self.writer.borrow_mut() = None;
    }

    /// Override the persistent backup parent directory (tests).
    pub fn set_backup_root(&self, root: impl Into<PathBuf>) {
        *self.backup_root.borrow_mut() = Some(root.into());
    }

    /// Effective persistent backup parent directory for the default writer.
    pub fn backup_root(&self) -> PathBuf {
        self.backup_root
            .borrow()
            .clone()
            .unwrap_or_else(default_backup_root)
    }

    /// Backup directory created by the last confirmed folder write, if any.
    pub fn last_backup_dir(&self) -> Option<PathBuf> {
        self.last_backup_dir.borrow().clone()
    }

    /// The pending folder-write confirmation, if any.
    pub fn confirmation(&self) -> Option<Rc<FolderConfirmation>> {
        self.confirmation.borrow().clone()
    }

    /// The pending open-tab replacement confirmation, if any.
    pub fn tabs_confirmation(&self) -> Option<Rc<OpenTabsConfirmation>> {
        self.tabs_confirmation.borrow().clone()
    }

    /// Per-file statuses of the last confirmed folder write.
    pub fn last_write_reports(&self) -> Vec<FileWriteReport> {
        self.last_reports.borrow().clone()
    }

    /// Per-tab statuses of the last confirmed open-tab Replace All.
    pub fn last_tab_reports(&self) -> Vec<TabApplyReport> {
        self.last_tab_reports.borrow().clone()
    }

    pub fn last_match(&self) -> Option<LastMatch> {
        self.last_match.borrow().clone()
    }

    /// The live search-marks controller for one open tab, attaching it on
    /// demand (it is normally attached as soon as the tab is created).
    pub fn search_marks_for(&self, document: DocumentId) -> Option<Rc<LiveSearchMarks>> {
        let shell = self.shell.upgrade()?;
        let tab = shell.tabs().tab(document)?;
        Some(self.ensure_search_marks(&tab))
    }

    /// Whether a background search or preview is running.
    pub fn is_busy(&self) -> bool {
        self.active.borrow().is_some()
    }

    fn begin_search_activity(&self, label: impl Into<String>) -> Option<u64> {
        let performance = self.shell.upgrade()?.performance()?;
        Some(performance.begin_activity(label))
    }

    fn update_search_activity(&self, fraction: Option<f64>, detail: Option<String>) {
        if let Some(id) = self.activity.get() {
            if let Some(performance) = self.shell.upgrade().and_then(|shell| shell.performance()) {
                performance.update_activity(id, fraction, detail);
            }
        }
    }

    fn finish_search_activity(&self) {
        if let Some(id) = self.activity.take() {
            if let Some(performance) = self.shell.upgrade().and_then(|shell| shell.performance()) {
                performance.finish_activity(id);
            }
        }
    }

    /// Cancel every active search/preview, clear its progress and settle any
    /// pending dialog request as cancelled. Used both by the results-panel
    /// Cancel button path and the shell-wide cancel action.
    pub fn cancel_all(&self) -> bool {
        let had_active =
            self.active.borrow().is_some() || self.panel.with_model(|model| model.is_running());
        if !self.panel.cancel() {
            self.cancel_active();
        }
        had_active
    }

    fn cancel_active(&self) {
        if let Some(token) = self.active.borrow_mut().take() {
            token.cancel();
        }
        self.generation.set(self.generation.get() + 1);
        self.finish_search_activity();
        if let Some(request) = self.pending_request.take() {
            self.complete(request, Err(SearchError::Cancelled));
            self.mirror_status();
        }
    }

    fn ensure_search_marks(&self, tab: &Tab) -> Rc<LiveSearchMarks> {
        if let Some(marks) = tab.search_marks() {
            return marks;
        }
        let engine = tab.engine();
        let marks = Rc::new(LiveSearchMarks::attach_with_view(
            engine.buffer(),
            engine.view(),
        ));
        tab.set_search_marks(marks.clone());
        if let Some(budget) = tab.render_budget() {
            budget.track_search_marks(marks.clone());
        }
        marks
    }

    /// Refresh the current tab's search marks from the Find dialog's query
    /// and scope, or clear them when the query is empty or the scope is not
    /// the current document.
    fn sync_marks_from_dialog(&self) {
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        let Some(tab) = shell.current() else {
            return;
        };
        let (scope, query) = {
            let model = self.dialog.model();
            (model.scope_kind(), model.query())
        };
        let marks = self.ensure_search_marks(&tab);
        if !matches!(scope, ScopeKind::Document | ScopeKind::Selection) || query.text.is_empty() {
            marks.clear_search_marks();
        } else {
            // Invalid regex queries keep the previous coherent visual state.
            let _ = self.apply_marks_query(&tab, &marks, &query, scope == ScopeKind::Selection);
        }
    }

    fn sync_marks_for_query(&self, tab: &Tab, query: &SearchQuery, scope: &SearchScope) {
        let marks = self.ensure_search_marks(tab);
        if query.text.is_empty() {
            marks.clear_search_marks();
        } else {
            // Invalid regex queries keep the previous coherent visual state.
            let _ = self.apply_marks_query(tab, &marks, query, *scope == SearchScope::Selection);
        }
    }

    /// Activate `query` on `marks`, restricted to the anchored selection
    /// scope when `selection` is set. The same `GtkTextMark`s that bound
    /// Replace/Find in the selection bound the overlay and bookmark matcher,
    /// so the scope keeps following edits. Without a scope for this tab,
    /// Selection highlights nothing rather than the whole document.
    fn apply_marks_query(
        &self,
        tab: &Tab,
        marks: &LiveSearchMarks,
        query: &SearchQuery,
        selection: bool,
    ) -> Result<usize, SearchError> {
        if !selection {
            return marks.set_query(query);
        }
        let scope = self.scope_marks.borrow();
        match scope.as_ref().filter(|scope| scope.document == tab.id()) {
            Some(scope) => marks.set_query_in(query, Some((&scope.start, &scope.end))),
            None => {
                marks.clear_search_marks();
                Err(SearchError::InvalidScope)
            }
        }
    }

    fn clear_current_search_marks(&self) {
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        let Some(tab) = shell.current() else {
            return;
        };
        if let Some(marks) = tab.search_marks() {
            marks.clear_search_marks();
        }
    }

    fn connect_dialog_mark_sync(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.dialog.query_entry().connect_changed(move |_| {
            if let Some(wiring) = weak.upgrade() {
                wiring.sync_marks_from_dialog();
            }
        });
        for check in [
            self.dialog.case_check(),
            self.dialog.word_check(),
            self.dialog.regex_check(),
            self.dialog.multiline_check(),
        ] {
            let weak = Rc::downgrade(self);
            check.connect_toggled(move |_| {
                if let Some(wiring) = weak.upgrade() {
                    wiring.sync_marks_from_dialog();
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.dialog
            .scope_dropdown()
            .connect_selected_notify(move |_| {
                if let Some(wiring) = weak.upgrade() {
                    wiring.sync_marks_from_dialog();
                }
            });
    }

    fn run_mark_action(&self, action: SearchMarkAction) {
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        let Some(tab) = shell.current() else {
            return;
        };
        let marks = self.ensure_search_marks(&tab);
        let (dialog_query, dialog_scope) = {
            let model = self.dialog.model();
            (model.query(), model.scope_kind())
        };
        if action != SearchMarkAction::ClearSearchMarks && !dialog_query.text.is_empty() {
            // Always (re)apply with the dialog's scope so a Selection scope
            // can never be widened to the whole document by these actions.
            let selection = dialog_scope == ScopeKind::Selection;
            if let Err(error) = self.apply_marks_query(&tab, &marks, &dialog_query, selection) {
                shell.show_status(StatusKind::Error, error.to_string());
                return;
            }
        }
        match marks.run_action(action) {
            SearchMarkOutcome::Marked(0) => {
                shell.show_status(StatusKind::Info, "No matches");
            }
            SearchMarkOutcome::Marked(count) => {
                shell.show_status(
                    StatusKind::Info,
                    format!("Marked {count} match{}", if count == 1 { "" } else { "es" }),
                );
            }
            SearchMarkOutcome::Bookmarked(lines) if lines.is_empty() => {
                shell.show_status(StatusKind::Info, "No matching lines to bookmark");
            }
            SearchMarkOutcome::Bookmarked(lines) => {
                shell.show_status(
                    StatusKind::Info,
                    format!(
                        "Bookmarked {} matching line{}",
                        lines.len(),
                        if lines.len() == 1 { "" } else { "s" }
                    ),
                );
            }
            SearchMarkOutcome::Cleared => {
                shell.show_status(StatusKind::Info, "Search marks cleared");
            }
        }
        if !self.dialog.widget().is_visible() {
            shell.focus_editor();
        }
    }

    fn install_handlers(self: &Rc<Self>, shell: &Shell) {
        type SearchAction = fn(&Rc<SearchWiring>);
        let actions: [(&str, SearchAction); 5] = [
            (FIND, |wiring| wiring.open(OpenMode::Find)),
            (REPLACE, |wiring| wiring.open(OpenMode::Replace)),
            (FIND_IN_FILES, |wiring| wiring.open(OpenMode::Files)),
            (FIND_NEXT, |wiring| {
                wiring.find_from_editor(FindAction::FindNext)
            }),
            (FIND_PREVIOUS, |wiring| {
                wiring.find_from_editor(FindAction::FindPrevious)
            }),
        ];
        for (action, run) in actions {
            let weak = Rc::downgrade(self);
            let _ = shell.registry().set_handler(
                action,
                Rc::new(move || {
                    if let Some(wiring) = weak.upgrade() {
                        if !wiring.route_large_view_command(action) {
                            run(&wiring);
                        }
                    }
                }),
            );
        }
        for action in SearchMarkAction::ALL {
            let weak = Rc::downgrade(self);
            let _ = shell.registry().set_handler(
                action.action_name(),
                Rc::new(move || {
                    if let Some(wiring) = weak.upgrade() {
                        wiring.run_mark_action(action);
                    }
                }),
            );
        }
    }

    fn has_scope_marks(&self, document: DocumentId) -> bool {
        self.scope_marks
            .borrow()
            .as_ref()
            .is_some_and(|marks| marks.document == document)
    }

    /// Route a search command to the active large-file viewer when the
    /// current tab is a large read-only viewer. Returns true when handled.
    fn route_large_view_command(&self, action: &str) -> bool {
        if ![FIND, FIND_NEXT, FIND_PREVIOUS, REPLACE].contains(&action) {
            return false;
        }
        let Some(shell) = self.shell.upgrade() else {
            return false;
        };
        let Some(tab) = shell.current() else {
            return false;
        };
        let Some(view) = tab.large_view() else {
            return false;
        };
        crate::wiring::performance::large::run_viewer_command(&shell, &view, action);
        true
    }

    /// Show the dialog for the current tab.
    pub fn open(self: &Rc<Self>, mode: OpenMode) {
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        if let Some(view) = shell.current().and_then(|tab| tab.large_view()) {
            match mode {
                OpenMode::Find => {
                    crate::wiring::performance::large::run_viewer_command(&shell, &view, FIND);
                    return;
                }
                OpenMode::Replace => {
                    crate::wiring::performance::large::run_viewer_command(&shell, &view, REPLACE);
                    return;
                }
                OpenMode::Files => {}
            }
        }
        let mut context = FindContext::default();
        let mut has_scope = false;
        if let Some(tab) = shell.current() {
            let engine = tab.engine();
            let text = engine.text();
            let version = engine.version();
            let selection = engine.selection();
            // The selection is the match we selected: keep the scope and do
            // not reseed the query from it.
            let reuse = selection.as_ref().is_some_and(|range| {
                self.last_match.borrow().as_ref().is_some_and(|last| {
                    last.document == tab.id() && last.version == version && last.range == *range
                })
            }) && self.has_scope_marks(tab.id());
            if !reuse {
                *self.scope_marks.borrow_mut() = None;
                if let Some(range) = selection.clone() {
                    *self.scope_marks.borrow_mut() = ScopeMarks::new(&tab, &text, range.clone());
                    context.selection = text.get(range.clone()).map(str::to_owned);
                    *self.last_match.borrow_mut() = Some(LastMatch {
                        document: tab.id(),
                        version,
                        range,
                    });
                } else {
                    *self.last_match.borrow_mut() = None;
                }
            }
            has_scope = self.has_scope_marks(tab.id());
            context.folder = tab.path().and_then(|p| p.parent().map(Path::to_path_buf));
            self.origin.set(Some(tab.id()));
        }
        let fallback = context
            .folder
            .clone()
            .or_else(|| std::env::current_dir().ok());
        self.dialog.open(&context);
        self.dialog.update(|model| {
            model.set_selection_available(has_scope);
            match mode {
                OpenMode::Find | OpenMode::Replace => {
                    if !matches!(
                        model.scope_kind(),
                        ScopeKind::Selection | ScopeKind::Document
                    ) {
                        model.set_scope_kind(ScopeKind::Document);
                    }
                }
                OpenMode::Files => {
                    model.set_scope_kind(ScopeKind::Folder);
                    if model.folder().is_none() {
                        model.set_folder(fallback);
                    }
                }
            }
        });
        self.sync_marks_from_dialog();
        if mode == OpenMode::Replace {
            self.dialog.replace_entry().grab_focus();
            self.dialog.replace_entry().select_region(0, -1);
        } else {
            self.dialog.query_entry().grab_focus();
            self.dialog.query_entry().select_region(0, -1);
        }
    }

    /// F3 / Shift+F3: repeat the last query in the current document.
    pub fn find_from_editor(self: &Rc<Self>, action: FindAction) {
        if let Some(shell) = self.shell.upgrade() {
            if let Some(view) = shell.current().and_then(|tab| tab.large_view()) {
                let name = if action == FindAction::FindPrevious {
                    FIND_PREVIOUS
                } else {
                    FIND_NEXT
                };
                crate::wiring::performance::large::run_viewer_command(&shell, &view, name);
                return;
            }
        }
        let empty = self.dialog.model().query_text().is_empty()
            && self.dialog.query_entry().text().is_empty();
        if empty {
            self.open(OpenMode::Find);
            return;
        }
        let kind = self.dialog.model().scope_kind();
        if !action.supports(kind) {
            self.dialog
                .update(|model| model.set_scope_kind(ScopeKind::Document));
        }
        let in_dialog =
            self.dialog.widget().is_visible() && self.dialog.focused_field() != Field::Other;
        self.dialog.run(action);
        self.mirror_status();
        if !in_dialog {
            if let Some(shell) = self.shell.upgrade() {
                shell.focus_editor();
            }
        }
    }

    /// Return keyboard focus to the tab and selection of the last match.
    pub fn restore_editor(&self) {
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        let last = self.last_match.borrow().clone();
        let target = last.as_ref().map(|l| l.document).or(self.origin.get());
        if let Some(tab) = target.and_then(|id| shell.tabs().tab(id)) {
            shell.show_tab(&tab);
            if let Some(last) =
                last.filter(|l| l.document == tab.id() && l.version == tab.engine().version())
            {
                if tab.engine().select(last.range).is_ok() {
                    scroll_to_cursor(&tab);
                }
            }
        }
        shell.focus_editor();
    }

    fn mirror_status(&self) {
        let status = self.dialog.model().status().cloned();
        if let (Some(status), Some(shell)) = (status, self.shell.upgrade()) {
            let kind = match status.kind {
                DialogStatus::Error => StatusKind::Error,
                DialogStatus::Info => StatusKind::Info,
            };
            shell.show_status(kind, status.text);
        }
    }

    fn complete(&self, request: u64, result: Result<FindOutcome, SearchError>) {
        if self.dialog.complete(request, result) {
            self.mirror_status();
        }
    }

    // ── the dialog's search service ─────────────────────────

    /// Serve one dialog request. Long work answers `Started` and completes
    /// later on the GTK thread.
    pub fn handle(self: &Rc<Self>, request: &FindRequest) -> Result<FindOutcome, SearchError> {
        let shell = self.shell.upgrade().ok_or(SearchError::Cancelled)?;
        if !matches!(
            &request.scope,
            SearchScope::Document | SearchScope::Selection
        ) {
            self.clear_current_search_marks();
        }
        match (&request.scope, request.action) {
            (SearchScope::Document | SearchScope::Selection, _) => {
                self.handle_document(&shell, request)
            }
            (SearchScope::OpenTabs, FindAction::FindAll) => self.start_open_tabs(&shell, request),
            (SearchScope::OpenTabs, FindAction::ReplaceAll) => {
                self.replace_open_tabs(&shell, request)
            }
            (SearchScope::Folder(folder), FindAction::FindAll) => {
                self.start_folder_search(folder, request)
            }
            (SearchScope::Folder(folder), FindAction::ReplaceAll) => {
                self.start_folder_preview(&shell, folder, request)
            }
            _ => Err(SearchError::InvalidScope),
        }
    }

    fn replace_scope(
        &self,
        tab: &Tab,
        text: &str,
        scope: &SearchScope,
    ) -> Result<ReplaceScope, SearchError> {
        match scope {
            SearchScope::Selection => {
                let marks = self.scope_marks.borrow();
                let marks = marks
                    .as_ref()
                    .filter(|marks| marks.document == tab.id())
                    .ok_or(SearchError::InvalidScope)?;
                let range = marks.range(text).ok_or(SearchError::InvalidScope)?;
                Ok(ReplaceScope::Selection(range))
            }
            _ => Ok(ReplaceScope::Document),
        }
    }

    fn handle_document(
        &self,
        shell: &Shell,
        request: &FindRequest,
    ) -> Result<FindOutcome, SearchError> {
        let tab = shell.current().ok_or(SearchError::InvalidScope)?;
        if tab.large_view().is_some() {
            if request.action.replaces() {
                return Err(SearchError::InvalidQuery(
                    "Replace is not available: the large-file viewer is read-only".to_owned(),
                ));
            }
            return Err(SearchError::InvalidQuery(
                "The large-file viewer has its own bounded search bar; press Ctrl+F to focus it"
                    .to_owned(),
            ));
        }
        if request.action.replaces() && tab.is_read_only() {
            return Err(SearchError::InvalidQuery(
                "The document is read-only; nothing was replaced".to_owned(),
            ));
        }
        // Materialize the buffer text at most once for this operation through
        // the revision-checked shared cache; repeated operations at the same
        // revision reuse the allocation.
        let (version, snapshot) = tab.text_snapshot_with_version();
        let text = snapshot.as_str();
        let scope = self.replace_scope(&tab, text, &request.scope)?;
        let engine: &dyn EditorEngine = tab.engine();
        let query = &request.query;
        let replacement = request.replacement.as_deref().unwrap_or("");
        let step = match request.action {
            FindAction::FindNext => {
                service::find_step_in(engine, text, version, query, &scope, Direction::Forward)?
            }
            FindAction::FindPrevious => {
                service::find_step_in(engine, text, version, query, &scope, Direction::Backward)?
            }
            FindAction::Replace => {
                service::replace_one_step_in(engine, text, version, query, replacement, &scope)?
            }
            FindAction::ReplaceAll => {
                service::replace_all_step_in(engine, text, version, query, replacement, &scope)?
            }
            FindAction::FindAll => {
                let hits = service::find_all_hits_in(version, text, query, &scope)?;
                let matches = hits.len();
                self.publish_hits(hits);
                self.sync_marks_for_query(&tab, query, &request.scope);
                return Ok(FindOutcome::Listed { matches });
            }
        };
        self.sync_marks_for_query(&tab, query, &request.scope);
        if let Some((version, range)) = step.selected {
            *self.last_match.borrow_mut() = Some(LastMatch {
                document: tab.id(),
                version,
                range,
            });
            scroll_to_cursor(&tab);
        }
        self.origin.set(Some(tab.id()));
        Ok(step.outcome)
    }

    /// Cancel any running work and start a new generation.
    fn begin_async(&self) -> (u64, Cancellation) {
        self.finish_search_activity();
        self.pending_request.set(None);
        let previous = self.active.borrow_mut().take();
        if let Some(previous) = previous {
            previous.cancel();
        }
        let pending = self.confirmation.borrow_mut().take();
        if let Some(pending) = pending {
            close_window(&pending.window);
        }
        let pending_tabs = self.tabs_confirmation.borrow_mut().take();
        if let Some(pending) = pending_tabs {
            close_window(&pending.window);
        }
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.skipped.set(0);
        let token = Cancellation::default();
        *self.active.borrow_mut() = Some(token.clone());
        (generation, token)
    }

    fn start_worker(
        &self,
        name: &'static str,
        token: Cancellation,
        task: impl FnOnce(Cancellation) + Send + 'static,
    ) -> Result<(), SearchError> {
        if let Some(performance) = self.shell.upgrade().and_then(|shell| shell.performance()) {
            return performance
                .scheduler()
                .submit(
                    JobSpec::background(name).with_supersede_key("search"),
                    move |ctx| {
                        if ctx.is_cancelled() || token.is_cancelled() {
                            return Err(JobError::Cancelled);
                        }
                        task(token.clone());
                        if ctx.is_cancelled() || token.is_cancelled() {
                            return Err(JobError::Cancelled);
                        }
                        Ok(())
                    },
                )
                .map(|_| ())
                .map_err(|_| SearchError::Cancelled);
        }
        thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || task(token))
            .map(|_| ())
            .map_err(|_| SearchError::Cancelled)
    }

    fn show_panel(&self) {
        self.panel.widget().set_visible(true);
    }

    fn publish_hits(&self, hits: Vec<SearchHit>) {
        let (_, token) = self.begin_async();
        let run = self.panel.begin(token);
        self.show_panel();
        for chunk in hits.chunks(MAX_BATCH) {
            let _ = self.panel.push_batch(run, chunk.to_vec());
        }
        let _ = self.panel.finish(run, Ok(()));
        self.active.borrow_mut().take();
    }

    fn start_open_tabs(
        self: &Rc<Self>,
        shell: &Shell,
        request: &FindRequest,
    ) -> Result<FindOutcome, SearchError> {
        let (generation, token) = self.begin_async();
        let run = self.panel.begin(token.clone());
        self.show_panel();
        self.pending_request.set(Some(request.id));
        let label = format!("Searching open tabs for “{}”", request.query.text);
        self.activity.set(self.begin_search_activity(label));
        let snapshots = tab_snapshots(shell);
        let query = request.query.clone();
        let (sender, receiver) = mpsc::sync_channel(QUEUED_SEARCH_MESSAGES);
        let started = self.start_worker("Search open tabs", token, move |token| {
            let result = search_open_tabs_batched(
                &snapshots,
                &query,
                &token,
                DEFAULT_BATCH_SIZE,
                &mut |progress| {
                    deliver_search_message(
                        &sender,
                        &token,
                        WorkerMsg::Progress {
                            searched: progress.searched_tabs,
                            total: Some(progress.total_tabs),
                        },
                    );
                    if !progress.hits.is_empty() {
                        deliver_search_message(&sender, &token, WorkerMsg::Hits(progress.hits));
                    }
                },
            );
            deliver_search_message(
                &sender,
                &token,
                WorkerMsg::Finished(result.map(|results| results.total_matches())),
            );
        });
        if let Err(error) = started {
            self.finish_run(run, request.id, Err(error.clone()));
            return Err(error);
        }
        self.poll(generation, run, request.id, receiver);
        Ok(FindOutcome::Started)
    }

    fn replace_open_tabs(
        self: &Rc<Self>,
        shell: &Shell,
        request: &FindRequest,
    ) -> Result<FindOutcome, SearchError> {
        let snapshots = tab_snapshots(shell);
        let replacement = request.replacement.as_deref().unwrap_or("");
        let cancel = Cancellation::default();
        let _ = self.begin_async();
        let result = search_open_tabs(&snapshots, &request.query, &cancel)
            .and_then(|results| preview_replacements(&results, replacement, &cancel));
        self.active.borrow_mut().take();
        let preview = result?;
        if preview.tabs.is_empty() || preview.total_edits() == 0 {
            return Ok(FindOutcome::Replaced { count: 0 });
        }
        let confirmation = OpenTabsConfirmation::build(self, shell, request.id, preview);
        *self.tabs_confirmation.borrow_mut() = Some(confirmation.clone());
        confirmation.window.present();
        Ok(FindOutcome::Started)
    }

    fn start_folder_search(
        self: &Rc<Self>,
        folder: &Path,
        request: &FindRequest,
    ) -> Result<FindOutcome, SearchError> {
        if !folder.is_dir() {
            return Err(SearchError::InvalidScope);
        }
        let (generation, token) = self.begin_async();
        let run = self.panel.begin(token.clone());
        self.show_panel();
        self.pending_request.set(Some(request.id));
        let label = format!(
            "Searching {} for “{}”",
            folder.display(),
            request.query.text
        );
        self.activity.set(self.begin_search_activity(label));
        let (sender, receiver) = mpsc::sync_channel(QUEUED_SEARCH_MESSAGES);
        let mut in_files_request = InFilesRequest::new(folder, request.query.clone());
        if let Some(performance) = self.shell.upgrade().and_then(|shell| shell.performance()) {
            in_files_request.options.walk.max_file_size =
                Some(performance.policy().search_max_file_bytes);
        }
        let started = self.start_worker("Find in files", token, move |token| {
            let result = search_folder(&in_files_request, &token, |event| {
                let message = match event {
                    SearchEvent::Progress { progress, .. } => WorkerMsg::Progress {
                        searched: progress.searched,
                        total: progress.total,
                    },
                    SearchEvent::Batch { hits, .. } => WorkerMsg::Hits(hits),
                    SearchEvent::Unsupported { .. } | SearchEvent::IoError { .. } => {
                        WorkerMsg::Skipped
                    }
                    SearchEvent::Finished { .. } => return,
                };
                deliver_search_message(&sender, &token, message);
            });
            deliver_search_message(
                &sender,
                &token,
                WorkerMsg::Finished(result.map(|summary| summary.matches)),
            );
        });
        if let Err(error) = started {
            self.finish_run(run, request.id, Err(error.clone()));
            return Err(error);
        }
        self.poll(generation, run, request.id, receiver);
        Ok(FindOutcome::Started)
    }

    /// Drain worker messages on the GTK thread until the run ends or is
    /// superseded.
    fn poll(
        self: &Rc<Self>,
        generation: u64,
        run: RunId,
        request: u64,
        receiver: mpsc::Receiver<WorkerMsg>,
    ) {
        let weak = Rc::downgrade(self);
        let _ = glib::timeout_add_local(Duration::from_millis(10), move || {
            let Some(wiring) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if wiring.generation.get() != generation {
                return glib::ControlFlow::Break;
            }
            for _ in 0..QUEUED_SEARCH_MESSAGES {
                match receiver.try_recv() {
                    Ok(WorkerMsg::Hits(hits)) => {
                        for chunk in hits.chunks(MAX_BATCH) {
                            // Rejected once the run was cancelled or replaced.
                            let _ = wiring.panel.push_batch(run, chunk.to_vec());
                        }
                    }
                    Ok(WorkerMsg::Progress { searched, total }) => {
                        let _ = wiring
                            .panel
                            .set_progress(run, results::Progress { searched, total });
                        let fraction = total
                            .filter(|total| *total > 0)
                            .map(|total| searched as f64 / total as f64);
                        let detail = match total {
                            Some(total) => format!("{searched}/{total} files"),
                            None => format!("{searched} files searched"),
                        };
                        wiring.update_search_activity(fraction, Some(detail));
                    }
                    Ok(WorkerMsg::Skipped) => wiring.skipped.set(wiring.skipped.get() + 1),
                    Ok(WorkerMsg::Finished(result)) => {
                        wiring.finish_run(run, request, result);
                        return glib::ControlFlow::Break;
                    }
                    Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        wiring.finish_run(run, request, Err(SearchError::Cancelled));
                        return glib::ControlFlow::Break;
                    }
                }
            }
            glib::ControlFlow::Continue
        });
    }

    fn finish_run(&self, run: RunId, request: u64, result: Result<usize, SearchError>) {
        self.finish_search_activity();
        self.pending_request.set(None);
        let _ = self.panel.finish(run, result.clone().map(|_| ()));
        self.active.borrow_mut().take();
        let cancelled = self
            .panel
            .with_model(|model| model.run() == Some(run) && *model.state() == RunState::Cancelled);
        let result = if cancelled {
            Err(SearchError::Cancelled)
        } else {
            result
        };
        self.complete(
            request,
            result.map(|matches| FindOutcome::Listed { matches }),
        );
        let skipped = self.skipped.get();
        if skipped > 0 {
            if let Some(shell) = self.shell.upgrade() {
                shell.show_status(
                    StatusKind::Info,
                    format!(
                        "{} ({skipped} file(s) could not be searched)",
                        shell.status_label().text()
                    ),
                );
            }
        }
    }

    fn start_folder_preview(
        self: &Rc<Self>,
        shell: &Shell,
        folder: &Path,
        request: &FindRequest,
    ) -> Result<FindOutcome, SearchError> {
        if !folder.is_dir() {
            return Err(SearchError::InvalidScope);
        }
        let (generation, token) = self.begin_async();
        self.pending_request.set(Some(request.id));
        self.activity
            .set(self.begin_search_activity("Preparing replacement preview…"));
        let open = open_buffers(shell);
        let folder = folder.to_path_buf();
        let query = request.query.clone();
        let replacement = request.replacement.clone().unwrap_or_default();
        let mut walk_options = WalkOptions::default();
        if let Some(performance) = shell.performance() {
            walk_options.max_file_size = Some(performance.policy().search_max_file_bytes);
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let started = self.start_worker("Prepare replacement preview", token, move |token| {
            let result = walk::walk([folder.as_path()], &walk_options, &token).and_then(|walked| {
                let files: Vec<PathBuf> = walked.paths().map(Path::to_path_buf).collect();
                let request =
                    PreviewRequest::new(query, replacement, files).with_root(folder.clone());
                let mut preview = build_preview(&request, &open, &token)?;
                preview.add_walk_diagnostics(&walked);
                Ok(preview)
            });
            deliver_search_message(&sender, &token, result);
        });
        if let Err(error) = started {
            self.cancel_all();
            return Err(error);
        }
        shell.show_status(StatusKind::Info, "Preparing replacement preview…");
        let weak = Rc::downgrade(self);
        let id = request.id;
        let _ = glib::timeout_add_local(Duration::from_millis(10), move || {
            let Some(wiring) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if wiring.generation.get() != generation {
                return glib::ControlFlow::Break;
            }
            match receiver.try_recv() {
                Ok(result) => {
                    wiring.finish_search_activity();
                    wiring.pending_request.set(None);
                    wiring.active.borrow_mut().take();
                    match result {
                        Ok(preview) => wiring.preview_ready(id, preview),
                        Err(error) => wiring.complete(id, Err(error)),
                    }
                    glib::ControlFlow::Break
                }
                Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(mpsc::TryRecvError::Disconnected) => {
                    wiring.finish_search_activity();
                    wiring.pending_request.set(None);
                    wiring.active.borrow_mut().take();
                    wiring.complete(id, Err(SearchError::Cancelled));
                    glib::ControlFlow::Break
                }
            }
        });
        Ok(FindOutcome::Started)
    }

    fn preview_ready(self: &Rc<Self>, request: u64, preview: ReplacePreview) {
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        if preview.files().is_empty() {
            self.complete(request, Ok(FindOutcome::Replaced { count: 0 }));
            if !preview.excluded().is_empty() {
                let details: Vec<String> = preview
                    .excluded()
                    .iter()
                    .map(|excluded| format!("{} — {}", excluded.path.display(), excluded.reason))
                    .collect();
                shell.show_status(
                    StatusKind::Info,
                    format!(
                        "No file changed; {} file(s) were excluded: {}",
                        preview.excluded().len(),
                        details.join("; ")
                    ),
                );
            }
            return;
        }
        let confirmation = FolderConfirmation::build(self, &shell, request, preview);
        *self.confirmation.borrow_mut() = Some(confirmation.clone());
        confirmation.window.present();
    }

    /// Finish the pending folder confirmation: write the selected files with
    /// the injected writer, or cancel without touching any file.
    pub fn finish_confirmation(&self, confirm: bool) {
        let taken = self.confirmation.borrow_mut().take();
        let Some(confirmation) = taken else {
            return;
        };
        confirmation.sync();
        let preview = confirmation.preview.borrow().clone();
        close_window(&confirmation.window);
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        if !confirm {
            self.complete(confirmation.request, Err(SearchError::Cancelled));
            shell.show_status(
                StatusKind::Info,
                "Replace in files cancelled; no file was changed",
            );
            self.restore_editor();
            return;
        }
        // Editor actions stay disabled for the duration of the write.
        let notebook = shell.tabs().notebook().clone();
        notebook.set_sensitive(false);
        let custom = self.writer.borrow().clone();
        let (reports, backup_dir) = if let Some(writer) = custom {
            let (checked, mut skipped) = recheck_open_buffers(&shell, preview);
            let (checked, codec_skipped) = recheck_open_codecs(&shell, checked);
            skipped.extend(codec_skipped);
            let mut reports = Vec::new();
            reports.append(&mut skipped);
            reports.extend(writer.write(&checked));
            let backup_dir = reports.iter().find_map(|report| match &report.status {
                FileWriteStatus::Written {
                    backup: Some(path), ..
                } => path.parent().map(Path::to_path_buf),
                _ => None,
            });
            (reports, backup_dir)
        } else {
            // Production path: the real T048 apply_approved implementation
            // with the actual preview identities and live tab revisions.
            let (checked, skipped) = recheck_open_codecs(&shell, preview);
            let root = self.backup_root();
            let result = real_writer::apply_preview(&shell, &checked, &root);
            let mut reports = skipped;
            reports.extend(result.reports);
            (reports, result.backup_dir)
        };
        notebook.set_sensitive(true);
        reload_written(&shell, &reports);
        let replaced: usize = reports.iter().filter_map(FileWriteReport::written).sum();
        let written = reports.iter().filter(|r| r.written().is_some()).count();
        let problems: Vec<String> = reports
            .iter()
            .filter_map(|report| match &report.status {
                FileWriteStatus::Skipped(why) | FileWriteStatus::Failed(why) => {
                    Some(format!("{}: {why}", report.path.display()))
                }
                FileWriteStatus::Written { .. } => None,
            })
            .collect();
        self.complete(
            confirmation.request,
            Ok(FindOutcome::Replaced { count: replaced }),
        );
        let mut text = format!("Replaced {replaced} occurrence(s) in {written} file(s)");
        if let Some(dir) = &backup_dir {
            text.push_str(&format!("; backups in {}", dir.display()));
        }
        if !problems.is_empty() {
            text.push_str("; not changed: ");
            text.push_str(&problems.join(", "));
        }
        shell.show_status(
            if problems.is_empty() {
                StatusKind::Info
            } else {
                StatusKind::Error
            },
            text,
        );
        *self.last_reports.borrow_mut() = reports;
        *self.last_backup_dir.borrow_mut() = backup_dir;
        self.restore_editor();
    }

    /// Finish the pending open-tab replacement confirmation. Cancelling
    /// touches no buffer; confirming applies only the checked tabs through
    /// the T044 approval model (one undo unit per modified tab).
    pub fn finish_tabs_confirmation(&self, confirm: bool) {
        let taken = self.tabs_confirmation.borrow_mut().take();
        let Some(confirmation) = taken else {
            return;
        };
        confirmation.sync();
        let preview = confirmation.preview.clone();
        close_window(&confirmation.window);
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        if !confirm {
            self.complete(confirmation.request, Err(SearchError::Cancelled));
            shell.show_status(
                StatusKind::Info,
                "Replace in open tabs cancelled; no tab was changed",
            );
            shell.focus_editor();
            return;
        }
        let approvals: Vec<TabApproval> = confirmation
            .checks
            .iter()
            .filter(|entry| entry.1.is_active())
            .filter_map(|entry| preview.tab(entry.0))
            .map(|plan| TabApproval::all(plan.version()))
            .collect();
        let host = LiveTabs(self.shell.clone());
        let reports = apply_approved(&preview, &approvals, &host);
        let replaced: usize = reports
            .iter()
            .map(|report| match report.status {
                TabApplyStatus::Applied { replacements, .. } => replacements,
                _ => 0,
            })
            .sum();
        let rejected = reports
            .iter()
            .filter(|report| {
                matches!(
                    report.status,
                    TabApplyStatus::Closed
                        | TabApplyStatus::Stale { .. }
                        | TabApplyStatus::Failed(_)
                )
            })
            .count();
        *self.last_tab_reports.borrow_mut() = reports;
        self.complete(
            confirmation.request,
            Ok(FindOutcome::Replaced { count: replaced }),
        );
        if rejected > 0 {
            shell.show_status(
                StatusKind::Error,
                format!(
                    "{rejected} tab(s) changed or closed during Replace All and were not edited"
                ),
            );
        }
        shell.focus_editor();
    }
}

/// Hide now, destroy once the current signal emission has finished.
fn close_window(window: &gtk::Window) {
    window.set_visible(false);
    let window = window.clone();
    glib::idle_add_local_once(move || window.destroy());
}

/// Deselect files whose open tab gained unsaved edits or changed since the
/// preview. They are reported as skipped and never reach the writer.
fn recheck_open_buffers(
    shell: &Shell,
    mut preview: ReplacePreview,
) -> (ReplacePreview, Vec<FileWriteReport>) {
    let selected: Vec<(PathBuf, Vec<Version>)> = preview
        .selected_files()
        .map(|file| {
            let expected = if file.open_versions().is_empty() {
                file.open_version().into_iter().collect()
            } else {
                file.open_versions().to_vec()
            };
            (file.path().to_path_buf(), expected)
        })
        .collect();
    let mut reports = Vec::new();
    for (path, open_versions) in selected {
        let tabs = tabs_for_path(shell, &path);
        if tabs.is_empty() {
            continue;
        }
        let reason = if tabs.iter().any(|tab| tab.is_read_only()) {
            Some("open read-only")
        } else if tabs.iter().any(|tab| tab.is_dirty()) {
            Some("open with unsaved changes")
        } else if !open_versions.is_empty()
            && tabs
                .iter()
                .any(|tab| !open_versions.contains(&tab.engine().version()))
        {
            Some("the open document changed after the preview")
        } else {
            None
        };
        if let Some(reason) = reason {
            preview.set_selected(&path, false);
            reports.push(FileWriteReport {
                path,
                status: FileWriteStatus::Skipped(reason.into()),
            });
        }
    }
    (preview, reports)
}

/// Deselect files whose live clean tab encoding no longer matches the codec
/// the preview planned to write (for example a tab reopened as Windows-1254
/// after an ASCII preview, or the reverse). A mismatch is skipped before the
/// writer so bytes can never be written in one codec and reloaded as another.
fn recheck_open_codecs(
    shell: &Shell,
    mut preview: ReplacePreview,
) -> (ReplacePreview, Vec<FileWriteReport>) {
    let selected: Vec<(PathBuf, CodecEncoding)> = preview
        .selected_files()
        .map(|file| (file.path().to_path_buf(), file.encoding()))
        .collect();
    let mut reports = Vec::new();
    for (path, expected) in selected {
        let tabs = tabs_for_path(shell, &path);
        if tabs.is_empty() {
            continue;
        }
        let mismatch = tabs
            .iter()
            .any(|tab| tab.document_encoding().decoded_as() != expected);
        if mismatch {
            preview.set_selected(&path, false);
            reports.push(FileWriteReport {
                path,
                status: FileWriteStatus::Skipped(format!(
                    "the open document's encoding changed after the preview (expected {})",
                    expected.display_name()
                )),
            });
        }
    }
    (preview, reports)
}

/// Reload every clean tab whose file was rewritten so they show the new text.
/// Uses the same size policy and bounded single-read path as ordinary open:
/// a rewrite that crosses the viewer threshold switches the tab to the
/// read-only large-file viewer without loading the file into an editable
/// buffer, and ordinary rewrites read their bytes once (no second metadata
/// read) and reuse those bytes as watcher/save/conflict baselines.
fn reload_written(shell: &Rc<Shell>, reports: &[FileWriteReport]) {
    let store = shell.store();
    for report in reports.iter().filter(|r| r.written().is_some()) {
        for tab in tabs_for_path(shell, &report.path) {
            if tab.is_dirty() {
                continue;
            }
            let path = tab.path().unwrap_or_else(|| report.path.clone());
            // Keep the tab's own explicit codec (for example Windows-1254 on
            // an ASCII-compatible file) instead of re-detecting UTF-8; an
            // auto-detected tab re-detects the BOM/UTF-8 the writer produced.
            let explicit = tab.encoding_explicit();
            let watch_encoding = tab.watch_encoding();
            let language = tab.language_choice();
            let bookmarks = tab.manual_bookmark_lines();
            if shell.uses_direct_disk() && shell.large_view_applicable(&path).is_some() {
                match shell.install_large_view_into(&tab, &path, watch_encoding) {
                    Ok(()) => {
                        shell.with_conflicts(|manager| {
                            manager.forget_document(tab.id());
                        });
                        shell.finish_large_view_open(&tab, &path);
                    }
                    Err(error) => {
                        shell.show_status(
                            StatusKind::Error,
                            format!("Could not reload {}: {error}", path.display()),
                        );
                    }
                }
                continue;
            }
            let crate::encoding::OpenedDocument {
                state,
                text,
                encoding,
                bytes,
            } = match shell.read_editable_document(&path, watch_encoding) {
                Ok(opened) => opened,
                Err(error) => {
                    if shell.uses_direct_disk() && shell.large_view_applicable(&path).is_some() {
                        match shell.install_large_view_into(&tab, &path, watch_encoding) {
                            Ok(()) => {
                                shell.with_conflicts(|manager| {
                                    manager.forget_document(tab.id());
                                });
                                shell.finish_large_view_open(&tab, &path);
                            }
                            Err(view_error) => {
                                shell.show_status(
                                    StatusKind::Error,
                                    format!("Could not reload {}: {view_error}", path.display()),
                                );
                            }
                        }
                    } else {
                        shell.show_status(
                            StatusKind::Error,
                            format!("Could not reload {}: {error}", path.display()),
                        );
                    }
                    continue;
                }
            };
            let detected = shell.detect_language(&path, &text);
            let track_encoding = explicit.then_some(encoding);
            let _ = shell.with_conflicts(|manager| {
                manager.track_loaded_with_encoding(
                    tab.id(),
                    store.as_ref(),
                    &path,
                    bytes.as_deref(),
                    track_encoding,
                )
            });
            if let Some(bytes) = bytes {
                // Install the already-read bytes as the watcher/save baseline
                // without reading the file a second time on the GTK thread.
                let stamp = regular_file_stamp(&path)
                    .ok()
                    .filter(|stamp| stamp.len == bytes.len() as u64);
                let (modified, identity) = match stamp {
                    Some(stamp) => (stamp.modified, stamp.identity),
                    None => (None, None),
                };
                let version = FileVersion::of_loaded_bytes(&bytes, modified, identity);
                let read_only = is_read_only(&path);
                tab.load_file_from_worker(state, &text, bytes, version, read_only);
            } else {
                tab.load_file(state, &text);
            }
            tab.set_document_encoding_with_origin(
                crate::encoding::DocumentEncoding::new(encoding),
                explicit,
            );
            tab.apply_language_choice(&language, detected);
            tab.apply_manual_bookmarks(&bookmarks);
        }
    }
    shell.tabs().changed();
    shell.schedule_state_after_change();
}
