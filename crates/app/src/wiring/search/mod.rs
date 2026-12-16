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
//!   then hands that same preview (paths and fingerprints) to the injectable
//!   [`FolderWriter`]. Editor tabs are insensitive during the write.
//! * Escape in the dialog (and every completed jump) returns keyboard focus
//!   to the tab and selection of the last match.

mod service;
mod writer;

#[cfg(test)]
mod tests;

pub use service::{
    combined_edit, current_range, document_hit, find_all_hits, find_step, replace_all_step,
    replace_in_open_tabs, replace_one_step, search_error, OpenTabsReplace, Step,
};
pub use writer::{BackupWriter, FileWriteReport, FileWriteStatus, FolderWriter};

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
use rustpad_search::in_files::{InFilesRequest, InFilesService, SearchEvent};
use rustpad_search::literal::Direction;
use rustpad_search::open_tabs::{
    search_open_tabs_batched, TabSnapshot, TabTransactions, DEFAULT_BATCH_SIZE,
};
use rustpad_search::replace_document::ReplaceScope;
use rustpad_search::walk::{self, WalkOptions};
use rustpad_search::{Cancellation, SearchError, SearchHit, SearchScope};
use rustpad_storage::files::FileState;

use crate::find_dialog::{
    Field, FindAction, FindContext, FindDialog, FindOutcome, FindRequest, ScopeKind, SearchService,
    StatusKind as DialogStatus,
};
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
        let heading = gtk::Label::new(Some(&format!(
            "Replace “{}” with “{}” in the selected files. A backup of every changed file is kept.",
            preview.query().text,
            preview.replacement()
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
}

impl ResultActivator for ShellActivator {
    fn document(&self, id: DocumentId) -> Option<LiveTarget> {
        let tab = self.shell.upgrade()?.tabs().tab(id)?;
        Some(LiveTarget {
            version: tab.engine().version(),
            text: tab.engine().text(),
        })
    }

    fn open_file(&self, path: &Path) -> Result<LiveTarget, String> {
        let shell = self
            .shell
            .upgrade()
            .ok_or_else(|| "the window was closed".to_owned())?;
        let tab = match tab_for_path(&shell, path) {
            Some(tab) => tab,
            None => shell.open_path(path)?,
        };
        Ok(LiveTarget {
            version: tab.engine().version(),
            text: tab.engine().text(),
        })
    }

    fn reveal(&self, version: Version, range: Range<usize>) {
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        let Some(tab) = shell.tabs().tab(version.document) else {
            return;
        };
        if tab.engine().version() != version {
            return;
        }
        shell.show_tab(&tab);
        if tab.engine().select(range.clone()).is_ok() {
            scroll_to_cursor(&tab);
            *self.last.borrow_mut() = Some(LastMatch {
                document: version.document,
                version,
                range,
            });
        }
        shell.focus_editor();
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
        tab.engine().replace(expected, edit)
    }
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The open tab showing `path`, compared by canonical path.
fn tab_for_path(shell: &Shell, path: &Path) -> Option<Rc<Tab>> {
    let key = canonical(path);
    shell
        .tabs()
        .tabs()
        .into_iter()
        .find(|tab| tab.path().is_some_and(|own| canonical(&own) == key))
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
            })
        })
        .collect()
}

pub struct SearchWiring {
    shell: Weak<Shell>,
    dialog: Rc<FindDialog>,
    panel: ResultsPanel,
    in_files: InFilesService,
    writer: RefCell<Rc<dyn FolderWriter>>,
    scope_marks: RefCell<Option<ScopeMarks>>,
    last_match: Rc<RefCell<Option<LastMatch>>>,
    origin: Cell<Option<DocumentId>>,
    generation: Cell<u64>,
    active: RefCell<Option<Cancellation>>,
    skipped: Cell<usize>,
    confirmation: RefCell<Option<Rc<FolderConfirmation>>>,
    last_reports: RefCell<Vec<FileWriteReport>>,
}

/// Install search with the default [`BackupWriter`].
pub fn install_search(shell: &Rc<Shell>) -> Rc<SearchWiring> {
    install_search_with(shell, Rc::new(BackupWriter::in_temp_dir()))
}

