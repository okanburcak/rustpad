//! GTK folder-browser side panel (T062).
//!
//! The panel shows one collapsible sidebar with a header (title, collapse,
//! refresh and hidden-files controls) and a flattened list of visible tree
//! rows. Directory expansion is lazy: clicking the disclosure arrow or a
//! directory row submits a background job to the shared bounded
//! [`JobScheduler`] and only the GTK main thread applies the result, so
//! expanding a very large directory never blocks the window or creates one
//! thread per directory. A generation counter discards stale results after a
//! refresh, root change or hidden-files toggle, while collapse, shared Cancel,
//! cancellation and rejected/evicted jobs clear pending loading UI state
//! without applying old results.
//!
//! Public methods are safe to call from tests and wiring on the GTK thread:
//! `expand_path`, `toggle_path`, `collapse_path`, `refresh`,
//! `reveal_active_file`, `set_include_hidden`, `open_in_tab`,
//! `open_selected`, and the collapsed-state helpers. Opening reports missing
//! paths, directories, special files and symlink loops without invoking the
//! open callback.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;

use crate::jobs::{JobError, JobHandle, JobId, JobOutcome, JobScheduler, JobSpec};
use crate::jobs_ui::JobsUi;

use super::model::{
    check_openable, list_directory_cancellable, normalize_absolute, DirectoryListing,
    EnumerationOptions, FolderModel, VisibleRow, WorkspaceError,
};

/// Callback used to open a validated file in an editor tab.
pub type OpenCallback = Rc<dyn Fn(&Path) -> Result<(), String>>;

struct PendingLoad {
    path: PathBuf,
    generation: u64,
    handle: JobHandle,
    receiver: mpsc::Receiver<Result<DirectoryListing, WorkspaceError>>,
    activity: Option<u64>,
    /// Whether the directory was already expanded before this load began.
    /// Cancelling a newly requested expansion restores the collapsed state;
    /// cancelling a refresh keeps existing expansion state.
    was_expanded: bool,
}

#[derive(Clone, Copy)]
enum PendingCleanup {
    /// Leave the model untouched (used when the model was already reset).
    LeaveModel,
    /// Clear only the loading flag for the pending paths.
    ClearLoading,
    /// Clear loading and collapse expansions that were only pending.
    RestoreExpanded,
}

struct Inner {
    root_widget: gtk::Box,
    header: gtk::Box,
    title: gtk::Label,
    collapse_button: gtk::Button,
    refresh_button: gtk::Button,
    hidden_button: gtk::CheckButton,
    body_box: gtk::Box,
    body: gtk::ScrolledWindow,
    list: gtk::ListBox,
    status: gtk::Label,
    model: RefCell<FolderModel>,
    collapsed: Cell<bool>,
    open: RefCell<Option<OpenCallback>>,
    rows: RefCell<Vec<(PathBuf, gtk::ListBoxRow)>>,
    generation: Cell<u64>,
    updating_selection: Cell<bool>,
    scheduler: JobScheduler,
    jobs_ui: Option<JobsUi>,
    pending: RefCell<HashMap<JobId, PendingLoad>>,
    poll_running: Cell<bool>,
}

/// Cheap to clone; clones share the same widgets and model.
#[derive(Clone)]
pub struct WorkspacePanel {
    inner: Rc<Inner>,
}

