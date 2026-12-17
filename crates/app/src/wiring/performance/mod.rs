//! T088 performance wiring: background loading, shared progress/cancellation,
//! per-tab rendering/edit budgets and the large-file policy.
//!
//! * Ordinary Open (the production file chooser and `open_path_async`) uses
//!   [`AsyncOpenService`] so reading/decoding never blocks the GTK thread.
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

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use rustpad_editor::budgets::RenderBudgetController;
use rustpad_search::walk::DEFAULT_MAX_FILE_SIZE as DEFAULT_SEARCH_MAX_FILE_BYTES;
use rustpad_storage::async_open::{
    AsyncOpenLimits, AsyncOpenService, OpenPhase, OperationId, TabId,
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

/// Visible budgets and policies used by the performance wiring. All limits
/// are stored normalized to positive values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerformancePolicy {
    pub job_budget: JobBudget,
    pub async_open: AsyncOpenLimits,
    /// Files strictly larger than this open read-only under the large-file
    /// policy and pause rendering features through the per-tab budget.
    pub large_file_bytes: u64,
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
            search_max_file_bytes: DEFAULT_SEARCH_MAX_FILE_BYTES,
            window_bytes: DEFAULT_WINDOW_BYTES,
        }
    }
}

impl PerformancePolicy {
    pub fn normalized(mut self) -> Self {
        self.job_budget = self.job_budget.normalized();
        self.async_open.max_file_bytes = self.async_open.max_file_bytes.max(1);
        self.async_open.chunk_bytes = self.async_open.chunk_bytes.max(1);
        self.async_open.max_in_flight = self.async_open.max_in_flight.max(1);
        self.async_open.handoff_capacity = self
            .async_open
            .handoff_capacity
            .max(self.async_open.max_in_flight);
        self.async_open.progress_capacity = self.async_open.progress_capacity.max(1);
        if self.async_open.progress_step_bytes == 0 {
            self.async_open.progress_step_bytes = self.async_open.chunk_bytes as u64;
        }
        self.large_file_bytes = self.large_file_bytes.max(1);
        self.search_max_file_bytes = self.search_max_file_bytes.max(1);
        self.window_bytes = self.window_bytes.max(1);
        self
    }

    /// True when a file of `bytes` bytes is governed by the read-only
    /// large-file policy.
    pub fn large_file_read_only(&self, bytes: u64) -> bool {
        bytes > self.large_file_bytes
    }
}

#[derive(Clone)]
struct OpenTask {
    tab: TabId,
    document: DocumentId,
    operation: OperationId,
    activity: u64,
    created_placeholder: bool,
    explicit_encoding: bool,
    path: PathBuf,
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
        }
        self.refresh_budget();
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
        // Reuse the current pristine tab unless it is already loading another
        // document; concurrent opens therefore get separate bound tabs.
        let reuse = {
            let opens = self.opens.borrow();
            shell.current().filter(|tab| {
                tab.is_pristine() && !opens.values().any(|task| task.document == tab.id())
            })
        };
        let (tab, created_placeholder) = match reuse {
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
                        path: path.to_path_buf(),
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
            match completion.result {
                Ok(opened) => {
                    shell.install_async_opened(&tab, opened, task.explicit_encoding);
                }
                Err(failure) => {
                    // Failures never destroy the existing buffer. A pristine
                    // placeholder that was created only for this open is
                    // removed so the next open behaves like the synchronous
                    // path (where failed opens do not leave tabs behind).
                    let remove_placeholder = task.created_placeholder && tab.is_pristine();
                    shell.show_status(
                        StatusKind::Error,
                        format!("Could not open {}: {failure}", task.path.display()),
                    );
                    if remove_placeholder {
                        shell.tabs().close(task.document);
                    }
                    shell.focus_editor();
                }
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
        let search = self
            .search
            .borrow()
            .clone()
            .or_else(|| self.shell.upgrade().and_then(|shell| shell.search()));
        if let Some(search) = search {
            search.cancel_all();
        }
        self.jobs_ui.clear_activities();
        let scheduler = self.scheduler.clone();
        std::thread::spawn(move || scheduler.shutdown());
    }

    fn refresh_budget(&self) {
        let policy = &self.policy;
        let stats = self.scheduler.stats();
        let mut text = format!(
            "Budgets: {} workers ({} background), queue {}/{} jobs, results {}/{} batches {}/{} items {}/{} bytes, open ≤ {} ({} in flight), large > {} read-only, search ≤ {}, window {}",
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
                    .map_or(true, |tab| tab.engine().text().is_empty())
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
}
