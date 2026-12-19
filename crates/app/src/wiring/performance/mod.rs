//! T088 performance wiring: background loading, shared progress/cancellation,
//! per-tab rendering/edit budgets and the large-file policy.
//!
//! * Ordinary Open sizes route through the shared policy: small files stay
//!   immediate and focused, ordinary files above the synchronous limit use
//!   [`AsyncOpenService`] so reading/decoding never blocks the GTK thread, and
//!   files above the viewer threshold open in the bounded reader.
//!   Completion is checked against the target tab and operation id before the
//!   decoded document is installed with the exact synchronous save semantics.
//! * One [`JobsUi`] in the status area shows loading and search progress, a
//!   single Cancel button that stops all background work together, and the
//!   visible resource budgets.
//! * Every tab owns a [`RenderBudgetController`] so syntax highlighting,
//!   folding, wrapping and search overlays pause automatically on large files
//!   and restore when a small document is loaded again.
//! * Files above [`PerformancePolicy::large_file_bytes`] open in a clear
//!   read-only large-file policy mode. The mode is per-tab and loading new
//!   content clears it, so a later small file opens normally.
//! * Directory searches use [`PerformancePolicy::search_max_file_bytes`] and
//!   publish progress/cancellation through the same [`JobsUi`].

pub mod large;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use rustpad_editor::budgets::RenderBudgetController;
use rustpad_search::walk::DEFAULT_MAX_FILE_SIZE as DEFAULT_SEARCH_MAX_FILE_BYTES;
use rustpad_settings::config::PerformanceSettings;
use rustpad_storage::async_open::{
    AsyncOpenLimits, AsyncOpenService, OpenFailure, OpenPhase, OperationId, TabId,
};
use rustpad_storage::codec::Encoding as CodecEncoding;
use rustpad_storage::windows::DEFAULT_WINDOW_BYTES;

use crate::jobs::{JobBudget, JobScheduler};
use crate::jobs_ui::JobsUi;
use crate::ports::{DocumentId, StatusKind};
use crate::shell::{Shell, Tab};

/// Default threshold at which ordinary open switches to the read-only
/// large-file policy (8 MiB, matching the folder-search file limit).
pub const DEFAULT_LARGE_FILE_BYTES: u64 = DEFAULT_SEARCH_MAX_FILE_BYTES;

/// The single large-file viewer size check shared by every entry point that
/// could otherwise read a whole file: launch/Open/drop routing
/// (`Shell::large_view_applicable`), the asynchronous open worker start and
/// the GTK-thread file watcher/conflict path. Only file metadata is
/// inspected (`stat` never blocks on a FIFO and never reads content).
/// Returns the file length when `path` is a regular file strictly larger
/// than `threshold` bytes.
pub fn large_view_len(path: &Path, threshold: u64) -> Option<u64> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    (metadata.len() > threshold).then_some(metadata.len())
}

/// Visible budgets and policies used by the performance wiring. All limits
/// are stored normalized to positive values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerformancePolicy {
    pub job_budget: JobBudget,
    pub async_open: AsyncOpenLimits,
    /// Files strictly larger than this open read-only under the large-file
    /// policy and pause rendering features through the per-tab budget.
    pub large_file_bytes: u64,
    /// Files strictly larger than this are routed to the virtualized
    /// read-only large-file viewer before any complete file read.
    pub large_view_bytes: u64,
    /// Maximum file size a directory search reads; larger files are reported
    /// as unsupported `TooLarge` diagnostics instead of being loaded.
    pub search_max_file_bytes: u64,
    /// Bounded descriptor window size shown in the budget UI (used by the
    /// large-file viewer work).
    pub window_bytes: usize,
}

impl Default for PerformancePolicy {
    fn default() -> Self {
        Self {
            job_budget: JobBudget::default(),
            async_open: AsyncOpenLimits::default(),
            large_file_bytes: DEFAULT_LARGE_FILE_BYTES,
            large_view_bytes: DEFAULT_LARGE_FILE_BYTES,
            search_max_file_bytes: DEFAULT_SEARCH_MAX_FILE_BYTES,
            window_bytes: DEFAULT_WINDOW_BYTES,
        }
    }
}

impl PerformancePolicy {
    pub(crate) fn from_settings(settings: &PerformanceSettings) -> Self {
        let defaults = Self::default();
        let large_file_bytes = settings
            .large_file_threshold_bytes
            .min(defaults.async_open.max_file_bytes);
        Self {
            job_budget: JobBudget {
                max_workers: settings.max_workers,
                max_pending_jobs: settings.max_pending_jobs,
                max_queued_bytes: usize::try_from(settings.max_queued_bytes).unwrap_or(usize::MAX),
                ..defaults.job_budget
            },
            large_file_bytes,
            large_view_bytes: large_file_bytes,
            search_max_file_bytes: settings.search_max_file_bytes,
            window_bytes: usize::try_from(settings.window_bytes).unwrap_or(usize::MAX),
            ..defaults
        }
    }

    pub fn normalized(mut self) -> Self {
        self.job_budget = self.job_budget.normalized();
        // Single source of truth: the service's own normalization.
        self.async_open = self.async_open.normalized();
        self.large_file_bytes = self.large_file_bytes.max(1);
        self.large_view_bytes = self.large_view_bytes.max(1);
        self.search_max_file_bytes = self.search_max_file_bytes.max(1);
        self.window_bytes = self.window_bytes.max(1);
        // The async-open worker enforces the same viewer threshold as the
        // launch/Open/drop routing, so a file that grows or is replaced after
        // the initial stat can never decode into the editable buffer.
        self.async_open.large_view_bytes = self.large_view_bytes;
        self
    }

    /// True when a file of `bytes` bytes is governed by the read-only
    /// large-file policy.
    pub fn large_file_read_only(&self, bytes: u64) -> bool {
        bytes > self.large_file_bytes
    }

    /// True when a file of `bytes` bytes must open in the virtualized
    /// read-only large-file viewer instead of the editable buffer path.
    pub fn uses_large_viewer(&self, bytes: u64) -> bool {
        bytes > self.large_view_bytes
    }

    /// The length of `path` when it is a regular file that must use the
    /// large-file viewer under this policy. See [`large_view_len`].
    pub fn large_view_len(&self, path: &Path) -> Option<u64> {
        large_view_len(path, self.large_view_bytes)
    }

    /// Large-file viewer configuration derived from the visible policy.
    pub fn large_view_config(&self) -> rustpad_editor::large_view::LargeViewConfig {
        rustpad_editor::large_view::LargeViewConfig::default()
            .with_window_bytes(self.window_bytes)
            .normalized()
    }

    /// Large-file search configuration derived from the visible policy.
    pub fn large_search_options(&self) -> rustpad_search::large::LargeSearchOptions {
        let window = self
            .window_bytes
            .clamp(1, rustpad_storage::windows::MAX_WINDOW_BYTES);
        rustpad_search::large::LargeSearchOptions::default()
            .with_window_bytes(window)
            .normalized()
            .unwrap_or_default()
    }
}

type OpenedCallback = Box<dyn FnOnce(&Rc<Shell>, &Rc<Tab>)>;

struct OpenTask {
    tab: TabId,
    document: DocumentId,
    operation: OperationId,
    activity: u64,
    created_placeholder: bool,
    explicit_encoding: bool,
    encoding: Option<CodecEncoding>,
    path: PathBuf,
    on_opened: Option<OpenedCallback>,
}

/// Live performance wiring attached to one shell window.
pub struct PerformanceWiring {
    shell: Weak<Shell>,
    policy: PerformancePolicy,
    scheduler: JobScheduler,
    async_open: AsyncOpenService,
    jobs_ui: JobsUi,
    /// Stored so cancellation/shutdown still reaches an active search even if
    /// the window's shell has already begun tearing down.
    search: RefCell<Option<Rc<crate::wiring::search::SearchWiring>>>,
    opens: RefCell<HashMap<u64, OpenTask>>,
    poll_running: Cell<bool>,
    closed: Cell<bool>,
}

/// Install performance wiring with the default budgets and policies.
pub fn install_performance(shell: &Rc<Shell>) -> Rc<PerformanceWiring> {
    install_performance_with(shell, PerformancePolicy::default())
}