impl WorkspacePanel {
    /// Create a folder panel rooted at `root` with default enumeration bounds
    /// and its own bounded job scheduler. The initial directory load is
    /// scheduled asynchronously.
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self::with_options(root, EnumerationOptions::default())
    }

    /// Standalone constructor with explicit enumeration bounds. The panel owns
    /// a default bounded [`JobScheduler`] so callers that do not install the
    /// performance wiring still get bounded background work.
    pub fn with_options(root: impl AsRef<Path>, options: EnumerationOptions) -> Self {
        let scheduler = JobScheduler::with_defaults();
        Self::with_scheduler_and_jobs(root, options, scheduler, None)
    }

    /// Construct a panel sharing an existing bounded scheduler (without a
    /// shared JobsUi activity sink).
    pub fn with_scheduler(
        root: impl AsRef<Path>,
        options: EnumerationOptions,
        scheduler: JobScheduler,
    ) -> Self {
        Self::with_scheduler_and_jobs(root, options, scheduler, None)
    }

    /// Construct a panel backed by `scheduler`, optionally routing its loading
    /// activities through the shared [`JobsUi`].
    pub fn with_scheduler_and_jobs(
        root: impl AsRef<Path>,
        options: EnumerationOptions,
        scheduler: JobScheduler,
        jobs_ui: Option<JobsUi>,
    ) -> Self {
        let root_path = root.as_ref().to_path_buf();
        let model = FolderModel::with_options(&root_path, options);
        let display_root = model.root().to_path_buf();

        let root_widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root_widget.add_css_class("rustpad-workspace");
        root_widget.set_size_request(240, -1);
        root_widget.set_vexpand(true);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        header.add_css_class("rustpad-workspace-header");
        let collapse_button = gtk::Button::with_label("◀");
        collapse_button.set_tooltip_text(Some("Collapse folder panel"));
        collapse_button.add_css_class("flat");
        collapse_button.set_focus_on_click(false);

        let root_name = display_root
            .file_name()
            .filter(|name| !name.is_empty())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| display_root.display().to_string());
        let title = gtk::Label::new(Some(&root_name));
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.set_tooltip_text(Some(&display_root.display().to_string()));

        let refresh_button = gtk::Button::builder()
            .icon_name("view-refresh-symbolic")
            .tooltip_text("Refresh folder")
            .has_frame(false)
            .focus_on_click(false)
            .build();

        let hidden_button = gtk::CheckButton::with_label("Hidden");
        hidden_button.set_tooltip_text(Some("Show hidden files"));
        hidden_button.set_active(model.include_hidden());

        header.append(&collapse_button);
        header.append(&title);
        header.append(&refresh_button);
        header.append(&hidden_button);

        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Single);
        list.set_activate_on_single_click(false);
        list.add_css_class("rustpad-workspace-list");

        let body = gtk::ScrolledWindow::new();
        body.set_vexpand(true);
        body.set_hscrollbar_policy(gtk::PolicyType::Never);
        body.set_child(Some(&list));

        let status = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .focusable(false)
            .build();
        status.add_css_class("rustpad-workspace-status");

        let body_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body_box.set_vexpand(true);
        body_box.append(&body);
        body_box.append(&status);

        root_widget.append(&header);
        root_widget.append(&body_box);

        let inner = Rc::new(Inner {
            root_widget,
            header,
            title,
            collapse_button,
            refresh_button,
            hidden_button,
            body_box,
            body,
            list,
            status,
            model: RefCell::new(model),
            collapsed: Cell::new(false),
            open: RefCell::new(None),
            rows: RefCell::new(Vec::new()),
            generation: Cell::new(0),
            updating_selection: Cell::new(false),
            scheduler,
            jobs_ui,
            pending: RefCell::new(HashMap::new()),
            poll_running: Cell::new(false),
        });
        let panel = Self { inner };

        let weak = Rc::downgrade(&panel.inner);
        panel.inner.collapse_button.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let panel = WorkspacePanel { inner };
                panel.set_collapsed(!panel.is_collapsed());
            }
        });

        let weak = Rc::downgrade(&panel.inner);
        panel.inner.refresh_button.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                WorkspacePanel { inner }.refresh();
            }
        });

        let weak = Rc::downgrade(&panel.inner);
        panel.inner.hidden_button.connect_toggled(move |button| {
            if let Some(inner) = weak.upgrade() {
                let panel = WorkspacePanel { inner };
                panel.set_include_hidden(button.is_active());
            }
        });

        let weak = Rc::downgrade(&panel.inner);
        panel.inner.list.connect_row_activated(move |_, row| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let panel = WorkspacePanel { inner };
            if let Some(path) = panel.path_for_row(row) {
                let _ = panel.activate_path(&path);
            }
        });

        let weak = Rc::downgrade(&panel.inner);
        panel.inner.list.connect_row_selected(move |_, row| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let panel = WorkspacePanel { inner };
            if panel.inner.updating_selection.get() {
                return;
            }
            let selected = row.and_then(|row| panel.path_for_row(row));
            panel.inner.model.borrow_mut().select(selected.as_deref());
        });

        let _ = panel.expand_path(&root_path);
        panel
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.inner.root_widget
    }

    pub fn header(&self) -> &gtk::Box {
        &self.inner.header
    }

    pub fn title_label(&self) -> &gtk::Label {
        &self.inner.title
    }

    pub fn scroller(&self) -> &gtk::ScrolledWindow {
        &self.inner.body
    }

    pub fn is_body_visible(&self) -> bool {
        self.inner.body_box.is_visible()
    }

    pub fn list_box(&self) -> &gtk::ListBox {
        &self.inner.list
    }

    pub fn collapse_button(&self) -> &gtk::Button {
        &self.inner.collapse_button
    }

    pub fn refresh_button(&self) -> &gtk::Button {
        &self.inner.refresh_button
    }

    pub fn hidden_button(&self) -> &gtk::CheckButton {
        &self.inner.hidden_button
    }

    pub fn status_text(&self) -> String {
        self.inner.status.text().to_string()
    }

    /// The bounded scheduler used for directory listing jobs.
    pub fn scheduler(&self) -> &JobScheduler {
        &self.inner.scheduler
    }

    /// The shared activity sink, when installed by the performance wiring.
    pub fn jobs_ui(&self) -> Option<&JobsUi> {
        self.inner.jobs_ui.as_ref()
    }

    /// Number of directory loads currently tracked as pending.
    pub fn pending_count(&self) -> usize {
        self.inner.pending.borrow().len()
    }

    /// Read access to the GTK-independent model, mirroring the results panel's
    /// `with_model` helper used by tests.
    pub fn with_model<R>(&self, read: impl FnOnce(&FolderModel) -> R) -> R {
        read(&self.inner.model.borrow())
    }

    pub fn root(&self) -> PathBuf {
        self.inner.model.borrow().root().to_path_buf()
    }

    /// Point the panel at a different folder. Validates the directory, clears
    /// the old tree and loads the new root off the GTK thread.
    pub fn set_root(&self, root: impl AsRef<Path>) -> Result<(), WorkspaceError> {
        {
            let mut model = self.inner.model.borrow_mut();
            model.set_root(root)?;
        }
        // The old model was already discarded; cancel old jobs and release
        // their activities without touching the new model.
        let _ = self.cancel_pending_where(|_| true, PendingCleanup::LeaveModel);
        self.inner
            .generation
            .set(self.inner.generation.get().wrapping_add(1));
        let generation = self.inner.generation.get();
        let root_path = self.inner.model.borrow().root().to_path_buf();
        let root_name = root_path
            .file_name()
            .filter(|name| !name.is_empty())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| root_path.display().to_string());
        self.inner.title.set_text(&root_name);
        self.inner
            .title
            .set_tooltip_text(Some(&root_path.display().to_string()));
        let started = {
            let mut model = self.inner.model.borrow_mut();
            model.begin_load(&root_path).ok()
        };
        self.render();
        if let Some(path) = started {
            self.spawn_load(path, generation, true);
        }
        Ok(())
    }

    pub fn visible_paths(&self) -> Vec<PathBuf> {
        self.inner
            .model
            .borrow()
            .visible_rows()
            .into_iter()
            .map(|row| row.path)
            .collect()
    }

    pub fn visible_rows(&self) -> Vec<VisibleRow> {
        self.inner.model.borrow().visible_rows()
    }

    pub fn expanded_paths(&self) -> Vec<PathBuf> {
        self.inner.model.borrow().expanded_directories()
    }

    pub fn selected_path(&self) -> Option<PathBuf> {
        self.inner.model.borrow().selected().map(Path::to_path_buf)
    }

    pub fn is_loading(&self, path: &Path) -> bool {
        self.inner.model.borrow().is_loading(path)
    }

    pub fn is_expanded(&self, path: &Path) -> bool {
        self.inner.model.borrow().is_expanded(path)
    }

    pub fn include_hidden(&self) -> bool {
        self.inner.model.borrow().include_hidden()
    }

    pub fn is_collapsed(&self) -> bool {
        self.inner.collapsed.get()
    }

    pub fn set_collapsed(&self, collapsed: bool) {
        if collapsed {
            // Hiding the panel cancels pending listings so late results cannot
            // silently rebuild the hidden tree or leave tracked work active.
            let _ = self.cancel_all();
        }
        self.inner.collapsed.set(collapsed);
        self.inner.body_box.set_visible(!collapsed);
        self.inner
            .collapse_button
            .set_label(if collapsed { "▶" } else { "◀" });
        self.inner
            .collapse_button
            .set_tooltip_text(Some(if collapsed {
                "Show folder panel"
            } else {
                "Collapse folder panel"
            }));
    }

    pub fn toggle_collapsed(&self) {
        self.set_collapsed(!self.is_collapsed());
    }

    /// Install the callback used by `open_in_tab` (normally `Shell::open_path`).
    pub fn set_open_handler(&self, handler: impl Fn(&Path) -> Result<(), String> + 'static) {
        *self.inner.open.borrow_mut() = Some(Rc::new(handler));
    }

    /// Alias for [`WorkspacePanel::set_open_handler`].
    pub fn connect_open(&self, handler: impl Fn(&Path) -> Result<(), String> + 'static) {
        self.set_open_handler(handler);
    }

    fn path_for_row(&self, row: &gtk::ListBoxRow) -> Option<PathBuf> {
        self.inner
            .rows
            .borrow()
            .iter()
            .find(|(_, candidate)| candidate == row)
            .map(|(path, _)| path.clone())
    }

    fn set_status_text(&self, text: impl Into<String>, error: bool) {
        let text = text.into();
        self.inner.status.set_text(&text);
        self.inner
            .status
            .set_tooltip_text(if text.is_empty() { None } else { Some(&text) });
        if error {
            self.inner.status.add_css_class("error");
        } else {
            self.inner.status.remove_css_class("error");
        }
    }

    fn set_error(&self, text: impl Into<String>) {
        self.set_status_text(text, true);
    }

    fn set_info(&self, text: impl Into<String>) {
        self.set_status_text(text, false);
    }

    fn render(&self) {
        let (rows, selected, loading, root_error, root_path) = {
            let model = self.inner.model.borrow();
            (
                model.visible_rows(),
                model.selected().map(Path::to_path_buf),
                model.is_any_loading(),
                model.root_error(),
                model.root().to_path_buf(),
            )
        };

        self.inner.updating_selection.set(true);
        for (_, row) in self.inner.rows.borrow_mut().drain(..) {
            self.inner.list.remove(&row);
        }
        while let Some(child) = self.inner.list.first_child() {
            self.inner.list.remove(&child);
        }

        let mut rendered_rows = Vec::new();
        for row in rows {
            let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            hbox.set_margin_start(4 + (row.depth as i32) * 12);

            if row.kind.is_expandable() {
                let arrow = gtk::Button::with_label(if row.expanded { "▾" } else { "▸" });
                arrow.add_css_class("flat");
                arrow.set_focus_on_click(false);
                arrow.set_tooltip_text(Some(if row.expanded {
                    "Collapse folder"
                } else {
                    "Expand folder"
                }));
                let weak = Rc::downgrade(&self.inner);
                let path = row.path.clone();
                arrow.connect_clicked(move |_| {
                    if let Some(inner) = weak.upgrade() {
                        let _ = WorkspacePanel { inner }.toggle_path(&path);
                    }
                });
                hbox.append(&arrow);
            } else {
                let spacer = gtk::Label::new(Some(" "));
                spacer.set_width_chars(1);
                hbox.append(&spacer);
            }

            let mut text = row.name.clone();
            if row.loading {
                text.push_str(" …");
            }
            if let Some(error) = &row.error {
                text = format!("{} ({error})", row.name);
            }
            let label = gtk::Label::new(Some(&text));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let tooltip = match &row.error {
                Some(error) => format!("{}: {error}", row.path.display()),
                None => row.path.display().to_string(),
            };
            label.set_tooltip_text(Some(&tooltip));
            hbox.append(&label);

            let list_row = gtk::ListBoxRow::new();
            list_row.set_child(Some(&hbox));
            list_row.set_tooltip_text(Some(&tooltip));
            if row.error.is_some() {
                list_row.add_css_class("error");
            }
            self.inner.list.append(&list_row);
            rendered_rows.push((row.path.clone(), list_row));
        }

        let selected_row = selected.and_then(|path| {
            rendered_rows
                .iter()
                .find(|(candidate, _)| *candidate == path)
                .map(|(_, row)| row)
        });
        if let Some(row) = selected_row {
            self.inner.list.select_row(Some(row));
        }
        *self.inner.rows.borrow_mut() = rendered_rows;
        self.inner.updating_selection.set(false);

        if let Some(error) = root_error {
            self.set_status_text(format!("{}: {error}", root_path.display()), true);
        } else if loading {
            self.set_status_text("Loading…", false);
        } else if self.inner.status.text().as_str() == "Loading…" {
            self.set_status_text("", false);
        }
    }

    /// Asynchronously load and expand one directory. Returns as soon as the
    /// bounded scheduler has accepted the job; the result is applied on the GTK
    /// thread by a short timeout poll.
    pub fn expand_path(&self, path: &Path) -> Result<(), WorkspaceError> {
        if self.inner.model.borrow().is_loading(path) {
            return Ok(());
        }
        let was_expanded = self.inner.model.borrow().is_expanded(path);
        let normalized = {
            let mut model = self.inner.model.borrow_mut();
            model.begin_load(path)?
        };
        self.render();
        let generation = self.inner.generation.get();
        self.spawn_load(normalized, generation, was_expanded);
        Ok(())
    }

    /// Toggle a directory row. Expanding is asynchronous; collapsing updates
    /// cached rows immediately.
    pub fn toggle_path(&self, path: &Path) -> Result<(), WorkspaceError> {
        let (expanded, root) = {
            let model = self.inner.model.borrow();
            (model.is_expanded(path), model.root().to_path_buf())
        };
        let normalized = normalize_absolute(path);
        if expanded && normalized != root {
            self.collapse_path(&normalized);
            Ok(())
        } else {
            self.expand_path(path)
        }
    }

    pub fn collapse_path(&self, path: &Path) {
        let normalized = normalize_absolute(path);
        let _ = self.cancel_pending_where(
            |pending| pending.path == normalized || pending.path.starts_with(&normalized),
            PendingCleanup::RestoreExpanded,
        );
        self.inner.model.borrow_mut().collapse(&normalized);
        self.render();
    }

    fn begin_activity(&self, path: &Path) -> Option<u64> {
        let ui = self.inner.jobs_ui.as_ref()?;
        let id = ui.allocate_id();
        let name = path
            .file_name()
            .filter(|name| !name.is_empty())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        ui.begin_secondary_activity(id, format!("Loading folder {name}"));
        Some(id)
    }

    fn finish_activity(&self, id: Option<u64>) {
        if let (Some(id), Some(ui)) = (id, self.inner.jobs_ui.as_ref()) {
            ui.finish_activity(id);
        }
    }

    fn take_pending(&self, mut select: impl FnMut(&PendingLoad) -> bool) -> Vec<PendingLoad> {
        let ids: Vec<JobId> = self
            .inner
            .pending
            .borrow()
            .iter()
            .filter(|(_, pending)| select(pending))
            .map(|(id, _)| *id)
            .collect();
        let mut removed = Vec::new();
        for id in ids {
            let pending = self.inner.pending.borrow_mut().remove(&id);
            if let Some(pending) = pending {
                let _ = self.inner.scheduler.cancel(id);
                removed.push(pending);
            }
        }
        removed
    }

    fn cleanup_pending(&self, removed: Vec<PendingLoad>, cleanup: PendingCleanup) -> bool {
        if removed.is_empty() {
            return false;
        }
        for pending in &removed {
            self.finish_activity(pending.activity);
        }
        if matches!(cleanup, PendingCleanup::LeaveModel) {
            return true;
        }
        let still_pending: Vec<PathBuf> = self
            .inner
            .pending
            .borrow()
            .values()
            .map(|pending| pending.path.clone())
            .collect();
        let mut model = self.inner.model.borrow_mut();
        for pending in &removed {
            if still_pending.iter().any(|path| path == &pending.path) {
                continue;
            }
            if model.is_loading(&pending.path) {
                model.clear_loading(&pending.path);
            }
            if matches!(cleanup, PendingCleanup::RestoreExpanded) && !pending.was_expanded {
                model.collapse(&pending.path);
            }
        }
        true
    }

    fn cancel_pending_where(
        &self,
        select: impl FnMut(&PendingLoad) -> bool,
        cleanup: PendingCleanup,
    ) -> bool {
        let removed = self.take_pending(select);
        self.cleanup_pending(removed, cleanup)
    }

    /// Cancel every pending folder listing, clear loading UI state and finish
    /// the matching shared JobsUi activities. Late results are discarded.
    pub fn cancel_all(&self) -> bool {
        let had_pending = self.cancel_pending_where(|_| true, PendingCleanup::RestoreExpanded);
        if had_pending {
            self.render();
        }
        had_pending
    }

    fn spawn_load(&self, path: PathBuf, generation: u64, was_expanded: bool) {
        let options = self.inner.model.borrow().options().clone();
        let (sender, receiver) = mpsc::channel::<Result<DirectoryListing, WorkspaceError>>();
        let worker_path = path.clone();
        let name = path
            .file_name()
            .filter(|name| !name.is_empty())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let submitted = self.inner.scheduler.submit(
            JobSpec::background(format!("List folder {name}")),
            move |ctx| {
                if ctx.is_cancelled() {
                    return Err(JobError::Cancelled);
                }
                let result = list_directory_cancellable(&worker_path, &options, ctx.cancellation());
                match result {
                    Ok(listing) => {
                        let _ = sender.send(Ok(listing));
                        Ok(())
                    }
                    Err(WorkspaceError::Cancelled) => Err(JobError::Cancelled),
                    Err(error) => {
                        let _ = sender.send(Err(error));
                        Ok(())
                    }
                }
            },
        );
        match submitted {
            Ok(handle) => {
                let activity = self.begin_activity(&path);
                self.inner.pending.borrow_mut().insert(
                    handle.id(),
                    PendingLoad {
                        path,
                        generation,
                        handle,
                        receiver,
                        activity,
                        was_expanded,
                    },
                );
                self.ensure_poll();
            }
            Err(error) => {
                let failure = WorkspaceError::Io {
                    path: path.clone(),
                    message: error.to_string(),
                };
                self.finish_load(path, generation, Err(failure));
            }
        }
    }

    fn ensure_poll(&self) {
        if self.inner.poll_running.replace(true) {
            return;
        }
        let weak = Rc::downgrade(&self.inner);
        let _ = glib::timeout_add_local(Duration::from_millis(10), move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let panel = WorkspacePanel { inner };
            panel.drain_pending();
            if panel.inner.pending.borrow().is_empty() {
                panel.inner.poll_running.set(false);
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    fn drain_pending(&self) {
        let ready: Vec<JobId> = self
            .inner
            .pending
            .borrow()
            .iter()
            .filter_map(|(id, pending)| {
                (pending.handle.is_finished() || pending.handle.is_cancelled()).then_some(*id)
            })
            .collect();
        for id in ready {
            let pending = self.inner.pending.borrow_mut().remove(&id);
            if let Some(pending) = pending {
                self.handle_finished(pending);
            }
        }
    }

    fn handle_finished(&self, pending: PendingLoad) {
        let outcome = pending.handle.outcome();
        self.finish_activity(pending.activity);
        match outcome {
            Some(JobOutcome::Completed) => {
                if pending.handle.is_cancelled() {
                    self.settle_pending_cancel(&pending);
                    return;
                }
                match pending.receiver.try_recv() {
                    Ok(Ok(listing)) => self.apply_loaded(&pending, Ok(listing)),
                    Ok(Err(WorkspaceError::Cancelled)) => self.settle_pending_cancel(&pending),
                    Ok(Err(error)) => self.apply_loaded(&pending, Err(error)),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        let message = "folder listing worker stopped unexpectedly".to_owned();
                        self.apply_loaded(
                            &pending,
                            Err(WorkspaceError::Io {
                                path: pending.path.clone(),
                                message,
                            }),
                        );
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        let message = "folder listing finished without a result".to_owned();
                        self.apply_loaded(
                            &pending,
                            Err(WorkspaceError::Io {
                                path: pending.path.clone(),
                                message,
                            }),
                        );
                    }
                }
            }
            Some(JobOutcome::Cancelled) | Some(JobOutcome::Superseded) => {
                self.settle_pending_cancel(&pending);
            }
            Some(JobOutcome::Rejected(reason)) => {
                self.settle_pending_error(&pending, reason);
            }
            Some(JobOutcome::Failed(reason)) => {
                self.settle_pending_error(&pending, reason);
            }
            None => {
                if pending.handle.is_cancelled() {
                    self.settle_pending_cancel(&pending);
                } else {
                    self.settle_pending_error(
                        &pending,
                        "folder listing worker stopped unexpectedly".to_owned(),
                    );
                }
            }
        }
    }

    fn settle_pending_cancel(&self, pending: &PendingLoad) {
        if pending.generation != self.inner.generation.get() {
            return;
        }
        let newer = self
            .inner
            .pending
            .borrow()
            .values()
            .any(|other| other.path == pending.path);
        if newer {
            return;
        }
        {
            let mut model = self.inner.model.borrow_mut();
            if model.is_loading(&pending.path) {
                model.clear_loading(&pending.path);
            }
            if !pending.was_expanded {
                model.collapse(&pending.path);
            }
        }
        self.render();
    }

    fn settle_pending_error(&self, pending: &PendingLoad, message: String) {
        if pending.generation != self.inner.generation.get() {
            return;
        }
        let newer = self
            .inner
            .pending
            .borrow()
            .values()
            .any(|other| other.path == pending.path);
        if newer {
            return;
        }
        if !self.inner.model.borrow().is_loading(&pending.path) {
            return;
        }
        self.finish_load(
            pending.path.clone(),
            pending.generation,
            Err(WorkspaceError::Io {
                path: pending.path.clone(),
                message,
            }),
        );
    }

    fn apply_loaded(
        &self,
        pending: &PendingLoad,
        result: Result<DirectoryListing, WorkspaceError>,
    ) {
        if pending.generation != self.inner.generation.get() {
            return;
        }
        self.finish_load(pending.path.clone(), pending.generation, result);
    }

    fn finish_load(
        &self,
        path: PathBuf,
        generation: u64,
        result: Result<DirectoryListing, WorkspaceError>,
    ) {
        if self.inner.generation.get() != generation {
            return;
        }
        let cancelled = matches!(result, Err(WorkspaceError::Cancelled));
        let error_text = if cancelled {
            None
        } else {
            result.as_ref().err().map(ToString::to_string)
        };
        {
            let mut model = self.inner.model.borrow_mut();
            if !model.is_loading(&path) {
                return;
            }
            if cancelled {
                model.clear_loading(&path);
            } else {
                let _ = model.apply_load(&path, result);
            }
        }
        self.render();
        if let Some(error) = error_text {
            self.set_error(format!("{}: {error}", path.display()));
        }
    }

    /// Reload the root and every currently expanded directory from disk.
    pub fn refresh(&self) {
        let dirs = self.inner.model.borrow().expanded_directories();
        self.inner
            .generation
            .set(self.inner.generation.get().wrapping_add(1));
        let generation = self.inner.generation.get();
        let _ = self.cancel_pending_where(|_| true, PendingCleanup::ClearLoading);
        let started = {
            let mut model = self.inner.model.borrow_mut();
            model.invalidate();
            dirs.into_iter()
                .filter_map(|directory| model.begin_load(&directory).ok())
                .collect::<Vec<_>>()
        };
        self.render();
        for path in started {
            self.spawn_load(path, generation, true);
        }
    }

    /// Show or hide dot-files. Turning hidden files on reloads the expanded
    /// directories in the background; turning them off filters cached rows
    /// immediately.
    pub fn set_include_hidden(&self, include_hidden: bool) {
        if self.inner.model.borrow().include_hidden() == include_hidden {
            self.inner.hidden_button.set_active(include_hidden);
            return;
        }
        let dirs = self.inner.model.borrow().expanded_directories();
        self.inner
            .model
            .borrow_mut()
            .set_include_hidden_lazy(include_hidden);
        self.inner.hidden_button.set_active(include_hidden);
        if include_hidden {
            self.inner
                .generation
                .set(self.inner.generation.get().wrapping_add(1));
            let generation = self.inner.generation.get();
            let _ = self.cancel_pending_where(|_| true, PendingCleanup::LeaveModel);
            let started = {
                let mut model = self.inner.model.borrow_mut();
                dirs.into_iter()
                    .filter_map(|directory| model.begin_load(&directory).ok())
                    .collect::<Vec<_>>()
            };
            self.render();
            for path in started {
                self.spawn_load(path, generation, true);
            }
        } else {
            self.render();
        }
    }

    pub fn toggle_hidden(&self) {
        self.set_include_hidden(!self.include_hidden());
    }

    /// Expand the panel and every ancestor of `path`, then select its row.
    /// Paths outside the workspace or missing entries leave the selection
    /// unchanged and report an error.
    pub fn reveal_active_file(&self, path: &Path) -> Result<(), WorkspaceError> {
        let result = self.inner.model.borrow_mut().reveal(path);
        match result {
            Ok(()) => {
                self.set_collapsed(false);
                self.render();
                self.set_info(format!("Revealed {}", path.display()));
                Ok(())
            }
            Err(error) => {
                self.set_error(format!("Could not reveal {}: {error}", path.display()));
                Err(error)
            }
        }
    }

    /// Validate and open one file through the installed callback.
    pub fn open_in_tab(&self, path: &Path) -> Result<(), String> {
        if let Err(error) = check_openable(path) {
            let message = match error {
                WorkspaceError::NotFound(_) => format!("File not found: {}", path.display()),
                WorkspaceError::NotDirectory(_) => {
                    format!("Path is a folder, not a file: {}", path.display())
                }
                other => format!("Cannot open {}: {other}", path.display()),
            };
            self.set_error(message.clone());
            return Err(message);
        }
        let Some(handler) = self.inner.open.borrow().clone() else {
            let message = format!("No tab opener is installed for {}", path.display());
            self.set_error(message.clone());
            return Err(message);
        };
        match handler(path) {
            Ok(()) => {
                self.set_info(format!("Opened {}", path.display()));
                self.inner.model.borrow_mut().select(Some(path));
                self.render();
                Ok(())
            }
            Err(error) => {
                let message = format!("Could not open {}: {error}", path.display());
                self.set_error(message.clone());
                Err(message)
            }
        }
    }

    /// Activate a row: folders expand/collapse and files open in a tab.
    pub fn activate_path(&self, path: &Path) -> Result<(), String> {
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => self.toggle_path(path).map_err(|error| {
                let message = format!("Could not open {}: {error}", path.display());
                self.set_error(message.clone());
                message
            }),
            _ => self.open_in_tab(path),
        }
    }

    pub fn open_selected(&self) -> Result<(), String> {
        let Some(path) = self.selected_path() else {
            let message = "No file selected".to_owned();
            self.set_error(message.clone());
            return Err(message);
        };
        self.activate_path(&path)
    }

    /// Test helper: dismiss any status text manually.
    pub fn clear_status(&self) {
        self.set_status_text("", false);
    }
}