/// Install search with an injected final writer. Installing twice keeps the
/// first wiring and only replaces its writer.
pub fn install_search_with(shell: &Rc<Shell>, writer: Rc<dyn FolderWriter>) -> Rc<SearchWiring> {
    if let Some(existing) = shell.search() {
        existing.set_writer(writer);
        return existing;
    }
    let last_match = Rc::new(RefCell::new(None));
    let placeholder: SearchService = Rc::new(|_: &FindRequest| Err(SearchError::Cancelled));
    let dialog = FindDialog::new(placeholder);
    dialog.widget().set_visible(false);
    let panel = ResultsPanel::new(Rc::new(ShellActivator {
        shell: Rc::downgrade(shell),
        last: last_match.clone(),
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
        in_files: InFilesService::new(),
        writer: RefCell::new(writer),
        scope_marks: RefCell::default(),
        last_match,
        origin: Cell::new(None),
        generation: Cell::new(0),
        active: RefCell::default(),
        skipped: Cell::new(0),
        confirmation: RefCell::default(),
        last_reports: RefCell::default(),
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
            wiring.in_files.cancel();
        }
    });
    wiring.install_handlers(shell);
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

    /// Replace the final folder writer.
    pub fn set_writer(&self, writer: Rc<dyn FolderWriter>) {
        *self.writer.borrow_mut() = writer;
    }

    /// The pending folder-write confirmation, if any.
    pub fn confirmation(&self) -> Option<Rc<FolderConfirmation>> {
        self.confirmation.borrow().clone()
    }

    /// Per-file statuses of the last confirmed folder write.
    pub fn last_write_reports(&self) -> Vec<FileWriteReport> {
        self.last_reports.borrow().clone()
    }

    pub fn last_match(&self) -> Option<LastMatch> {
        self.last_match.borrow().clone()
    }

    /// Whether a background search or preview is running.
    pub fn is_busy(&self) -> bool {
        self.active.borrow().is_some()
    }

    fn install_handlers(self: &Rc<Self>, shell: &Shell) {
        let actions: [(&str, fn(&Rc<SearchWiring>)); 5] = [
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
                        run(&wiring);
                    }
                }),
            );
        }
    }

    fn marks_for(&self, document: DocumentId) -> bool {
        self.scope_marks
            .borrow()
            .as_ref()
            .is_some_and(|marks| marks.document == document)
    }

    /// Show the dialog for the current tab.
    pub fn open(self: &Rc<Self>, mode: OpenMode) {
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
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
            }) && self.marks_for(tab.id());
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
            has_scope = self.marks_for(tab.id());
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

    fn replace_scope(&self, tab: &Tab, scope: &SearchScope) -> Result<ReplaceScope, SearchError> {
        match scope {
            SearchScope::Selection => {
                let marks = self.scope_marks.borrow();
                let marks = marks
                    .as_ref()
                    .filter(|marks| marks.document == tab.id())
                    .ok_or(SearchError::InvalidScope)?;
                let range = marks
                    .range(&tab.engine().text())
                    .ok_or(SearchError::InvalidScope)?;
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
        let scope = self.replace_scope(&tab, &request.scope)?;
        let engine: &dyn EditorEngine = tab.engine();
        let query = &request.query;
        let replacement = request.replacement.as_deref().unwrap_or("");
        let step = match request.action {
            FindAction::FindNext => find_step(engine, query, &scope, Direction::Forward)?,
            FindAction::FindPrevious => find_step(engine, query, &scope, Direction::Backward)?,
            FindAction::Replace => replace_one_step(engine, query, replacement, &scope)?,
            FindAction::ReplaceAll => replace_all_step(engine, query, replacement, &scope)?,
            FindAction::FindAll => {
                let hits = find_all_hits(engine, query, &scope)?;
                let matches = hits.len();
                self.publish_hits(hits);
                return Ok(FindOutcome::Listed { matches });
            }
        };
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
        let previous = self.active.borrow_mut().take();
        if let Some(previous) = previous {
            previous.cancel();
        }
        self.in_files.cancel();
        let pending = self.confirmation.borrow_mut().take();
        if let Some(pending) = pending {
            close_window(&pending.window);
        }
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.skipped.set(0);
        let token = Cancellation::default();
        *self.active.borrow_mut() = Some(token.clone());
        (generation, token)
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
        let snapshots = tab_snapshots(shell);
        let query = request.query.clone();
        let (sender, receiver) = mpsc::channel();
        thread::Builder::new()
            .name("rustpad-open-tabs-search".into())
            .spawn(move || {
                let result = search_open_tabs_batched(
                    &snapshots,
                    &query,
                    &token,
                    DEFAULT_BATCH_SIZE,
                    &mut |progress| {
                        let _ = sender.send(WorkerMsg::Progress {
                            searched: progress.searched_tabs,
                            total: Some(progress.total_tabs),
                        });
                        if !progress.hits.is_empty() {
                            let _ = sender.send(WorkerMsg::Hits(progress.hits));
                        }
                    },
                );
                let _ = sender.send(WorkerMsg::Finished(
                    result.map(|results| results.total_matches()),
                ));
            })
            .map_err(|_| SearchError::Cancelled)?;
        self.poll(generation, run, request.id, receiver);
        Ok(FindOutcome::Started)
    }

    fn replace_open_tabs(
        &self,
        shell: &Shell,
        request: &FindRequest,
    ) -> Result<FindOutcome, SearchError> {
        let snapshots = tab_snapshots(shell);
        let host = LiveTabs(self.shell.clone());
        let replacement = request.replacement.as_deref().unwrap_or("");
        let result = replace_in_open_tabs(&snapshots, &request.query, replacement, &host)?;
        let rejected = result.rejected();
        if rejected > 0 {
            shell.show_status(
                StatusKind::Error,
                format!(
                    "{rejected} tab(s) changed or closed during Replace All and were not edited"
                ),
            );
        }
        Ok(FindOutcome::Replaced {
            count: result.replaced,
        })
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
        let (sender, receiver) = mpsc::channel();
        // Dropping the handle does not stop the run; the panel's token does.
        let _ = self.in_files.start_with_cancellation(
            InFilesRequest::new(folder, request.query.clone()),
            token,
            move |event| {
                let message = match event {
                    SearchEvent::Progress { progress, .. } => WorkerMsg::Progress {
                        searched: progress.searched,
                        total: progress.total,
                    },
                    SearchEvent::Batch { hits, .. } => WorkerMsg::Hits(hits),
                    SearchEvent::Unsupported { .. } | SearchEvent::IoError { .. } => {
                        WorkerMsg::Skipped
                    }
                    SearchEvent::Finished { result, .. } => {
                        WorkerMsg::Finished(result.map(|summary| summary.matches))
                    }
                };
                let _ = sender.send(message);
            },
        );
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
            loop {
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
        });
    }

    fn finish_run(&self, run: RunId, request: u64, result: Result<usize, SearchError>) {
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
        let open = open_buffers(shell);
        let folder = folder.to_path_buf();
        let query = request.query.clone();
        let replacement = request.replacement.clone().unwrap_or_default();
        let (sender, receiver) = mpsc::channel();
        thread::Builder::new()
            .name("rustpad-replace-preview".into())
            .spawn(move || {
                let result = walk::walk([folder.as_path()], &WalkOptions::default(), &token)
                    .and_then(|walked| {
                        let files: Vec<PathBuf> = walked.paths().map(Path::to_path_buf).collect();
                        let request = PreviewRequest::new(query, replacement, files)
                            .with_root(folder.clone());
                        build_preview(&request, &open, &token)
                    });
                let _ = sender.send(result);
            })
            .map_err(|_| SearchError::Cancelled)?;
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
                    wiring.active.borrow_mut().take();
                    match result {
                        Ok(preview) => wiring.preview_ready(id, preview),
                        Err(error) => wiring.complete(id, Err(error)),
                    }
                    glib::ControlFlow::Break
                }
                Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(mpsc::TryRecvError::Disconnected) => {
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
                shell.show_status(
                    StatusKind::Info,
                    format!(
                        "No file changed; {} file(s) were excluded",
                        preview.excluded().len()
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
        let (preview, mut reports) = recheck_open_buffers(&shell, preview);
        let writer = self.writer.borrow().clone();
        // Editor actions stay disabled for the duration of the write.
        let notebook = shell.tabs().notebook().clone();
        notebook.set_sensitive(false);
        reports.extend(writer.write(&preview));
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
        self.restore_editor();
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
    let selected: Vec<(PathBuf, Option<Version>)> = preview
        .selected_files()
        .map(|file| (file.path().to_path_buf(), file.open_version()))
        .collect();
    let mut reports = Vec::new();
    for (path, open_version) in selected {
        let Some(tab) = tab_for_path(shell, &path) else {
            continue;
        };
        let reason = if tab.is_dirty() {
            Some("open with unsaved changes")
        } else if open_version.is_some_and(|version| version != tab.engine().version()) {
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

/// Reload clean tabs whose file was rewritten so they show the new text.
fn reload_written(shell: &Shell, reports: &[FileWriteReport]) {
    let store = shell.store();
    for report in reports.iter().filter(|r| r.written().is_some()) {
        let Some(tab) = tab_for_path(shell, &report.path) else {
            continue;
        };
        if tab.is_dirty() {
            continue;
        }
        let path = tab.path().unwrap_or_else(|| report.path.clone());
        if let Ok((state, text)) = FileState::open(store.as_ref(), &path) {
            tab.load_file(state, &text);
        }
    }
    shell.tabs().changed();
}