/// Install performance wiring with explicit budgets/policies. Installing again
/// keeps the first wiring (and its service budgets) and resynchronizes tabs.
pub fn install_performance_with(
    shell: &Rc<Shell>,
    policy: PerformancePolicy,
) -> Rc<PerformanceWiring> {
    if let Some(existing) = shell.performance() {
        existing.sync_tabs(shell);
        return existing;
    }
    let policy = policy.normalized();
    let scheduler = JobScheduler::new(policy.job_budget.clone());
    let async_open = AsyncOpenService::new(policy.async_open);
    let jobs_ui = JobsUi::new();
    let wiring = Rc::new(PerformanceWiring {
        shell: Rc::downgrade(shell),
        policy,
        scheduler,
        async_open,
        jobs_ui,
        search: RefCell::default(),
        opens: RefCell::default(),
        poll_running: Cell::new(false),
        closed: Cell::new(false),
    });
    shell.attach_performance(wiring.clone());
    shell.attach_jobs_ui(&wiring.jobs_ui);

    let weak = Rc::downgrade(&wiring);
    wiring.jobs_ui.connect_cancel(move || {
        if let Some(wiring) = weak.upgrade() {
            wiring.cancel_all();
        }
    });

    wiring.sync_tabs(shell);

    // Attach rendering/edit budgets to tabs created later.
    let weak = Rc::downgrade(&wiring);
    let weak_shell = Rc::downgrade(shell);
    shell
        .tabs()
        .notebook()
        .connect_page_added(move |_, page, _| {
            let (Some(wiring), Some(shell)) = (weak.upgrade(), weak_shell.upgrade()) else {
                return;
            };
            if let Some(tab) = shell.tabs().tab_for_page(page) {
                wiring.attach_budget(&tab);
                if let Some(view) = tab.large_view() {
                    view.set_jobs_ui(Some(wiring.jobs_ui.clone()));
                    view.set_scheduler(&wiring.scheduler);
                }
            }
            wiring.refresh_budget();
        });

    // Cancelling/detaching opens for a tab when its page is removed ensures a
    // closed tab can never be updated by a late completion.
    let weak = Rc::downgrade(&wiring);
    let weak_shell = Rc::downgrade(shell);
    shell
        .tabs()
        .notebook()
        .connect_page_removed(move |_, page, _| {
            let (Some(wiring), Some(shell)) = (weak.upgrade(), weak_shell.upgrade()) else {
                return;
            };
            if let Some(tab) = shell.tabs().tab_for_page(page) {
                if let Some(view) = tab.large_view() {
                    view.cancel_background_work();
                }
                wiring.tab_closed(tab.id());
            }
        });

    let weak = Rc::downgrade(&wiring);
    shell.tabs().notebook().connect_switch_page(move |_, _, _| {
        if let Some(wiring) = weak.upgrade() {
            wiring.refresh_budget();
        }
    });

    // Keep a strong handle so the destroy callback still runs even when the
    // shell's keep_alive closure releases the shell first; the wiring only
    // holds a Weak back to the shell, so this is not a cycle.
    let wiring_for_destroy = wiring.clone();
    shell.window().connect_destroy(move |_| {
        wiring_for_destroy.shutdown();
    });

    wiring.refresh_budget();
    wiring
}

impl PerformanceWiring {
    pub fn policy(&self) -> &PerformancePolicy {
        &self.policy
    }

    pub fn scheduler(&self) -> &JobScheduler {
        &self.scheduler
    }

    pub(crate) fn has_pending_open(&self, document: DocumentId) -> bool {
        self.opens
            .borrow()
            .values()
            .any(|task| task.document == document)
    }

    pub(crate) fn pending_open_path(&self, document: DocumentId) -> Option<PathBuf> {
        self.opens
            .borrow()
            .values()
            .find(|task| task.document == document)
            .map(|task| task.path.clone())
    }

    pub fn async_open_service(&self) -> &AsyncOpenService {
        &self.async_open
    }

    pub fn jobs_ui(&self) -> &JobsUi {
        &self.jobs_ui
    }

    /// Current visible budget string.
    pub fn budget_text(&self) -> String {
        self.jobs_ui.budget_text()
    }

    pub fn active_activity_count(&self) -> usize {
        self.jobs_ui.activity_count()
    }

    /// True while an async open or a search/preview activity is active.
    pub fn is_busy(&self) -> bool {
        !self.opens.borrow().is_empty() || self.jobs_ui.is_active()
    }

    /// Attach budget controllers to every current tab and track search marks.
    pub fn sync_tabs(&self, shell: &Shell) {
        *self.search.borrow_mut() = shell.search();
        for tab in shell.tabs().tabs() {
            self.attach_budget(&tab);
            if let Some(view) = tab.large_view() {
                view.set_jobs_ui(Some(self.jobs_ui.clone()));
                view.set_scheduler(&self.scheduler);
            }
        }
        self.refresh_budget();
    }

    /// Large-file viewer configuration derived from this wiring's policy.
    pub fn large_view_config(&self) -> rustpad_editor::large_view::LargeViewConfig {
        self.policy.large_view_config()
    }

    /// Large-file search options derived from this wiring's policy.
    pub fn large_search_options(&self) -> rustpad_search::large::LargeSearchOptions {
        self.policy.large_search_options()
    }

    fn attach_budget(&self, tab: &Tab) {
        if tab.render_budget().is_some() {
            return;
        }
        let budget = Rc::new(RenderBudgetController::attach_to_engine(tab.engine()));
        if let Some(fold) = crate::wiring::editing::fold_manager_for(tab.engine()) {
            budget.set_fold_manager(Some(fold));
        }
        if let Some(marks) = tab.search_marks() {
            budget.track_search_marks(marks);
        }
        tab.attach_render_budget(budget);
    }

    /// Apply the large-file policy to a freshly loaded tab. The mode is
    /// per-tab; loading different content clears it before this is called.
    pub fn apply_large_file_policy(&self, tab: &Tab, _path: &Path, bytes: u64) -> bool {
        let large = self.policy.large_file_read_only(bytes);
        tab.set_large_file_mode(large);
        large
    }

    // ── activity plumbing shared with search wiring ───────────

    pub fn begin_activity(&self, label: impl Into<String>) -> u64 {
        let id = self.jobs_ui.allocate_id();
        self.jobs_ui.begin_activity(id, label);
        self.refresh_budget();
        id
    }

    pub fn update_activity(&self, id: u64, fraction: Option<f64>, detail: Option<String>) {
        self.jobs_ui.update_activity(id, fraction, detail);
    }

    pub fn finish_activity(&self, id: u64) {
        self.jobs_ui.finish_activity(id);
        self.refresh_budget();
    }

    // ── asynchronous ordinary open ───────────────────────────

    /// Start an asynchronous open into the current pristine tab or a new
    /// placeholder tab. The returned tab is the binding target; completion
    /// checks that it still exists and is still pristine before applying.
    pub fn start_open(
        self: &Rc<Self>,
        shell: &Rc<Shell>,
        path: &Path,
        encoding: Option<CodecEncoding>,
    ) -> Result<Rc<Tab>, String> {
        if self.closed.get() {
            return Err("the window is closed".to_owned());
        }
        // Check the file's metadata before starting a complete background
        // read: files above the viewer threshold open directly in the
        // virtualized read-only viewer.
        if self.policy.large_view_len(path).is_some() {
            return shell.open_large_file_path(path, encoding);
        }
        // Reuse the current pristine tab unless it is already loading another
        // document; concurrent opens therefore get separate bound tabs.
        let (tab, created_placeholder) = match shell.reusable_pristine_tab() {
            Some(tab) => (tab, false),
            None => (shell.tabs().add_untitled(), true),
        };
        let document = tab.id();
        let tab_id = TabId::new(document.0);
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| path.display().to_string());
        let activity = self.begin_activity(format!("Opening {name}"));
        match self.async_open.open(tab_id, path, encoding) {
            Ok(operation) => {
                self.opens.borrow_mut().insert(
                    operation.raw(),
                    OpenTask {
                        tab: tab_id,
                        document,
                        operation,
                        activity,
                        created_placeholder,
                        explicit_encoding: encoding.is_some(),
                        encoding,
                        path: path.to_path_buf(),
                        on_opened: None,
                    },
                );
                self.ensure_poll();
                self.refresh_budget();
                Ok(tab)
            }
            Err(error) => {
                self.jobs_ui.finish_activity(activity);
                if created_placeholder && tab.is_pristine() {
                    shell.tabs().close(document);
                }
                self.refresh_budget();
                Err(error.to_string())
            }
        }
    }

    /// Attach the latest activation to the live open. Cancellation, failure
    /// and tab close drop it with the original operation.
    pub(crate) fn when_opened(
        &self,
        document: DocumentId,
        on_opened: impl FnOnce(&Rc<Shell>, &Rc<Tab>) + 'static,
    ) -> bool {
        let mut opens = self.opens.borrow_mut();
        let Some(task) = opens.values_mut().find(|task| task.document == document) else {
            return false;
        };
        task.on_opened = Some(Box::new(on_opened));
        true
    }

    fn ensure_poll(self: &Rc<Self>) {
        if self.poll_running.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        let _ = glib::timeout_add_local(Duration::from_millis(10), move || {
            let Some(wiring) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if wiring.closed.get() {
                wiring.poll_running.set(false);
                return glib::ControlFlow::Break;
            }
            wiring.drain_events();
            if wiring.opens.borrow().is_empty() {
                wiring.poll_running.set(false);
                wiring.refresh_budget();
                return glib::ControlFlow::Break;
            }
            wiring.refresh_budget();
            glib::ControlFlow::Continue
        });
    }

    fn drain_events(&self) {
        // Progress updates only touch an activity that still belongs to a
        // live tab and current operation.
        for event in self.async_open.drain_progress() {
            let Some((activity, document)) = self
                .opens
                .borrow()
                .get(&event.operation.raw())
                .map(|task| (task.activity, task.document))
            else {
                continue;
            };
            let Some(shell) = self.shell.upgrade() else {
                continue;
            };
            if shell.tabs().tab(document).is_none() {
                continue;
            }
            let fraction = event
                .total_bytes
                .filter(|total| *total > 0)
                .map(|total| event.bytes_read as f64 / total as f64);
            let detail = match event.phase {
                OpenPhase::Reading => match event.total_bytes {
                    Some(total) => format!("{} of {} bytes", event.bytes_read, total),
                    None => format!("{} bytes", event.bytes_read),
                },
                OpenPhase::Decoding => format!("decoding {} bytes", event.bytes_read),
            };
            self.jobs_ui
                .update_activity(activity, fraction, Some(detail));
        }

        while let Some(completion) = self.async_open.try_complete() {
            let removed = self.opens.borrow_mut().remove(&completion.operation.raw());
            let Some(task) = removed else {
                continue;
            };
            self.jobs_ui.finish_activity(task.activity);
            if task.tab != completion.tab || task.operation != completion.operation {
                continue;
            }
            let Some(shell) = self.shell.upgrade() else {
                continue;
            };
            let Some(tab) = shell.tabs().tab(task.document) else {
                // The tab was closed while its worker was finishing.
                continue;
            };
            if !tab.is_pristine() {
                shell.show_status(
                    StatusKind::Error,
                    format!(
                        "Could not open {}: the tab changed while loading",
                        task.path.display()
                    ),
                );
                shell.focus_editor();
                continue;
            }
            let failure = match completion.result {
                Ok(opened) => {
                    shell.install_async_opened(&tab, opened, task.explicit_encoding);
                    None
                }
                Err(OpenFailure::RequiresLargeViewer { observed_bytes, .. }) => {
                    // The file grew or was replaced past the viewer threshold
                    // after `start_open`'s initial stat. The worker stopped at
                    // the threshold without producing a full buffer; install
                    // the bounded read-only viewer into the same bound tab.
                    shell
                        .install_async_large_view(&tab, &task.path, task.encoding)
                        .err()
                        .map(|error| {
                            format!(
                                "Could not open {} in the large-file viewer after it reached {observed_bytes} bytes: {error}",
                                task.path.display()
                            )
                        })
                }
                Err(failure) => Some(format!("Could not open {}: {failure}", task.path.display())),
            };
            if let Some(message) = failure {
                // Remove only a pristine placeholder created for this open.
                let remove_placeholder = task.created_placeholder && tab.is_pristine();
                shell.show_status(StatusKind::Error, message);
                if remove_placeholder {
                    shell.tabs().close(task.document);
                }
                shell.focus_editor();
            } else if let Some(on_opened) = task.on_opened {
                on_opened(&shell, &tab);
            }
        }
    }

    fn tab_closed(&self, document: DocumentId) {
        let keys: Vec<u64> = self
            .opens
            .borrow()
            .iter()
            .filter(|(_, task)| task.document == document)
            .map(|(key, _)| *key)
            .collect();
        if keys.is_empty() {
            return;
        }
        let mut activities = Vec::new();
        for key in keys {
            let removed = self.opens.borrow_mut().remove(&key);
            if let Some(task) = removed {
                let _ = self.async_open.close_tab(task.tab);
                activities.push(task.activity);
            }
        }
        for activity in activities {
            self.jobs_ui.finish_activity(activity);
        }
        self.refresh_budget();
    }

    /// Cancel every asynchronous open, search and scheduler job together.
    /// Progress indicators clear immediately and late worker results are
    /// discarded because their operations/tasks are no longer registered.
    pub fn cancel_all(&self) -> bool {
        let mut had_work = false;
        let tasks: Vec<OpenTask> = self
            .opens
            .borrow_mut()
            .drain()
            .map(|(_, task)| task)
            .collect();
        if !tasks.is_empty() {
            had_work = true;
        }
        let mut placeholders = Vec::new();
        for task in tasks {
            if self.async_open.cancel(task.operation) {
                had_work = true;
            }
            self.jobs_ui.finish_activity(task.activity);
            if task.created_placeholder {
                if let Some(shell) = self.shell.upgrade() {
                    if let Some(tab) = shell.tabs().tab(task.document) {
                        if tab.is_pristine() {
                            placeholders.push(task.document);
                        }
                    }
                }
            }
        }
        if self.scheduler.cancel_all() > 0 {
            had_work = true;
        }
        if let Some(workspace) = self.shell.upgrade().and_then(|shell| shell.workspace()) {
            if workspace.panel().cancel_all() {
                had_work = true;
            }
        }
        let search = self
            .search
            .borrow()
            .clone()
            .or_else(|| self.shell.upgrade().and_then(|shell| shell.search()));
        if let Some(search) = search {
            if search.cancel_all() {
                had_work = true;
            }
        }
        if let Some(shell) = self.shell.upgrade() {
            for tab in shell.tabs().tabs() {
                // Search and bounded viewer indexing stop together.
                if tab
                    .large_view()
                    .is_some_and(|view| view.cancel_background_work())
                {
                    had_work = true;
                }
            }
            for document in placeholders {
                shell.tabs().close(document);
            }
            if had_work {
                shell.show_status(StatusKind::Info, "Cancelled background work");
            }
        }
        self.jobs_ui.clear_activities();
        self.refresh_budget();
        had_work
    }

    fn shutdown(&self) {
        self.closed.set(true);
        let tasks: Vec<OpenTask> = self
            .opens
            .borrow_mut()
            .drain()
            .map(|(_, task)| task)
            .collect();
        for task in tasks {
            let _ = self.async_open.cancel(task.operation);
            self.jobs_ui.finish_activity(task.activity);
        }
        let _ = self.scheduler.cancel_all();
        if let Some(workspace) = self.shell.upgrade().and_then(|shell| shell.workspace()) {
            let _ = workspace.panel().cancel_all();
        }
        let search = self
            .search
            .borrow()
            .clone()
            .or_else(|| self.shell.upgrade().and_then(|shell| shell.search()));
        if let Some(search) = search {
            search.cancel_all();
        }
        if let Some(shell) = self.shell.upgrade() {
            for tab in shell.tabs().tabs() {
                if let Some(view) = tab.large_view() {
                    view.cancel_background_work();
                }
            }
        }
        self.jobs_ui.clear_activities();
        let scheduler = self.scheduler.clone();
        std::thread::spawn(move || scheduler.shutdown());
    }

    fn refresh_budget(&self) {
        let policy = &self.policy;
        let stats = self.scheduler.stats();
        let mut text = format!(
            "Budgets: {} workers ({} background), queue {}/{} jobs, results {}/{} batches {}/{} items {}/{} bytes, open ≤ {} ({} in flight), large > {} read-only, viewer > {} read-only, search ≤ {}, window {}",
            stats.workers,
            policy.job_budget.background_workers(),
            stats.pending,
            policy.job_budget.max_pending_jobs,
            stats.queued_batches,
            policy.job_budget.max_queued_batches,
            stats.queued_items,
            policy.job_budget.max_queued_items,
            stats.queued_bytes,
            policy.job_budget.max_queued_bytes,
            human_bytes(policy.async_open.max_file_bytes),
            policy.async_open.max_in_flight,
            human_bytes(policy.large_file_bytes),
            human_bytes(policy.large_view_bytes),
            human_bytes(policy.search_max_file_bytes),
            human_bytes(policy.window_bytes as u64),
        );
        if let Some(shell) = self.shell.upgrade() {
            if let Some(tab) = shell.current() {
                if let Some(budget) = tab.render_budget() {
                    let status = budget.status_text();
                    if !status.starts_with("All rendering features enabled") {
                        text.push_str(" · current tab: ");
                        text.push_str(&status);
                    }
                }
            }
        }
        self.jobs_ui.set_budget_text(text);
    }
}

fn human_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::find_dialog::FindAction;
    use crate::ports::{gtk_thread, EditorEngine};
    use crate::wiring::core::install_wiring;
    use rustpad_editor::budgets::RenderFeature;
    use rustpad_search::{SearchQuery, SearchScope};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t088-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn pump() {
        let context = glib::MainContext::default();
        for _ in 0..5 {
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn new_shell_with_policy(
        policy: PerformancePolicy,
    ) -> (gtk::Window, Rc<Shell>, Rc<PerformanceWiring>) {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let performance = install_performance_with(&shell, policy);
        install_wiring(&shell);
        shell.present();
        pump();
        (window, shell, performance)
    }

    fn fast_policy(large_file_bytes: u64) -> PerformancePolicy {
        PerformancePolicy {
            async_open: AsyncOpenLimits {
                chunk_bytes: 64,
                progress_step_bytes: 64,
                progress_capacity: 1024,
                ..AsyncOpenLimits::default()
            },
            large_file_bytes,
            search_max_file_bytes: 1024 * 1024,
            ..PerformancePolicy::default()
        }
    }

    fn start_folder_search(shell: &Shell, folder: PathBuf) {
        let search = shell.search().expect("search wiring installed");
        let request = crate::find_dialog::FindRequest {
            id: 1,
            action: FindAction::FindAll,
            query: SearchQuery {
                text: "needle".into(),
                ..SearchQuery::default()
            },
            scope: SearchScope::Folder(folder),
            replacement: None,
        };
        let _ = search.handle(&request);
    }

    #[test]
    fn t088_cancel_loading_and_search_together_clears_progress_and_small_file_normal() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("cancel-together");
            let dir = scratch.path("tree");
            fs::create_dir_all(&dir).unwrap();
            // Enough files/data that the folder search is still running when
            // the shared Cancel is pressed.
            for i in 0..40 {
                let mut body = String::new();
                for j in 0..200 {
                    body.push_str(&format!("needle line {i}-{j} with padding text\n"));
                }
                fs::write(dir.join(format!("f{i}.txt")), body.as_bytes()).unwrap();
            }
            let large = scratch.path("slow.txt");
            let mut large_bytes = vec![b'a'; 512 * 1024];
            large_bytes.push(b'\n');
            fs::write(&large, &large_bytes).unwrap();
            let small = scratch.path("small.json");
            fs::write(&small, "{\"ok\": true}\n").unwrap();

            let (window, shell, performance) = new_shell_with_policy(fast_policy(1024));
            let search = shell.search().unwrap();
            let submitted = performance.scheduler().stats().submitted;
            start_folder_search(&shell, dir.clone());
            assert_eq!(performance.scheduler().stats().submitted, submitted + 1);
            let opened = shell.open_path_async(&large).unwrap();
            let large_id = opened.id();
            // Start loading and searching, then cancel both together.
            assert!(performance.jobs_ui().cancel_button().is_sensitive());
            performance.jobs_ui().cancel_button().emit_clicked();

            wait_until("all background work cleared", || {
                !performance.jobs_ui().is_active()
                    && !search.is_busy()
                    && performance.scheduler().stats().running == 0
                    && performance.scheduler().stats().pending == 0
                    && performance.async_open_service().stats().workers == 0
                    && performance.async_open_service().stats().ready_results == 0
            });
            pump();
            assert!(!performance.jobs_ui().progress_bar().is_visible());
            assert_eq!(performance.jobs_ui().progress_bar().fraction(), 0.0);
            assert_eq!(performance.jobs_ui().status_text(), "");
            assert!(!search.panel().progress_bar().is_visible());
            assert!(!search.panel().cancel_button().is_sensitive());
            assert!(!search.is_busy());
            // The cancelled large open never installed its content.
            wait_until("cancelled large open not installed", || {
                shell
                    .tabs()
                    .tab(large_id)
                    .is_none_or(|tab| tab.engine().text().is_empty())
            });
            assert!(shell.current().unwrap().engine().text().is_empty());

            // The next small file opens in normal, editable mode with its
            // budgets attached and no leftover large-file/read-only state.
            let small_tab = shell.open_path_async(&small).unwrap();
            wait_until("small file opened", || {
                shell
                    .tabs()
                    .tab(small_tab.id())
                    .is_some_and(|tab| tab.engine().text() == "{\"ok\": true}\n")
            });
            pump();
            let tab = shell.tabs().tab(small_tab.id()).unwrap();
            assert!(!tab.is_read_only(), "next small file must be editable");
            assert!(!tab.is_large_file_mode());
            assert!(tab.engine().view().is_editable());
            assert!(tab.render_budget().is_some(), "rendering budget attached");
            assert!(
                tab.render_budget().unwrap().allows(RenderFeature::Syntax),
                "small file keeps syntax highlighting"
            );
            assert!(performance.budget_text().contains("workers"));
            assert!(performance.budget_text().contains("open"));
            assert!(!performance.jobs_ui().progress_bar().is_visible());
            window.destroy();
        });
    }

    /// Regression (T091 fix-02): installing an async-open result must use the
    /// worker's bytes/metadata instead of re-reading the file on the GTK
    /// thread. The file is rewritten after the worker finished but before the
    /// main loop installs the result: the tab must keep the decoded version's
    /// baselines (not a second read's) and the watcher must report the change.
    #[test]
    fn t091_async_install_uses_worker_baseline_without_rereading() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("no-reread");
            let path = scratch.path("doc.txt");
            let original = "original body\r\nline two\n";
            fs::write(&path, original).unwrap();
            let original_meta = fs::metadata(&path).unwrap();
            let original_ns = original_meta
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64;

            let (window, shell, performance) = new_shell_with_policy(fast_policy(1024 * 1024));
            let target = shell.open_path_async(&path).unwrap();
            // Do not iterate the main loop: the result waits in the handoff.
            let deadline = Instant::now() + Duration::from_secs(10);
            while performance.async_open_service().stats().ready_results == 0 {
                assert!(Instant::now() < deadline, "worker never finished");
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(20));
            let changed = "CHANGED body!!\r\nline 2!\n";
            assert_eq!(changed.len(), original.len());
            fs::write(&path, changed).unwrap();

            // Install exactly as the poll timer does, without running other
            // main-loop sources (a watcher poll would reload the clean tab).
            performance.drain_events();
            let tab = shell.tabs().tab(target.id()).unwrap();
            assert_eq!(tab.path().as_deref(), Some(path.as_path()));
            assert_eq!(tab.engine().text(), original);
            assert!(!tab.is_dirty());
            assert_eq!(
                tab.raw_baseline().as_deref(),
                Some(original.as_bytes()),
                "save baseline must be the decoded bytes"
            );
            let base = tab.base_fingerprint().expect("recovery base from worker");
            assert_eq!(base.len, original.len() as u64);
            assert_eq!(base.modified_ns, original_ns);
            let watcher = tab.watcher().expect("watcher installed");
            assert!(
                watcher.poll().is_some(),
                "a write after the worker's read must be reported, not absorbed"
            );
            assert!(tab.engine().view().is_editable());
            window.destroy();
        });
    }

    fn ordinary_fixture(path: &Path, bytes: usize, tag: &str) -> String {
        let mut text = String::new();
        let mut index = 0usize;
        while text.len() < bytes {
            text.push_str(&format!("{tag} line {index:06} with padding text\n"));
            index += 1;
        }
        fs::write(path, text.as_bytes()).unwrap();
        text
    }

    /// Regression (T091 fix-02): launch/drop (`open_into`), File > Recent,
    /// Reopen Closed and the folder panel route ordinary files above the
    /// synchronous limit through the background open with visible progress
    /// and the shared Cancel instead of a full read on the GTK thread.
    #[test]
    fn t091_entry_points_open_ordinary_files_in_background_with_cancel() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("entry-points");
            let size = (crate::shell::SYNC_OPEN_MAX_BYTES + 64 * 1024) as usize;
            let dropped = scratch.path("dropped.txt");
            let dropped_text = ordinary_fixture(&dropped, size, "drop");
            let recent = scratch.path("recent.txt");
            let recent_text = ordinary_fixture(&recent, size, "recent");
            let folder = scratch.path("folder.txt");
            let folder_text = ordinary_fixture(&folder, size, "folder");
            let cancelled = scratch.path("cancelled.txt");
            ordinary_fixture(&cancelled, 4 * 1024 * 1024, "cancel");
            let tiny = scratch.path("tiny.json");
            fs::write(&tiny, "{\"tiny\":true}\n").unwrap();

            let policy = PerformancePolicy {
                async_open: AsyncOpenLimits {
                    chunk_bytes: 256,
                    progress_step_bytes: 256,
                    progress_capacity: 64,
                    ..AsyncOpenLimits::default()
                },
                ..PerformancePolicy::default()
            };
            let (window, shell, performance) = new_shell_with_policy(policy);
            let recents = crate::recents::install_with(&shell, crate::recents::Recents::new());
            shell.attach_recents(recents.clone());

            // Launch/drop handler.
            crate::launch::open_into(&shell, &[gtk::gio::File::for_path(&dropped)]);
            let target = shell.current().unwrap();
            assert!(
                shell.is_open_pending(&target),
                "drop must open in background"
            );
            assert!(target.engine().text().is_empty());
            assert!(performance.jobs_ui().is_active());
            assert!(performance.jobs_ui().cancel_button().is_sensitive());
            assert!(performance
                .jobs_ui()
                .status_text()
                .contains("Opening dropped.txt"));
            wait_until("dropped file installed", || {
                shell
                    .tabs()
                    .tab(target.id())
                    .is_some_and(|tab| tab.engine().text() == dropped_text)
            });
            assert!(!shell.is_open_pending(&target));
            assert!(!target.is_dirty());

            // File > Recent: recorded only once the decoded file is installed.
            let tab = recents.open_path(&recent).unwrap();
            assert!(shell.is_open_pending(&tab));
            assert!(!recents.entries().contains(&recent));
            wait_until("recent file installed", || {
                shell
                    .tabs()
                    .tab(tab.id())
                    .is_some_and(|tab| tab.engine().text() == recent_text)
            });
            assert!(recents.entries().contains(&recent));

            // Folder panel open callback.
            let workspace = shell.workspace().unwrap_or_else(|| {
                crate::workspace::install_with(
                    &shell,
                    &scratch.0,
                    crate::workspace::EnumerationOptions::default(),
                )
            });
            workspace.open_in_tab(&folder).unwrap();
            assert!(
                performance.jobs_ui().is_active(),
                "folder open shows progress"
            );
            wait_until("folder file installed", || {
                tab_text_for(&shell, &folder).as_deref() == Some(folder_text.as_str())
            });

            // Shared Cancel stops a dropped open; its placeholder disappears
            // and no other buffer changes.
            let before = shell.tabs().len();
            crate::launch::open_into(&shell, &[gtk::gio::File::for_path(&cancelled)]);
            let pending = shell.current().unwrap();
            assert!(shell.is_open_pending(&pending));
            performance.jobs_ui().cancel_button().emit_clicked();
            wait_until("cancelled drop drained", || {
                !performance.jobs_ui().is_active()
                    && performance.async_open_service().stats().workers == 0
            });
            pump();
            assert!(shell.tabs().tab(pending.id()).is_none());
            assert_eq!(shell.tabs().len(), before);
            assert_eq!(
                tab_text_for(&shell, &dropped).as_deref(),
                Some(dropped_text.as_str())
            );
            assert!(!recents.entries().contains(&cancelled));

            // Retry after cancel succeeds, and tiny files stay immediate.
            crate::launch::open_into(&shell, &[gtk::gio::File::for_path(&tiny)]);
            let small = shell.current().unwrap();
            assert!(!shell.is_open_pending(&small));
            assert_eq!(small.engine().text(), "{\"tiny\":true}\n");
            assert!(small.engine().view().is_editable());
            window.destroy();
        });
    }

    fn tab_text_for(shell: &Shell, path: &Path) -> Option<String> {
        shell
            .tabs()
            .tabs()
            .into_iter()
            .find(|tab| tab.path().as_deref() == Some(path))
            .map(|tab| tab.engine().text())
    }

    /// Regression (T091 fix-02): a startup file above the synchronous limit
    /// does not block the first frame. It opens in the background before the
    /// deferred wiring runs, with progress and Cancel available immediately.
    #[test]
    fn t091_startup_ordinary_file_opens_in_background_before_deferred_wiring() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("startup-async");
            let path = scratch.path("startup.txt");
            let size = (crate::shell::SYNC_OPEN_MAX_BYTES * 3) as usize;
            let text = ordinary_fixture(&path, size, "startup");
            let window = gtk::Window::new();
            let (shell, _handle) = crate::startup::start_window_at(&window, None);
            crate::launch::open_into(&shell, &[gtk::gio::File::for_path(&path)]);
            assert!(shell.search().is_none(), "deferred wiring has not run yet");
            let performance = shell.performance().expect("installed on demand");
            let tab = shell.current().unwrap();
            assert!(shell.is_open_pending(&tab));
            assert!(
                tab.engine().text().is_empty(),
                "no full read before present"
            );
            assert!(performance.jobs_ui().cancel_button().is_sensitive());
            shell.present();
            wait_until("startup file installed", || {
                shell
                    .tabs()
                    .tab(tab.id())
                    .is_some_and(|tab| tab.engine().text() == text)
            });
            wait_until("deferred wiring", || shell.search().is_some());
            // Deferred wiring reuses the same performance wiring.
            assert!(Rc::ptr_eq(&shell.performance().unwrap(), &performance));
            window.destroy();
        });
    }

    /// Regression (T091 fix-02): background viewer indexing is a real shared
    /// JobsUi activity, so Cancel is sensitive while only indexing runs, and
    /// pressing the shared Cancel stops the indexing timer and keeps the
    /// progress frozen. Explicit navigation resumes it.
    #[test]
    fn t091_shared_cancel_stops_large_viewer_indexing_and_clears_progress() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("viewer-index-cancel");
            let path = scratch.path("big.log");
            let mut text = String::new();
            let mut index = 0usize;
            while text.len() < 8 * 1024 * 1024 {
                text.push_str(&format!(
                    "row-{index:08}-padding padding padding padding padding\n"
                ));
                index += 1;
            }
            fs::write(&path, text.as_bytes()).unwrap();

            let policy = PerformancePolicy {
                large_file_bytes: 1024,
                large_view_bytes: 1024,
                search_max_file_bytes: 1024 * 1024,
                window_bytes: 4096,
                ..PerformancePolicy::default()
            };
            let (window, shell, performance) = new_shell_with_policy(policy);
            let tab = shell.open_path(&path).unwrap();
            let view = tab.large_view().expect("policy selects the large viewer");
            // Observe the timer as the viewer maps, before an unrestricted
            // event drain can run the index to completion.
            let context = glib::MainContext::default();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !view.is_indexing() && !view.viewer().index_progress().complete {
                assert!(
                    Instant::now() < deadline,
                    "viewer never started indexing (mapped: {})",
                    view.viewer().container().is_mapped()
                );
                if !context.iteration(false) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            assert!(view.is_indexing(), "viewer indexing timer is running");
            assert!(!view.viewer().index_progress().complete);
            assert!(
                performance.jobs_ui().is_active(),
                "viewer indexing must be represented in JobsUi"
            );
            assert!(
                performance.jobs_ui().cancel_button().is_sensitive(),
                "Cancel must be available while only indexing is active"
            );
            assert!(
                performance
                    .jobs_ui()
                    .status_text()
                    .contains("Indexing big.log"),
                "status: {}",
                performance.jobs_ui().status_text()
            );

            performance.jobs_ui().cancel_button().emit_clicked();
            assert!(!view.is_indexing(), "Cancel stops the indexing timer");
            assert!(view.viewer().is_indexing_paused());
            assert!(!view.viewer().index_progress().complete);
            assert!(!performance.jobs_ui().is_active());
            assert!(!performance.jobs_ui().cancel_button().is_sensitive());
            let frozen = view.viewer().index_progress().bytes_scanned;
            for _ in 0..20 {
                while glib::MainContext::default().iteration(false) {}
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                view.viewer().index_progress().bytes_scanned,
                frozen,
                "cancelled viewer indexing must not keep scanning"
            );
            assert!(view.status_text().contains("indexing cancelled"));

            // Explicit navigation resumes indexing and its shared activity.
            let _ = view.go_to_line(1);
            assert!(view.is_indexing());
            assert!(performance.jobs_ui().is_active());
            assert!(performance.jobs_ui().cancel_button().is_sensitive());
            window.destroy();
        });
    }

    #[test]
    fn t088_large_file_is_read_only_and_next_small_file_is_normal() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("large-policy");
            let large = scratch.path("large.json");
            let large_text = format!("{{\"data\":\"{}\"}}\n", "x".repeat(200));
            fs::write(&large, large_text.as_bytes()).unwrap();
            let small = scratch.path("small.json");
            fs::write(&small, "{\"small\":1}\n").unwrap();

            let (window, shell, performance) = new_shell_with_policy(fast_policy(64));
            let large_tab = shell.open_path_async(&large).unwrap();
            wait_until("large file opened", || {
                shell
                    .tabs()
                    .tab(large_tab.id())
                    .is_some_and(|tab| tab.engine().text().contains("data"))
            });
            pump();
            let large_tab = shell.tabs().tab(large_tab.id()).unwrap();
            assert!(large_tab.is_large_file_mode());
            assert!(large_tab.is_read_only());
            assert!(!large_tab.engine().view().is_editable());
            assert!(shell.status_label().text().contains("large file"));
            assert!(!performance.jobs_ui().progress_bar().is_visible());
            assert!(performance.budget_text().contains("read-only"));

            // A subsequent small file opens in a normal editable tab; the
            // large-file mode is per-tab and never global.
            let small_tab = shell.open_path_async(&small).unwrap();
            wait_until("small file opened", || {
                shell
                    .tabs()
                    .tab(small_tab.id())
                    .is_some_and(|tab| tab.engine().text() == "{\"small\":1}\n")
            });
            pump();
            let small_tab = shell.tabs().tab(small_tab.id()).unwrap();
            assert!(!small_tab.is_large_file_mode());
            assert!(!small_tab.is_read_only());
            assert!(small_tab.engine().view().is_editable());
            assert!(small_tab.render_budget().is_some());
            assert!(!shell
                .tabs()
                .tab(large_tab.id())
                .unwrap()
                .engine()
                .view()
                .is_editable());
            window.destroy();
        });
    }

    #[test]
    fn t088_overlapping_opens_preserve_each_target_and_keep_active_language() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("overlapping-opens");
            let first_path = scratch.path("slow.json");
            let second_path = scratch.path("fast.xml");
            let json = format!(r#"{{"name":"{}"}}"#, "x".repeat(512 * 1024));
            fs::write(&first_path, &json).unwrap();
            fs::write(&second_path, "<root/>").unwrap();
            let (window, shell, performance) = new_shell_with_policy(fast_policy(1024 * 1024));
            let first = shell.open_path_async(&first_path).unwrap();
            let second = shell.open_path_async(&second_path).unwrap();
            assert_ne!(
                first.id(),
                second.id(),
                "an open in progress reserves its tab"
            );

            wait_until("both documents installed", || !performance.is_busy());
            assert_eq!(first.path().as_deref(), Some(first_path.as_path()));
            assert_eq!(first.engine().text(), json);
            assert_eq!(second.path().as_deref(), Some(second_path.as_path()));
            assert_eq!(second.engine().text(), "<root/>");
            assert_eq!(shell.current().unwrap().id(), second.id());
            assert_eq!(
                shell
                    .actions()
                    .action_state("set-language")
                    .and_then(|state| state.get::<String>()),
                Some("xml".to_owned())
            );
            window.destroy();
        });
    }

    #[test]
    fn t088_closed_tab_is_never_updated_by_finished_open() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("closed-tab");
            let slow = scratch.path("slow.txt");
            fs::write(&slow, vec![b'z'; 512 * 1024]).unwrap();

            let (window, shell, performance) = new_shell_with_policy(fast_policy(1024 * 1024));
            // Keep one tab with sentinel content so the async open allocates a
            // separate placeholder tab.
            let sentinel = shell.current().unwrap();
            sentinel.engine().load("keep me");
            pump();
            let placeholder = shell.open_path_async(&slow).unwrap();
            let placeholder_id = placeholder.id();
            assert_ne!(sentinel.id(), placeholder_id);
            shell.tabs().close(placeholder_id);

            wait_until("closed open work cleared", || {
                !performance.jobs_ui().is_active()
                    && performance.async_open_service().stats().workers == 0
                    && performance.async_open_service().stats().ready_results == 0
            });
            pump();
            assert!(shell.tabs().tab(placeholder_id).is_none());
            let kept = shell.tabs().tab(sentinel.id()).unwrap();
            assert_eq!(kept.engine().text(), "keep me");
            assert!(!kept.is_large_file_mode());
            assert!(!performance.jobs_ui().progress_bar().is_visible());
            window.destroy();
        });
    }

    #[test]
    fn t088_decoder_error_leaves_current_buffer_and_reports_without_progress() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("decode-error");
            let invalid = scratch.path("invalid.txt");
            fs::write(&invalid, b"ok\xFFno").unwrap();

            let (window, shell, performance) = new_shell_with_policy(fast_policy(1024));
            let sentinel = shell.current().unwrap();
            sentinel.engine().load("existing buffer");
            pump();
            // A new placeholder is allocated because the current tab is not
            // pristine. The decoder failure must not touch it or the sentinel.
            let target = shell.open_path_async(&invalid).unwrap();
            wait_until("decoder error reported", || {
                shell.status_label().text().contains("Could not open")
            });
            wait_until("progress cleared after decoder error", || {
                !performance.jobs_ui().is_active()
                    && performance.async_open_service().stats().workers == 0
            });
            pump();
            assert!(shell.status_label().text().contains("invalid"));
            assert!(shell.tabs().tab(target.id()).is_none());
            let kept = shell.tabs().tab(sentinel.id()).unwrap();
            assert_eq!(kept.engine().text(), "existing buffer");
            assert!(!performance.jobs_ui().progress_bar().is_visible());
            window.destroy();
        });
    }

    /// File > Open uses the same size policy as
    /// launch/drop instead of sending every chosen file through the async
    /// worker. A small chosen file opens immediately and focused; a large file
    /// opens in the bounded viewer; a later small file after large-file work is
    /// still immediate, editable and focused so Copy/Find act on its editor.
    #[test]
    fn t091_file_open_routes_small_sync_large_viewer_and_small_focused_again() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("file-open-policy");
            let small = scratch.path("saved.json");
            let small_text = "{\"saved\":true}\n";
            fs::write(&small, small_text).unwrap();
            let medium = scratch.path("medium.txt");
            let medium_text = ordinary_fixture(
                &medium,
                (crate::shell::SYNC_OPEN_MAX_BYTES + 64 * 1024) as usize,
                "medium",
            );
            let large = scratch.path("large.log");
            let mut large_text = String::new();
            let mut line = 0usize;
            while large_text.len() < 600 * 1024 {
                large_text.push_str(&format!("large-{line:07} alpha beta gamma delta epsilon\n"));
                line += 1;
            }
            fs::write(&large, &large_text).unwrap();

            let policy = PerformancePolicy {
                async_open: AsyncOpenLimits {
                    chunk_bytes: 64 * 1024,
                    progress_step_bytes: 64 * 1024,
                    progress_capacity: 1024,
                    ..AsyncOpenLimits::default()
                },
                large_file_bytes: 512 * 1024,
                large_view_bytes: 512 * 1024,
                search_max_file_bytes: 1024 * 1024,
                window_bytes: 4096,
                ..PerformancePolicy::default()
            };
            let (window, shell, _performance) = new_shell_with_policy(policy);

            let small_tab = shell.open_path_routed(&small, None).unwrap();
            assert!(
                !shell.is_open_pending(&small_tab),
                "small chosen file must open synchronously"
            );
            assert_eq!(small_tab.engine().text(), small_text);
            assert!(small_tab.large_view().is_none());
            assert!(small_tab.engine().view().is_editable());
            assert_eq!(shell.current().unwrap().id(), small_tab.id());
            pump();
            assert!(
                small_tab.has_editor_focus(),
                "small chosen file must leave keyboard focus in its editor"
            );

            let large_tab = shell.open_path_routed(&large, None).unwrap();
            assert!(!shell.is_open_pending(&large_tab));
            let large_view = large_tab
                .large_view()
                .expect("large chosen file opens in the bounded viewer");
            assert_eq!(
                large_view.viewer().file_len(),
                large_text.len() as u64,
                "viewer reads the chosen large file without a full GTK buffer"
            );
            assert!(large_tab.engine().text().is_empty());

            let medium_tab = shell.open_path_routed(&medium, None).unwrap();
            assert!(
                shell.is_open_pending(&medium_tab),
                "ordinary chosen file above the sync limit loads in background"
            );
            wait_until("chosen medium file installed", || {
                shell
                    .tabs()
                    .tab(medium_tab.id())
                    .is_some_and(|tab| tab.engine().text() == medium_text)
            });
            pump();
            assert!(!shell.is_open_pending(&medium_tab));
            assert!(medium_tab.engine().view().is_editable());

            // Small-file behavior after large-viewer and background work:
            // immediate editable content, active tab and editor focus.
            let small_again = scratch.path("again.json");
            fs::write(&small_again, "{\"again\":1}\n").unwrap();
            let again = shell.open_path_routed(&small_again, None).unwrap();
            assert!(
                !shell.is_open_pending(&again),
                "small file after large-file work stays synchronous"
            );
            assert!(again.large_view().is_none());
            assert!(again.engine().view().is_editable());
            assert_eq!(again.engine().text(), "{\"again\":1}\n");
            pump();
            assert_eq!(shell.current().unwrap().id(), again.id());
            assert!(
                again.has_editor_focus(),
                "focus returns to the small editor after large-file work"
            );
            assert!(large_tab.large_view().is_some());
            assert!(large_tab.engine().text().is_empty());
            window.destroy();
        });
    }

    /// True when keyboard focus of `window` is `widget` or inside it (GtkEntry
    /// forwards focus to its internal text child).
    fn focus_within(window: &gtk::Window, widget: &impl IsA<gtk::Widget>) -> bool {
        let widget = widget.as_ref();
        gtk::prelude::GtkWindowExt::focus(window)
            .is_some_and(|focus| &focus == widget || focus.is_ancestor(widget))
    }

    fn assert_input_kept_selected(entry: &gtk::Entry, typed: &str, what: &str) {
        assert_eq!(entry.text().as_str(), typed, "{what}: input changed");
        let chars = typed.chars().count() as i32;
        assert_eq!(
            entry.selection_bounds(),
            Some((0, chars)),
            "{what}: rejected input must stay fully selected"
        );
    }

    /// Regression (T091 fix-26): rejecting Go to Line input (non-numeric,
    /// zero, past the end) or a refused large-file query must not rewrite the
    /// typed text or move focus away from the field. The text stays focused
    /// and fully selected for correction, through the real `win.goto-line`
    /// action, the dialog's Enter/Go handlers, the viewer's Find button and
    /// the routed F3 command; a valid line still closes the dialog and
    /// returns focus to the document.
    #[test]
    fn t091_rejected_input_keeps_text_focus_and_selection() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("rejected-input");
            let policy = PerformancePolicy {
                large_file_bytes: 64 * 1024,
                large_view_bytes: 64 * 1024,
                search_max_file_bytes: 1024 * 1024,
                window_bytes: 4096,
                ..PerformancePolicy::default()
            };
            let (window, shell, _performance) = new_shell_with_policy(policy);

            // ---- Ordinary document ----
            let tab = shell.current().unwrap();
            let original = "one\ntwo\nthree\n";
            tab.engine().load(original);
            let buffer = tab.engine().buffer().clone();
            buffer.place_cursor(&buffer.start_iter());
            let version = tab.engine().version();
            window.activate_action("win.goto-line", None).unwrap();
            pump();
            let dialog = shell.go_to_line_dialog().expect("Go to Line dialog open");
            for typed in ["abc", "0", "12x", "99"] {
                dialog.entry().set_text(typed);
                dialog.entry().set_position(-1);
                dialog.entry().emit_activate();
                pump();
                assert!(
                    shell.go_to_line_dialog().is_some(),
                    "{typed}: invalid input keeps the dialog open"
                );
                assert_input_kept_selected(dialog.entry(), typed, typed);
                assert!(
                    focus_within(dialog.window(), dialog.entry()),
                    "{typed}: the line field must keep keyboard focus"
                );
                assert!(dialog.input_has_focus(), "{typed}: input focus helper");
                assert_eq!(tab.engine().text(), original, "{typed}: document changed");
                assert_eq!(tab.engine().version(), version, "{typed}: version changed");
                assert_eq!(buffer.cursor_position(), 0, "{typed}: caret moved");
            }
            assert!(dialog
                .message_label()
                .text()
                .contains("outside the document"));
            // The Go button reports the same way and refocuses the field.
            dialog.entry().set_text("nope");
            dialog.go_button().emit_clicked();
            pump();
            assert_input_kept_selected(dialog.entry(), "nope", "Go button");
            assert!(focus_within(dialog.window(), dialog.entry()));
            assert!(dialog
                .message_label()
                .text()
                .contains("Enter a line number"));
            // Re-presenting with Ctrl+G keeps the pending text selected.
            window.activate_action("win.goto-line", None).unwrap();
            pump();
            assert_input_kept_selected(dialog.entry(), "nope", "re-present");
            // A valid line closes the dialog and focuses the editor at line 2.
            dialog.entry().set_text("2");
            dialog.entry().emit_activate();
            pump();
            assert!(shell.go_to_line_dialog().is_none());
            assert_eq!(buffer.iter_at_mark(&buffer.get_insert()).line(), 1);
            assert!(tab.has_editor_focus(), "valid line returns focus to editor");
            assert_eq!(tab.engine().text(), original);

            // ---- Large-file viewer ----
            let large = scratch.path("large.log");
            let mut large_text = String::new();
            let mut line = 0usize;
            while large_text.len() < 128 * 1024 {
                large_text.push_str(&format!("row-{line:06} alpha beta gamma\n"));
                line += 1;
            }
            fs::write(&large, &large_text).unwrap();
            let large_tab = shell.open_path_routed(&large, None).unwrap();
            let view = large_tab.large_view().expect("large viewer");
            wait_until("viewer indexed", || view.viewer().index_progress().complete);
            pump();
            let total = view.viewer().status().total_lines.unwrap();
            let first_before = view.viewer().first_line();

            window.activate_action("win.goto-line", None).unwrap();
            pump();
            let dialog = shell.go_to_line_dialog().expect("dialog for viewer");
            let past = (total + 7).to_string();
            dialog.entry().set_text(&past);
            dialog.entry().emit_activate();
            pump();
            assert!(shell.go_to_line_dialog().is_some());
            assert_input_kept_selected(dialog.entry(), &past, "past EOF");
            assert!(
                focus_within(dialog.window(), dialog.entry()),
                "past-EOF rejection keeps focus in the field"
            );
            assert!(
                !view.viewer().text_view().is_focus(),
                "a rejected line must not move focus to the viewer"
            );
            assert_eq!(view.viewer().first_line(), first_before);
            dialog.entry().set_text("5");
            dialog.entry().emit_activate();
            pump();
            assert!(shell.go_to_line_dialog().is_none());
            assert_eq!(view.viewer().first_line(), 4);
            assert!(view.viewer().text_view().is_focus());

            // Refused query from the viewer's Find button.
            let query = "(unclosed";
            view.regex_toggle().set_active(true);
            view.search_entry().set_text(query);
            view.focus();
            view.find_button().emit_clicked();
            pump();
            assert!(
                matches!(
                    view.search_state(),
                    super::large::LargeSearchState::Unsupported(_)
                ),
                "invalid regex is refused: {:?}",
                view.search_label().text()
            );
            assert!(view.query_was_rejected());
            assert_input_kept_selected(view.search_entry(), query, "Find button");
            assert!(focus_within(&window, view.search_entry()));

            // Refused query from the routed F3 command while the viewer has
            // focus: the field takes focus with the query selected.
            view.focus();
            pump();
            assert!(view.viewer().text_view().is_focus());
            window.activate_action("win.find-next", None).unwrap();
            pump();
            assert_input_kept_selected(view.search_entry(), query, "F3");
            assert!(focus_within(&window, view.search_entry()));
            assert!(!view.viewer().text_view().is_focus());

            // Small-file editing still works after the viewer interaction.
            shell.show_tab(&tab);
            pump();
            assert!(tab.has_editor_focus());
            assert_eq!(tab.engine().text(), original);
            window.destroy();
        });
    }

    /// Open the Go to Line dialog through the real `win.goto-line` action and
    /// return weak references to its window and its signal-owning widgets.
    /// The caller's strong clone is dropped before returning, so only the
    /// shell (and GTK) keep the dialog alive.
    fn open_go_to_line_weak(
        window: &gtk::Window,
        shell: &Rc<Shell>,
    ) -> (
        glib::WeakRef<gtk::Window>,
        glib::WeakRef<gtk::Entry>,
        glib::WeakRef<gtk::Button>,
        glib::WeakRef<gtk::Button>,
    ) {
        window.activate_action("win.goto-line", None).unwrap();
        pump();
        let dialog = shell.go_to_line_dialog().expect("Go to Line dialog open");
        (
            dialog.window().downgrade(),
            dialog.entry().downgrade(),
            dialog.go_button().downgrade(),
            dialog.cancel_button().downgrade(),
        )
    }

    fn assert_dialog_finalized(
        what: &str,
        refs: &(
            glib::WeakRef<gtk::Window>,
            glib::WeakRef<gtk::Entry>,
            glib::WeakRef<gtk::Button>,
            glib::WeakRef<gtk::Button>,
        ),
    ) {
        wait_until(&format!("{what}: dialog finalized"), || {
            refs.0.upgrade().is_none()
                && refs.1.upgrade().is_none()
                && refs.2.upgrade().is_none()
                && refs.3.upgrade().is_none()
        });
    }

    /// Regression (T091 fix-29): every closed Go to Line dialog must be
    /// finalized. The Entry/Go handlers used to own a `GoToLineDialog` clone
    /// and Cancel a strong clone of its parent window, so each dialog kept
    /// itself alive after closing (three opens => three leaked windows). A
    /// WeakRef to the dialog window (and its signal-owning children) becomes
    /// empty after a valid submit via Enter and via Go, after Cancel and after
    /// a window-manager close, while accepted/rejected input behaviour is
    /// unchanged and the next dialog still works.
    #[test]
    fn t091_go_to_line_dialog_is_released_after_close() {
        gtk_thread::run(|| {
            let (window, shell, _performance) = new_shell_with_policy(PerformancePolicy::default());
            let tab = shell.current().unwrap();
            let original = "one\ntwo\nthree\nfour\n";
            tab.engine().load(original);
            let buffer = tab.engine().buffer().clone();
            let line_of_cursor = || buffer.iter_at_mark(&buffer.get_insert()).line();

            // Three normal Enter submissions of line 2, as in the native audit.
            for round in 0..3 {
                buffer.place_cursor(&buffer.start_iter());
                let refs = open_go_to_line_weak(&window, &shell);
                let entry = refs.1.upgrade().unwrap();
                entry.set_text("2");
                entry.emit_activate();
                drop(entry);
                pump();
                assert!(shell.go_to_line_dialog().is_none(), "round {round}");
                assert_eq!(line_of_cursor(), 1, "round {round}: caret on line 2");
                assert!(tab.has_editor_focus(), "round {round}: editor focus");
                assert_dialog_finalized(&format!("Enter round {round}"), &refs);
            }

            // Rejected input keeps the dialog; a later Go click closes it.
            buffer.place_cursor(&buffer.start_iter());
            let refs = open_go_to_line_weak(&window, &shell);
            {
                let entry = refs.1.upgrade().unwrap();
                entry.set_text("0");
                entry.emit_activate();
                pump();
                let dialog = shell.go_to_line_dialog().expect("rejected keeps dialog");
                assert_eq!(dialog.entry().text().as_str(), "0");
                assert!(dialog
                    .message_label()
                    .text()
                    .contains("Enter a line number"));
                assert!(dialog.input_has_focus());
                assert_eq!(line_of_cursor(), 0, "rejected input moves nothing");
                entry.set_text("3");
                refs.2.upgrade().unwrap().emit_clicked();
            }
            pump();
            assert!(shell.go_to_line_dialog().is_none());
            assert_eq!(line_of_cursor(), 2);
            assert_dialog_finalized("Go button", &refs);

            // Cancel closes without moving the caret and releases the dialog.
            let refs = open_go_to_line_weak(&window, &shell);
            refs.1.upgrade().unwrap().set_text("1");
            refs.3.upgrade().unwrap().emit_clicked();
            pump();
            assert!(shell.go_to_line_dialog().is_none());
            assert_eq!(line_of_cursor(), 2, "Cancel keeps the caret");
            assert!(tab.has_editor_focus(), "Cancel returns focus to editor");
            assert_dialog_finalized("Cancel", &refs);

            // Window-manager close takes the shared close-request path.
            let refs = open_go_to_line_weak(&window, &shell);
            refs.0.upgrade().unwrap().close();
            pump();
            assert!(shell.go_to_line_dialog().is_none());
            assert_eq!(line_of_cursor(), 2);
            assert_dialog_finalized("close request", &refs);

            // A fresh dialog after all of the above still navigates.
            let refs = open_go_to_line_weak(&window, &shell);
            let entry = refs.1.upgrade().unwrap();
            entry.set_text("4");
            entry.emit_activate();
            drop(entry);
            pump();
            assert_eq!(line_of_cursor(), 3);
            assert_dialog_finalized("final submit", &refs);
            assert_eq!(tab.engine().text(), original);
            window.destroy();
        });
    }

    /// Regression (T091 fix-14): opening a large file through the normal
    /// routed Open path must not grow the 960x680 main window. The viewer's
    /// default 40 rendered lines used to become the window's minimum height,
    /// so the release benchmark saw 960x994 and never matched the empty-editor
    /// reference frame. The window keeps its size, and a small file opened
    /// afterwards still gets its editable editor.
    #[test]
    fn t091_large_viewer_open_keeps_main_window_size() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("viewer-window-size");
            let large = scratch.path("large.log");
            let mut large_text = String::new();
            let mut line = 0usize;
            while large_text.len() < 600 * 1024 {
                large_text.push_str(&format!("large-{line:07} alpha beta gamma delta epsilon\n"));
                line += 1;
            }
            fs::write(&large, &large_text).unwrap();
            let policy = PerformancePolicy {
                large_file_bytes: 512 * 1024,
                large_view_bytes: 512 * 1024,
                window_bytes: 4096,
                ..PerformancePolicy::default()
            };
            let (window, shell, _performance) = new_shell_with_policy(policy);
            assert_eq!(window.default_height(), 680);
            let (empty_min, _, _, _) = window.measure(gtk::Orientation::Vertical, 960);
            assert!(empty_min <= 680, "empty editor minimum {empty_min}");
            let empty_height = window.height();

            let large_tab = shell.open_path_routed(&large, None).unwrap();
            let view = large_tab
                .large_view()
                .expect("large file opens in the bounded viewer");
            pump();
            assert!(view.viewer().rendered_first_line().is_some());
            let (text_min, _, _, _) = view
                .viewer()
                .text_view()
                .measure(gtk::Orientation::Vertical, -1);
            let (large_min, _, _, _) = window.measure(gtk::Orientation::Vertical, 960);
            assert!(
                large_min <= 680,
                "large viewer raised the window minimum height to {large_min} \
                 (rendered lines need {text_min})"
            );
            if empty_height > 0 {
                assert_eq!(
                    window.height(),
                    empty_height,
                    "opening a large file must not resize the main window"
                );
            }

            let small = scratch.path("after.txt");
            fs::write(&small, "after large\n").unwrap();
            let small_tab = shell.open_path_routed(&small, None).unwrap();
            assert!(small_tab.large_view().is_none());
            assert!(small_tab.engine().view().is_editable());
            assert_eq!(small_tab.engine().text(), "after large\n");
            pump();
            if empty_height > 0 {
                assert_eq!(window.height(), empty_height);
            }
            window.destroy();
        });
    }

    /// Regression (T091 fix-24): `start_open` stats the path before spawning
    /// the worker, but a file that grows (or is replaced) past the viewer
    /// threshold while the worker reads must still open in the bounded
    /// read-only viewer. It must neither install the full content into the
    /// editable buffer nor fail as TooLarge once it passes `max_file_bytes`.
    #[test]
    fn t091_async_open_routes_file_growing_past_viewer_threshold() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("async-grow-viewer");
            let path = scratch.path("growing.log");
            let _ = ordinary_fixture(&path, 32 * 1024, "grow");
            let policy = PerformancePolicy {
                async_open: AsyncOpenLimits {
                    max_file_bytes: 256 * 1024,
                    chunk_bytes: 1,
                    progress_step_bytes: 1024 * 1024,
                    progress_capacity: 64,
                    ..AsyncOpenLimits::default()
                },
                large_file_bytes: 16 * 1024,
                large_view_bytes: 128 * 1024,
                search_max_file_bytes: 1024 * 1024,
                window_bytes: 4096,
                ..PerformancePolicy::default()
            };
            let (window, shell, _performance) = new_shell_with_policy(policy);
            let sentinel = shell.current().unwrap();
            sentinel.engine().load("keep me");
            pump();

            // The initial stat sees 32 KiB, below the 128 KiB viewer limit.
            let target = shell.open_path_async(&path).unwrap();
            let target_id = target.id();
            assert_ne!(target_id, sentinel.id());
            assert!(shell.is_open_pending(&target));

            // Grow past both the viewer threshold and the 256 KiB async limit
            // while the one-byte-chunk worker is reading.
            {
                use std::io::Write;
                let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
                file.write_all(&vec![b'h'; 256 * 1024]).unwrap();
            }
            let final_len = fs::metadata(&path).unwrap().len();
            assert!(final_len > 256 * 1024, "fixture must cross max_file_bytes");

            wait_until("growing async open routed to large viewer", || {
                shell
                    .tabs()
                    .tab(target_id)
                    .is_some_and(|tab| tab.large_view().is_some() && !shell.is_open_pending(&tab))
            });
            pump();
            let tab = shell.tabs().tab(target_id).expect("bound tab kept");
            let view = tab.large_view().expect("growing file routed to viewer");
            assert_eq!(view.viewer().file_len(), final_len);
            assert!(tab.engine().text().is_empty());
            assert!(tab.is_large_file_mode());
            assert!(tab.is_read_only());
            assert!(
                shell.status_label().text().contains("large file"),
                "status: {}",
                shell.status_label().text()
            );
            assert_eq!(sentinel.engine().text(), "keep me");
            assert_eq!(shell.tabs().len(), 2, "routed open must reuse its tab");
            window.destroy();
        });
    }
}
