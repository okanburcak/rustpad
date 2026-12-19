//! T091 large-file integration: the read-only viewer tab, its cancellable
//! streaming search and the Go to Line command.
//!
//! Files above [`super::PerformancePolicy::large_view_bytes`] never reach the
//! editable `SourceEngine` path. Normal launch, File > Open, file drops,
//! recent files, the folder panel and session restore stat the path first
//! (see `Shell::open_path_with_encoding`) and attach a [`LargeFileTab`]
//! instead of reading the file:
//!
//! * the verified [`LargeFileViewer`] keeps only the visible lines in a GTK
//!   buffer and indexes the file in bounded main-loop ticks;
//! * a search bar runs [`rustpad_search::large`] on a worker thread. Events
//!   travel through a bounded channel (the worker blocks instead of growing a
//!   queue), progress is published through the shared [`JobsUi`] so the one
//!   Cancel button stops it, and retained hits are bounded by count and
//!   bytes. Completed results are reused only while the viewer's
//!   [`SourceVersion`] still matches the version the worker searched;
//! * unsupported regular expressions are explained in the bar before any byte
//!   is read and are never silently rewritten into another pattern;
//! * Copy, Select All, Find, Find Next/Previous, Replace and Go to Line are
//!   routed to the active viewer. Navigation uses the viewer's bounded
//!   `scroll_to_line`, so a jump into the unindexed part of a 1 GB file never
//!   scans the whole file inside one input event.
//!
//! All coordinates (selection, copy, hits) are original file byte offsets.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use rustpad_editor::large_view::{
    format_bytes, IndexingEvent, LargeFileViewer, LargeViewConfig, LargeViewError,
};
use rustpad_search::large::{
    check_query, retained_hit_cost, run_search, LargeSearchError, LargeSearchEvent, LargeSearchHit,
    LargeSearchOptions, LargeSearchProgress, LargeSearchRequest, LargeSearchSummary,
};
use rustpad_search::SearchQuery;
use rustpad_storage::windows::SourceVersion;

use crate::jobs::{JobError, JobHandle, JobScheduler, JobSpec};
use crate::jobs_ui::JobsUi;
use crate::ports::StatusKind;
use crate::shell::Shell;
use crate::wiring::search::deliver_search_message;

/// Worker-to-GTK messages kept in flight at most (the worker blocks beyond).
pub const SEARCH_CHANNEL_CAPACITY: usize = 32;
/// Minimum scanned bytes between two progress messages from the worker.
pub const SEARCH_PROGRESS_STEP_BYTES: u64 = 8 * 1024 * 1024;
/// Messages handled per main-loop tick so a fast worker cannot starve GTK.
const MESSAGES_PER_TICK: usize = 64;
const POLL_INTERVAL: Duration = Duration::from_millis(15);

/// Optional automation hook used by the benchmark runner. When set to a file
/// path, the viewer publishes its search state (`running`, `complete`,
/// `cancelled`, `failed`, `unsupported`) to that file. `running` is written
/// before the scanning repaint. A Find Next result publishes `selected`
/// after GTK paints the selected match. Other terminal states follow their
/// respective repaints. Unset during normal use.
pub const SEARCH_STATUS_OUT_ENV: &str = "RUSTPAD_LARGE_SEARCH_STATUS_OUT";

fn search_state_key(state: &LargeSearchState) -> &'static str {
    match state {
        LargeSearchState::Idle => "idle",
        LargeSearchState::Running { .. } => "running",
        LargeSearchState::Complete { matches: 0, .. } => "no_match",
        LargeSearchState::Complete { .. } => "complete",
        LargeSearchState::Cancelled => "cancelled",
        LargeSearchState::Unsupported(_) => "unsupported",
        LargeSearchState::Failed(_) => "failed",
    }
}

fn search_status_out_path() -> Option<PathBuf> {
    std::env::var_os(SEARCH_STATUS_OUT_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn write_search_status(path: &Path, key: &str) {
    let temp = path.with_extension("status.tmp");
    if std::fs::write(&temp, key).is_ok() {
        let _ = std::fs::rename(&temp, path);
    }
}

/// The documented query model shown next to the large-file search field.
pub const QUERY_MODEL_TEXT: &str = "Large-file search: literal text (match case optional), or a \
bounded regular expression — literals, '.', classes, groups, alternation, anchors, \\b and \
bounded {m,n}/? repeats. Unbounded '*', '+' and '{m,}', lookaround, backreferences, \\K/\\R/\\X, \
verbs and patterns that can match empty text are rejected with a reason, never rewritten.";

fn entry_has_focus(entry: &gtk::Entry) -> bool {
    entry.has_focus()
        || entry
            .root()
            .and_then(|root| root.focus())
            .is_some_and(|focus| focus.is_ancestor(entry))
}

fn focus_entry_and_select(entry: &gtk::Entry) {
    let _ = entry.grab_focus();
    let text = entry.text();
    let weak = entry.downgrade();
    // Let GTK process pending X11 primary selection changes before reclaiming
    // the selection. Skip it if the user has since changed the text or focus.
    glib::idle_add_local_once(move || {
        if let Some(entry) = weak.upgrade() {
            if entry.is_mapped() && entry.text() == text && entry_has_focus(&entry) {
                entry.select_region(0, -1);
            }
        }
    });
}

/// Observable state of a viewer search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LargeSearchState {
    Idle,
    Running {
        scanned: u64,
        total: u64,
        matches: usize,
    },
    Complete {
        matches: usize,
        retained: usize,
        truncated: bool,
    },
    Cancelled,
    /// The query is outside the documented streaming model (or invalid).
    Unsupported(String),
    Failed(String),
}

enum SearchMsg {
    Progress(LargeSearchProgress),
    Batch(Vec<LargeSearchHit>),
    Done(Result<LargeSearchSummary, LargeSearchError>),
}

struct SearchRun {
    id: u64,
    job: JobHandle,
    receiver: Receiver<SearchMsg>,
    activity: Option<u64>,
    query: SearchQuery,
    hits: Vec<LargeSearchHit>,
    retained_bytes: usize,
    truncated: bool,
    /// Navigation requested before results arrive. True advances forward.
    jump_forward: Option<bool>,
}

struct SearchResults {
    query: SearchQuery,
    version: SourceVersion,
    hits: Vec<LargeSearchHit>,
    truncated: bool,
    matches: usize,
}

struct LargeInner {
    viewer: LargeFileViewer,
    path: PathBuf,
    root: gtk::Box,
    entry: gtk::Entry,
    case_sensitive: gtk::CheckButton,
    regex: gtk::CheckButton,
    find_button: gtk::Button,
    previous_button: gtk::Button,
    next_button: gtk::Button,
    cancel_button: gtk::Button,
    reload_button: gtk::Button,
    search_label: gtk::Label,
    model_label: gtk::Label,
    options: LargeSearchOptions,
    jobs: RefCell<Option<JobsUi>>,
    scheduler: RefCell<Option<JobScheduler>>,
    run: RefCell<Option<SearchRun>>,
    results: RefCell<Option<SearchResults>>,
    state: RefCell<LargeSearchState>,
    next_run: Cell<u64>,
    search_paint: RefCell<Option<(gtk::gdk::FrameClock, glib::SignalHandlerId)>>,
    /// Shared-progress activity representing background viewer indexing,
    /// so the one Cancel button is enabled and stops it.
    index_activity: Cell<Option<u64>>,
    /// Last whole percent published for indexing (throttles UI updates).
    index_percent: Cell<i64>,
}

impl Drop for LargeInner {
    fn drop(&mut self) {
        if let Some((clock, handler)) = self.search_paint.get_mut().take() {
            clock.disconnect(handler);
        }
        if let (Some(jobs), Some(activity)) =
            (self.jobs.get_mut().as_ref(), self.index_activity.take())
        {
            jobs.finish_activity(activity);
        }
        // Closing the tab detaches the worker: it observes the cancellation
        // (and the dropped receiver) and exits without touching GTK.
        if let Some(run) = self.run.get_mut().take() {
            if let Some(scheduler) = self.scheduler.get_mut().as_ref() {
                scheduler.cancel(run.job.id());
            }
            if let (Some(jobs), Some(activity)) = (self.jobs.get_mut().as_ref(), run.activity) {
                jobs.finish_activity(activity);
            }
        }
    }
}

/// A read-only large-file viewer tab body: search bar plus viewer.
#[derive(Clone)]
pub struct LargeFileTab {
    inner: Rc<LargeInner>,
}

impl LargeFileTab {
    /// Open `path` in the virtualized viewer. Only bounded windows are read;
    /// must run on the GTK main thread.
    pub fn open(
        path: &Path,
        config: LargeViewConfig,
        options: LargeSearchOptions,
    ) -> Result<Self, LargeViewError> {
        let viewer = LargeFileViewer::open_with_config(path, config)?;

        let root = gtk::Box::new(gtk::Orientation::Vertical, 2);
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.add_css_class(LARGE_FILE_CSS_CLASS);

        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let entry = gtk::Entry::new();
        entry.set_hexpand(true);
        entry.set_placeholder_text(Some("Search the large file"));
        let case_sensitive = gtk::CheckButton::with_label("Match case");
        case_sensitive.set_active(true);
        let regex = gtk::CheckButton::with_label("Regex");
        let find_button = gtk::Button::with_label("Find");
        let previous_button = gtk::Button::with_label("Previous");
        let next_button = gtk::Button::with_label("Next");
        let cancel_button = gtk::Button::with_label("Cancel");
        cancel_button.set_sensitive(false);
        let reload_button = gtk::Button::with_label("Reload");
        reload_button.set_tooltip_text(Some(
            "Reopen the file after it changed on disk (search results are discarded)",
        ));
        for widget in [
            entry.upcast_ref::<gtk::Widget>(),
            case_sensitive.upcast_ref(),
            regex.upcast_ref(),
            find_button.upcast_ref(),
            previous_button.upcast_ref(),
            next_button.upcast_ref(),
            cancel_button.upcast_ref(),
            reload_button.upcast_ref(),
        ] {
            bar.append(widget);
        }

        let search_label = gtk::Label::new(Some("No search yet"));
        search_label.set_xalign(0.0);
        search_label.set_wrap(true);
        let model_label = gtk::Label::new(Some(QUERY_MODEL_TEXT));
        model_label.set_xalign(0.0);
        model_label.set_wrap(true);
        model_label.add_css_class("dim-label");

        root.append(&bar);
        root.append(&search_label);
        root.append(&model_label);
        root.append(viewer.container());

        let inner = Rc::new(LargeInner {
            viewer,
            path: path.to_path_buf(),
            root,
            entry,
            case_sensitive,
            regex,
            find_button,
            previous_button,
            next_button,
            cancel_button,
            reload_button,
            search_label,
            model_label,
            options,
            jobs: RefCell::default(),
            scheduler: RefCell::default(),
            run: RefCell::default(),
            results: RefCell::default(),
            state: RefCell::new(LargeSearchState::Idle),
            next_run: Cell::new(0),
            search_paint: RefCell::default(),
            index_activity: Cell::new(None),
            index_percent: Cell::new(-1),
        });
        let view = Self { inner };
        // Publish the initial state to the optional automation hook so the
        // benchmark can tell a viewer build (which supports completion
        // reporting) from an older editor-only build before starting a search.
        view.set_state(LargeSearchState::Idle, "No search yet");
        view.connect_signals();
        let weak = Rc::downgrade(&view.inner);
        view.inner
            .viewer
            .set_indexing_observer(Some(Rc::new(move |event: IndexingEvent| {
                if let Some(view) = Self::from_weak(&weak) {
                    view.on_indexing(event);
                }
            })));
        Ok(view)
    }

    fn display_name(&self) -> String {
        self.inner
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.inner.path.display().to_string())
    }

    fn begin_index_activity(&self) {
        if self.inner.index_activity.get().is_some() {
            return;
        }
        let jobs = self.inner.jobs.borrow().clone();
        let Some(jobs) = jobs else {
            return;
        };
        let activity = jobs.allocate_id();
        jobs.begin_activity(activity, format!("Indexing {}", self.display_name()));
        self.inner.index_activity.set(Some(activity));
        self.inner.index_percent.set(-1);
        self.publish_index_progress(self.inner.viewer.index_progress());
    }

    fn finish_index_activity(&self) {
        let Some(activity) = self.inner.index_activity.take() else {
            return;
        };
        if let Some(jobs) = self.inner.jobs.borrow().as_ref() {
            jobs.finish_activity(activity);
        }
    }

    fn publish_index_progress(&self, progress: rustpad_storage::line_index::IndexProgress) {
        let Some(activity) = self.inner.index_activity.get() else {
            return;
        };
        let percent = progress.percent().floor() as i64;
        if percent == self.inner.index_percent.get() {
            return;
        }
        self.inner.index_percent.set(percent);
        if let Some(jobs) = self.inner.jobs.borrow().as_ref() {
            jobs.update_activity(
                activity,
                Some(progress.fraction()),
                Some(format!(
                    "{} of {} · {} lines",
                    format_bytes(progress.bytes_scanned),
                    format_bytes(progress.total_bytes),
                    progress.lines_seen
                )),
            );
        }
    }

    fn on_indexing(&self, event: IndexingEvent) {
        match event {
            IndexingEvent::Started(progress) => {
                self.begin_index_activity();
                self.publish_index_progress(progress);
            }
            IndexingEvent::Progress(progress) => self.publish_index_progress(progress),
            IndexingEvent::Stopped(_) => self.finish_index_activity(),
        }
    }

    /// True while background indexing of this viewer is running.
    pub fn is_indexing(&self) -> bool {
        self.inner.viewer.is_indexing()
    }

    /// Stop every background task of this viewer (search and indexing), as
    /// the shared Cancel button does. Returns true when anything stopped.
    pub fn cancel_background_work(&self) -> bool {
        let search = self.cancel_search();
        let indexing = self.inner.viewer.cancel_indexing();
        self.finish_index_activity();
        search || indexing
    }

    fn from_weak(weak: &Weak<LargeInner>) -> Option<Self> {
        weak.upgrade().map(|inner| Self { inner })
    }

    fn connect_signals(&self) {
        let weak = Rc::downgrade(&self.inner);
        let start = move || {
            if let Some(view) = Self::from_weak(&weak) {
                let result = view.find_next().map(|_| ());
                view.keep_rejected_query_focused(&result);
            }
        };
        let start = Rc::new(start);
        {
            let start = start.clone();
            self.inner.entry.connect_activate(move |_| start());
        }
        {
            let weak = Rc::downgrade(&self.inner);
            self.inner.find_button.connect_clicked(move |_| {
                if let Some(view) = Self::from_weak(&weak) {
                    let result = view.start_search_from_entry(true);
                    view.keep_rejected_query_focused(&result);
                }
            });
        }
        {
            let start = start.clone();
            self.inner.next_button.connect_clicked(move |_| start());
        }
        {
            let weak = Rc::downgrade(&self.inner);
            self.inner.previous_button.connect_clicked(move |_| {
                if let Some(view) = Self::from_weak(&weak) {
                    let result = view.find_previous().map(|_| ());
                    view.keep_rejected_query_focused(&result);
                }
            });
        }
        {
            let weak = Rc::downgrade(&self.inner);
            self.inner.cancel_button.connect_clicked(move |_| {
                if let Some(view) = Self::from_weak(&weak) {
                    view.cancel_search();
                }
            });
        }
        {
            let weak = Rc::downgrade(&self.inner);
            self.inner.reload_button.connect_clicked(move |_| {
                if let Some(view) = Self::from_weak(&weak) {
                    let _ = view.reload();
                }
            });
        }
        // Editing the query or its options invalidates retained results; the
        // next Find/Next runs the new query instead of jumping to old hits.
        for toggle in [&self.inner.case_sensitive, &self.inner.regex] {
            let weak = Rc::downgrade(&self.inner);
            toggle.connect_toggled(move |_| {
                if let Some(view) = Self::from_weak(&weak) {
                    view.query_changed();
                }
            });
        }
        let weak = Rc::downgrade(&self.inner);
        self.inner.entry.connect_changed(move |_| {
            if let Some(view) = Self::from_weak(&weak) {
                view.query_changed();
            }
        });
    }

    // ── accessors ─────────────────────────────────────────────

    pub fn widget(&self) -> &gtk::Box {
        &self.inner.root
    }

    pub fn viewer(&self) -> &LargeFileViewer {
        &self.inner.viewer
    }

    pub fn path(&self) -> PathBuf {
        self.inner.path.clone()
    }

    pub fn search_entry(&self) -> &gtk::Entry {
        &self.inner.entry
    }

    pub fn case_toggle(&self) -> &gtk::CheckButton {
        &self.inner.case_sensitive
    }

    pub fn regex_toggle(&self) -> &gtk::CheckButton {
        &self.inner.regex
    }

    pub fn find_button(&self) -> &gtk::Button {
        &self.inner.find_button
    }

    pub fn next_button(&self) -> &gtk::Button {
        &self.inner.next_button
    }

    pub fn previous_button(&self) -> &gtk::Button {
        &self.inner.previous_button
    }

    pub fn cancel_search_button(&self) -> &gtk::Button {
        &self.inner.cancel_button
    }

    pub fn reload_button(&self) -> &gtk::Button {
        &self.inner.reload_button
    }

    pub fn search_label(&self) -> &gtk::Label {
        &self.inner.search_label
    }

    pub fn query_model_label(&self) -> &gtk::Label {
        &self.inner.model_label
    }

    pub fn search_options(&self) -> &LargeSearchOptions {
        &self.inner.options
    }

    /// Route search progress/cancellation through the window's JobsUi.
    /// Indexing that is already running is published immediately.
    pub fn set_jobs_ui(&self, jobs: Option<JobsUi>) {
        self.finish_index_activity();
        *self.inner.jobs.borrow_mut() = jobs;
        if self.inner.viewer.is_indexing() {
            self.begin_index_activity();
        }
    }

    pub(crate) fn set_scheduler(&self, scheduler: &JobScheduler) {
        *self.inner.scheduler.borrow_mut() = Some(scheduler.clone());
    }

    pub fn focus(&self) {
        self.inner.viewer.focus();
    }

    /// Reveal the search field and focus it with its text selected.
    pub fn show_search(&self) {
        focus_entry_and_select(&self.inner.entry);
    }

    /// True when the last Find/Next/Previous refused the typed query itself
    /// (empty, unsupported or invalid) rather than finding no match.
    pub fn query_was_rejected(&self) -> bool {
        match &*self.inner.state.borrow() {
            LargeSearchState::Unsupported(_) => true,
            LargeSearchState::Idle => self.inner.entry.text().is_empty(),
            _ => false,
        }
    }

    /// After a user-triggered search: when the query was refused, keep the
    /// typed text unchanged, focused and fully selected for correction.
    /// Returns true when it took focus.
    fn keep_rejected_query_focused(&self, result: &Result<(), String>) -> bool {
        if result.is_err() && self.query_was_rejected() {
            self.show_search();
            true
        } else {
            false
        }
    }

    pub fn search_state(&self) -> LargeSearchState {
        self.inner.state.borrow().clone()
    }

    pub fn is_searching(&self) -> bool {
        self.inner.run.borrow().is_some()
    }

    /// Retained hits of the last completed search (bounded by the options).
    pub fn result_hits(&self) -> Vec<LargeSearchHit> {
        self.inner
            .results
            .borrow()
            .as_ref()
            .map(|results| results.hits.clone())
            .unwrap_or_default()
    }

    /// Total matches of the last completed search (may exceed the retained
    /// hits when the retention budget truncated them).
    pub fn result_match_count(&self) -> Option<usize> {
        self.inner
            .results
            .borrow()
            .as_ref()
            .map(|results| results.matches)
    }

    fn set_state(&self, state: LargeSearchState, label: impl AsRef<str>) {
        let progress_update = matches!(state, LargeSearchState::Running { .. })
            && matches!(*self.inner.state.borrow(), LargeSearchState::Running { .. });
        *self.inner.state.borrow_mut() = state;
        self.inner.search_label.set_text(label.as_ref());
        let running = self.inner.run.borrow().is_some();
        self.inner.cancel_button.set_sensitive(running);
        if !progress_update {
            self.publish_search_status(None);
        }
    }

    fn publish_search_status(&self, selected: Option<(Range<u64>, u64)>) {
        let Some(path) = search_status_out_path() else {
            return;
        };
        // A newer state or selected match takes over publication on the next
        // frame. In particular, completing a scan and starting its pending
        // jump can happen before either result is painted.
        if let Some((clock, handler)) = self.inner.search_paint.borrow_mut().take() {
            clock.disconnect(handler);
        }
        let expected = self.search_state();
        let key = search_state_key(&expected);
        if matches!(
            expected,
            LargeSearchState::Idle | LargeSearchState::Running { .. }
        ) {
            write_search_status(&path, key);
            return;
        }
        let label = &self.inner.search_label;
        let Some(clock) = label.frame_clock() else {
            return;
        };

        // Publish terminal states only after a frame with the result has been
        // painted. A main-loop idle callback can run before the next frame.
        let weak = Rc::downgrade(&self.inner);
        let id = clock.connect_after_paint(move |clock| {
            let Some(view) = Self::from_weak(&weak) else {
                return;
            };
            let state_key = if *view.inner.state.borrow() != expected {
                None
            } else if let Some((selection, line)) = &selected {
                let viewer = &view.inner.viewer;
                if viewer.selection().as_ref() != Some(selection) || viewer.first_line() != *line {
                    None
                } else if viewer.has_pending_scroll() {
                    // Indexing will schedule another repaint when the selected
                    // line enters the rendered viewport, unless it was cancelled.
                    if viewer.is_indexing() {
                        return;
                    }
                    None
                } else if viewer.text_view().buffer().has_selection() {
                    Some("selected")
                } else {
                    None
                }
            } else {
                Some(key)
            };
            if let Some((_, id)) = view.inner.search_paint.borrow_mut().take() {
                clock.disconnect(id);
            }
            if let Some(state_key) = state_key {
                write_search_status(&path, state_key);
            }
        });
        *self.inner.search_paint.borrow_mut() = Some((clock, id));
        label.queue_draw();
    }

    fn query_from_entry(&self) -> SearchQuery {
        SearchQuery {
            text: self.inner.entry.text().to_string(),
            case_sensitive: self.inner.case_sensitive.is_active(),
            whole_word: false,
            regex: self.inner.regex.is_active(),
            multiline: false,
        }
    }

    fn query_changed(&self) {
        let query = self.query_from_entry();
        let running_query_changed = self
            .inner
            .run
            .borrow()
            .as_ref()
            .is_some_and(|run| run.query != query);
        let retained_query_changed = self
            .inner
            .results
            .borrow()
            .as_ref()
            .is_some_and(|results| results.query != query);
        if running_query_changed || retained_query_changed {
            self.cancel_run_quietly();
            self.inner.results.borrow_mut().take();
            self.set_state(
                LargeSearchState::Idle,
                "Query changed; press Find to search",
            );
        }
    }

    // ── search ─────────────────────────────────────────────────

    /// Start a search with the query currently typed in the bar.
    pub fn start_search_from_entry(&self, jump_when_done: bool) -> Result<(), String> {
        let query = self.query_from_entry();
        self.start_search(query, jump_when_done)
    }

    /// Start a cancellable background search. Unsupported or invalid queries
    /// are explained and never run; an existing search is cancelled first.
    pub fn start_search(&self, query: SearchQuery, jump_when_done: bool) -> Result<(), String> {
        self.start_search_toward(query, jump_when_done.then_some(true))
    }

    fn start_search_toward(
        &self,
        query: SearchQuery,
        jump_forward: Option<bool>,
    ) -> Result<(), String> {
        self.cancel_run_quietly();
        self.inner.results.borrow_mut().take();
        if query.text.is_empty() {
            let message = "Enter text to search the large file".to_owned();
            self.set_state(LargeSearchState::Idle, &message);
            return Err(message);
        }
        if let Err(error) = check_query(&query, &self.inner.options) {
            let message = match &error {
                LargeSearchError::UnsupportedQuery(_) => format!(
                    "{error}. The pattern was not run; large-file search never substitutes a different pattern."
                ),
                _ => error.to_string(),
            };
            self.set_state(LargeSearchState::Unsupported(message.clone()), &message);
            return Err(message);
        }
        if let Err(error) = self.inner.viewer.verify_unchanged() {
            let message = format!("{error}. Press Reload before searching again.");
            self.set_state(LargeSearchState::Failed(message.clone()), &message);
            return Err(message);
        }

        let Some(scheduler) = self.inner.scheduler.borrow().clone() else {
            let message = "Large-file search is unavailable until background jobs start".to_owned();
            self.set_state(LargeSearchState::Failed(message.clone()), &message);
            return Err(message);
        };
        let id = self.inner.next_run.get().wrapping_add(1);
        self.inner.next_run.set(id);
        let (sender, receiver) = mpsc::sync_channel::<SearchMsg>(SEARCH_CHANNEL_CAPACITY);
        let request = LargeSearchRequest::new(self.inner.path.clone(), query.clone())
            .with_options(self.inner.options.clone());
        let name = self
            .inner
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.inner.path.display().to_string());
        let label = format!("Searching {name}");
        let submitted = scheduler.submit(JobSpec::background(&label), move |context| {
            let cancel = context.cancellation();
            let reporter = context.progress();
            let mut last_progress = 0u64;
            let result = run_search(&request, cancel, |event| {
                let message = match event {
                    LargeSearchEvent::Progress(progress) => {
                        let finished = progress.bytes_scanned >= progress.total_bytes;
                        if !finished
                            && progress.bytes_scanned.saturating_sub(last_progress)
                                < SEARCH_PROGRESS_STEP_BYTES
                            && last_progress != 0
                        {
                            return;
                        }
                        last_progress = progress.bytes_scanned.max(1);
                        reporter.set_bytes(progress.bytes_scanned, Some(progress.total_bytes));
                        SearchMsg::Progress(progress)
                    }
                    LargeSearchEvent::Batch { hits } => SearchMsg::Batch(hits),
                };
                deliver_search_message(&sender, cancel, message);
            });
            let outcome = match &result {
                Ok(_) if !cancel.is_cancelled() => Ok(()),
                Ok(_) => Err(JobError::Cancelled),
                Err(error) if error.is_cancelled() => Err(JobError::Cancelled),
                Err(error) => Err(JobError::Failed(error.to_string())),
            };
            deliver_search_message(&sender, cancel, SearchMsg::Done(result));
            outcome
        });
        let job = match submitted {
            Ok(job) => job,
            Err(error) => {
                let message = format!("Could not start the large-file search: {error}");
                self.set_state(LargeSearchState::Failed(message.clone()), &message);
                return Err(message);
            }
        };
        let activity = self.inner.jobs.borrow().as_ref().map(|jobs| {
            let activity = jobs.allocate_id();
            jobs.begin_activity(activity, label);
            activity
        });
        *self.inner.run.borrow_mut() = Some(SearchRun {
            id,
            job,
            receiver,
            activity,
            query,
            hits: Vec::new(),
            retained_bytes: 0,
            truncated: false,
            jump_forward,
        });
        let total = self.inner.viewer.file_len();
        self.set_state(
            LargeSearchState::Running {
                scanned: 0,
                total,
                matches: 0,
            },
            format!("Searching {} …", format_bytes(total)),
        );

        let weak = Rc::downgrade(&self.inner);
        let _ = glib::timeout_add_local(POLL_INTERVAL, move || {
            let Some(view) = Self::from_weak(&weak) else {
                return glib::ControlFlow::Break;
            };
            view.poll(id)
        });
        Ok(())
    }

    fn poll(&self, id: u64) -> glib::ControlFlow {
        let cancelled = self
            .inner
            .run
            .borrow()
            .as_ref()
            .is_some_and(|run| run.id == id && run.job.is_cancelled());
        if cancelled {
            self.cancel_search();
            return glib::ControlFlow::Break;
        }
        for _ in 0..MESSAGES_PER_TICK {
            let message = {
                let run = self.inner.run.borrow();
                let Some(run) = run.as_ref().filter(|run| run.id == id) else {
                    // Cancelled or superseded: a late worker result is never
                    // applied to the next search.
                    return glib::ControlFlow::Break;
                };
                run.receiver.try_recv()
            };
            match message {
                Ok(SearchMsg::Progress(progress)) => self.on_progress(progress),
                Ok(SearchMsg::Batch(hits)) => self.on_batch(hits),
                Ok(SearchMsg::Done(result)) => {
                    self.on_done(result);
                    return glib::ControlFlow::Break;
                }
                Err(TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Err(TryRecvError::Disconnected) => {
                    self.on_failed("The search worker stopped unexpectedly".to_owned());
                    return glib::ControlFlow::Break;
                }
            }
        }
        glib::ControlFlow::Continue
    }

    fn on_progress(&self, progress: LargeSearchProgress) {
        let matches = progress.matches;
        let detail = format!(
            "{matches} matches · {} of {}",
            format_bytes(progress.bytes_scanned),
            format_bytes(progress.total_bytes)
        );
        let activity = self
            .inner
            .run
            .borrow()
            .as_ref()
            .and_then(|run| run.activity);
        if let (Some(jobs), Some(activity)) = (self.inner.jobs.borrow().as_ref(), activity) {
            jobs.update_activity(activity, Some(progress.fraction()), Some(detail.clone()));
        }
        self.set_state(
            LargeSearchState::Running {
                scanned: progress.bytes_scanned,
                total: progress.total_bytes,
                matches,
            },
            format!("Searching… {detail}"),
        );
    }

    fn on_batch(&self, batch: Vec<LargeSearchHit>) {
        let options = &self.inner.options;
        let mut run = self.inner.run.borrow_mut();
        let Some(run) = run.as_mut() else {
            return;
        };
        for hit in batch {
            let cost = retained_hit_cost(&hit);
            let fits = run.hits.len() < options.max_retained_hits
                && run
                    .retained_bytes
                    .checked_add(cost)
                    .is_some_and(|next| next <= options.max_retained_bytes);
            if !run.truncated && fits {
                run.retained_bytes += cost;
                run.hits.push(hit);
            } else {
                run.truncated = true;
            }
        }
    }

    fn finish_run_activity(&self, run: &SearchRun) {
        if let (Some(jobs), Some(activity)) = (self.inner.jobs.borrow().as_ref(), run.activity) {
            jobs.finish_activity(activity);
        }
    }

    fn on_done(&self, result: Result<LargeSearchSummary, LargeSearchError>) {
        let Some(run) = self.inner.run.borrow_mut().take() else {
            return;
        };
        self.finish_run_activity(&run);
        match result {
            Ok(summary) => {
                // Accept hits only for the exact file revision the viewer
                // shows; a replaced/truncated/appended file discards them.
                let current = self.inner.viewer.verify_unchanged().is_ok()
                    && summary.version == self.inner.viewer.source_version();
                if !current {
                    let message = "The file changed during the search; results were discarded. \
                                   Press Reload, then search again."
                        .to_owned();
                    self.set_state(LargeSearchState::Failed(message.clone()), &message);
                    return;
                }
                let retained = run.hits.len();
                let truncated = run.truncated || summary.matches > retained;
                let label = if summary.matches == 0 {
                    format!("No matches for \"{}\"", run.query.text)
                } else if truncated {
                    format!(
                        "{} matches; Next/Previous use the first {retained} (retention budget)",
                        summary.matches
                    )
                } else {
                    format!("{} matches", summary.matches)
                };
                *self.inner.results.borrow_mut() = Some(SearchResults {
                    query: run.query.clone(),
                    version: summary.version.clone(),
                    hits: run.hits,
                    truncated,
                    matches: summary.matches,
                });
                self.set_state(
                    LargeSearchState::Complete {
                        matches: summary.matches,
                        retained,
                        truncated,
                    },
                    label,
                );
                if let Some(forward) = run.jump_forward.filter(|_| retained > 0) {
                    if let Err(message) = self.navigate(forward) {
                        self.set_state(LargeSearchState::Failed(message.clone()), message);
                    }
                }
            }
            Err(error) if error.is_cancelled() => {
                self.set_state(LargeSearchState::Cancelled, "Search cancelled");
            }
            Err(error) if error.is_file_changed() => {
                let message =
                    format!("{error}. Results were discarded; press Reload, then search again.");
                self.set_state(LargeSearchState::Failed(message.clone()), &message);
            }
            Err(error) => {
                let message = error.to_string();
                let state = match &error {
                    LargeSearchError::UnsupportedQuery(_) | LargeSearchError::InvalidQuery(_) => {
                        LargeSearchState::Unsupported(message.clone())
                    }
                    _ => LargeSearchState::Failed(message.clone()),
                };
                self.set_state(state, &message);
            }
        }
    }

    fn on_failed(&self, message: String) {
        self.cancel_run_quietly();
        self.set_state(LargeSearchState::Failed(message.clone()), &message);
    }

    fn cancel_run_quietly(&self) -> bool {
        let Some(run) = self.inner.run.borrow_mut().take() else {
            return false;
        };
        if let Some(scheduler) = self.inner.scheduler.borrow().as_ref() {
            scheduler.cancel(run.job.id());
        }
        self.finish_run_activity(&run);
        true
    }

    /// Cancel the running search (if any). Partial hits are discarded.
    pub fn cancel_search(&self) -> bool {
        let cancelled = self.cancel_run_quietly();
        if cancelled {
            self.set_state(LargeSearchState::Cancelled, "Search cancelled");
        }
        cancelled
    }

    fn current_results_checked(&self) -> Result<bool, String> {
        let version = match self.inner.results.borrow().as_ref() {
            Some(results) => results.version.clone(),
            None => return Ok(false),
        };
        let unchanged = self.inner.viewer.verify_unchanged().is_ok();
        if unchanged && version == self.inner.viewer.source_version() {
            return Ok(true);
        }
        self.inner.results.borrow_mut().take();
        let message =
            "The file changed since the search; stale results were discarded. Press Reload, then search again."
                .to_owned();
        self.set_state(LargeSearchState::Failed(message.clone()), &message);
        Err(message)
    }

    fn navigation_origin(&self, forward: bool) -> u64 {
        if let Some(selection) = self.inner.viewer.selection() {
            return if forward {
                selection.end
            } else {
                selection.start
            };
        }
        self.inner
            .viewer
            .viewport_snapshot()
            .and_then(|snapshot| snapshot.visible_lines().first().map(|line| line.start))
            .unwrap_or(0)
    }

    /// Jump to the next retained match after the selection/viewport (wraps).
    /// Without current results this starts a search for the typed query and
    /// jumps when it completes (`Ok(None)`).
    pub fn find_next(&self) -> Result<Option<LargeSearchHit>, String> {
        self.navigate(true)
    }

    /// Jump to the previous retained match before the selection (wraps).
    pub fn find_previous(&self) -> Result<Option<LargeSearchHit>, String> {
        self.navigate(false)
    }

    fn navigate(&self, forward: bool) -> Result<Option<LargeSearchHit>, String> {
        if self.is_searching() {
            return Err("A large-file search is still running; wait or press Cancel".to_owned());
        }
        if !self.current_results_checked()? {
            self.start_search_toward(self.query_from_entry(), Some(forward))?;
            return Ok(None);
        }
        let origin = self.navigation_origin(forward);
        let hit = {
            let results = self.inner.results.borrow();
            let Some(results) = results.as_ref() else {
                return Ok(None);
            };
            if results.hits.is_empty() {
                return Err(format!("No matches for \"{}\"", results.query.text));
            }
            let found = if forward {
                results
                    .hits
                    .iter()
                    .find(|hit| hit.range.start >= origin)
                    .or_else(|| results.hits.first())
            } else {
                results
                    .hits
                    .iter()
                    .rev()
                    .find(|hit| hit.range.end <= origin)
                    .or_else(|| results.hits.last())
            };
            found.cloned()
        };
        let Some(hit) = hit else {
            return Ok(None);
        };
        self.show_hit(&hit)?;
        let (matches, truncated) = self
            .inner
            .results
            .borrow()
            .as_ref()
            .map(|results| (results.matches, results.truncated))
            .unwrap_or((0, false));
        self.inner.search_label.set_text(&format!(
            "Match at line {}, column {} (bytes {}–{}) of {matches}{}",
            hit.line,
            hit.column,
            hit.range.start,
            hit.range.end,
            if truncated { " (retained subset)" } else { "" }
        ));
        // Report the selected match after its repaint, including navigation
        // within an already completed scan.
        self.publish_search_status(Some((hit.range.clone(), hit.line_index())));
        Ok(Some(hit))
    }

    /// Select `hit` in original file offsets and scroll it into view with the
    /// bounded scroll (indexing continues in later ticks when needed).
    pub fn show_hit(&self, hit: &LargeSearchHit) -> Result<(), String> {
        let viewer = &self.inner.viewer;
        viewer
            .select_bytes(hit.range.clone())
            .map_err(|error| error.to_string())?;
        bounded_scroll(viewer, hit.line_index()).map(|_| ())
    }

    // ── navigation, copy and reload ───────────────────────────

    /// Go to a one-based line with the bounded scroll. `Ok(true)` when the
    /// line is painted now, `Ok(false)` when it appears once indexing reaches
    /// it. A line past the known end (or impossible for the known file size)
    /// is rejected with a message, and a pending jump past EOF is rejected
    /// when indexing reaches EOF.
    pub fn go_to_line(&self, line: u64) -> Result<bool, String> {
        if line == 0 {
            return Err("Line numbers start at 1".to_owned());
        }
        bounded_scroll(&self.inner.viewer, line - 1)
    }

    /// Copy the exact selected original bytes to the clipboard.
    pub fn copy(&self) -> Result<Option<String>, String> {
        self.inner
            .viewer
            .copy_selection()
            .map_err(|error| error.to_string())
    }

    /// Select the whole file (Copy stays bounded by the copy budget).
    pub fn select_all(&self) -> Result<(), String> {
        self.inner
            .viewer
            .select_all()
            .map_err(|error| error.to_string())
    }

    /// Reopen the current file after it changed on disk. Running searches
    /// are cancelled and retained results discarded.
    pub fn reload(&self) -> Result<(), String> {
        self.cancel_run_quietly();
        self.inner.results.borrow_mut().take();
        let result = self
            .inner
            .viewer
            .reopen()
            .map_err(|error| error.to_string());
        match &result {
            Ok(()) => self.set_state(LargeSearchState::Idle, "Reloaded; search again if needed"),
            Err(message) => {
                self.set_state(LargeSearchState::Failed(message.clone()), message.as_str())
            }
        }
        result
    }

    /// One-line status: the viewer's read-only label, position and budgets.
    pub fn status_text(&self) -> String {
        self.inner.viewer.status_text()
    }
}

/// CSS class on every large-file tab body; used to recognise its widgets.
pub const LARGE_FILE_CSS_CLASS: &str = "rustpad-large-file";

/// The built-in `GtkText` action that implements a window clipboard/edit
/// command inside a text field.
fn entry_action_for(action: &str) -> Option<&'static str> {
    Some(match action {
        "copy" => "clipboard.copy",
        "cut" => "clipboard.cut",
        "paste" => "clipboard.paste",
        "select-all" => "selection.select-all",
        "undo" => "text.undo",
        "redo" => "text.redo",
        _ => return None,
    })
}

/// When keyboard focus is in a text field of a large-file tab (its search
/// entry), run the field's own clipboard/edit action for `action` and return
/// true. The window's capture-phase shortcuts would otherwise route Ctrl+C,
/// Ctrl+V, Ctrl+X, Ctrl+A and Ctrl+Z to the viewer selection or the
/// read-only editor buffer, so the typed query could not be copied/pasted.
pub(crate) fn forward_entry_edit_action(window: &gtk::Window, action: &str) -> bool {
    let Some(entry_action) = entry_action_for(action) else {
        return false;
    };
    let Some(focus) = gtk::prelude::GtkWindowExt::focus(window) else {
        return false;
    };
    let mut editables = Vec::new();
    let mut current = Some(focus);
    let mut inside_large_tab = false;
    while let Some(widget) = current {
        if widget.dynamic_cast_ref::<gtk::Editable>().is_some() {
            editables.push(widget.clone());
        }
        if widget.has_css_class(LARGE_FILE_CSS_CLASS) {
            inside_large_tab = true;
            break;
        }
        current = widget.parent();
    }
    if !inside_large_tab {
        return false;
    }
    // Prefer the focused editable (or its enclosing entry if GTK put focus on
    // an internal child) so the search entry keeps its native text editing.
    editables
        .into_iter()
        .any(|editable| editable.activate_action(entry_action, None).is_ok())
}

/// Bounded scroll used by every GTK callback: at most the viewer's render
/// indexing budget is spent in this call; a target in the unindexed part is
/// painted by later bounded index ticks.
fn bounded_scroll(viewer: &LargeFileViewer, line: u64) -> Result<bool, String> {
    match viewer.scroll_to_line(line) {
        Ok(()) => Ok(true),
        Err(error) if error.is_index_incomplete() => Ok(false),
        Err(LargeViewError::LineOutOfRange { line, total_lines }) => {
            if total_lines == 0 {
                Err(format!(
                    "Line {} is outside the file",
                    line.saturating_add(1)
                ))
            } else {
                Err(format!(
                    "Line {} is outside the file ({total_lines} lines)",
                    line.saturating_add(1)
                ))
            }
        }
        Err(error) => Err(error.to_string()),
    }
}

/// Run a routed registry command against the active large-file viewer.
pub(crate) fn run_viewer_command(shell: &Shell, view: &LargeFileTab, action: &str) {
    match action {
        "copy" => match view.viewer().copy_selection() {
            Ok(Some(text)) => shell.show_status(
                StatusKind::Info,
                format!(
                    "Copied {} from the large-file viewer (original bytes)",
                    format_bytes(text.len() as u64)
                ),
            ),
            Ok(None) => shell.show_status(StatusKind::Info, "Nothing is selected to copy"),
            Err(LargeViewError::CopyBudgetExceeded { requested, max }) => shell.show_status(
                StatusKind::Error,
                format!(
                    "Copy limited to {} in the large-file viewer; the selection is {}",
                    format_bytes(max as u64),
                    format_bytes(requested)
                ),
            ),
            Err(error) => shell.show_status(StatusKind::Error, format!("Copy: {error}")),
        },
        "select-all" => match view.select_all() {
            Ok(()) => shell.show_status(
                StatusKind::Info,
                format!(
                    "Selected the whole file ({}); Copy is limited to {} in the large-file viewer",
                    format_bytes(view.viewer().file_len()),
                    format_bytes(view.viewer().config().max_copy_bytes as u64)
                ),
            ),
            Err(error) => shell.show_status(StatusKind::Error, format!("Select All: {error}")),
        },
        "find" => {
            view.show_search();
            shell.show_status(StatusKind::Info, QUERY_MODEL_TEXT);
            return;
        }
        "find-next" | "find-previous" => {
            let result = if action == "find-next" {
                view.find_next()
            } else {
                view.find_previous()
            };
            let rejected = result.as_ref().map(|_| ()).map_err(Clone::clone);
            match result {
                Ok(Some(hit)) => shell.show_status(
                    StatusKind::Info,
                    format!(
                        "Match at line {}, column {} (bytes {}–{})",
                        hit.line, hit.column, hit.range.start, hit.range.end
                    ),
                ),
                Ok(None) => shell.show_status(StatusKind::Info, view.search_label().text()),
                Err(error) => shell.show_status(StatusKind::Error, error),
            }
            // A refused query keeps the typed text, focused and selected, in
            // the search field instead of moving focus to the viewer.
            if view.keep_rejected_query_focused(&rejected) {
                return;
            }
        }
        "replace" => shell.show_status(
            StatusKind::Error,
            "Replace is not available: the large-file viewer is read-only",
        ),
        _ => {}
    }
    view.focus();
}

// ── Go to Line ─────────────────────────────────────────────────

/// Go to a one-based line in the current tab. Large-file viewers use the
/// bounded scroll (`Ok(false)` = shown once indexing reaches the line);
/// ordinary documents move the caret and scroll the editor.
///
/// Focus moves to the document only when the jump is accepted. A rejected
/// line leaves focus where it was (the Go to Line field), so the caller can
/// keep the user's input selected for correction.
pub fn go_to_line(shell: &Shell, line: u64) -> Result<bool, String> {
    let Some(tab) = shell.current() else {
        return Err("No document is open".to_owned());
    };
    if let Some(view) = tab.large_view() {
        let result = view.go_to_line(line);
        match &result {
            Ok(true) => shell.show_status(StatusKind::Info, format!("Line {line}")),
            Ok(false) => shell.show_status(
                StatusKind::Info,
                format!("Indexing towards line {line}; it is shown as soon as it is reached"),
            ),
            Err(error) => shell.show_status(StatusKind::Error, format!("Go to Line: {error}")),
        }
        if result.is_ok() {
            view.focus();
        }
        return result;
    }
    let buffer = tab.engine().buffer();
    let line_count = u64::try_from(buffer.line_count().max(1)).unwrap_or(1);
    if line == 0 || line > line_count {
        let message = format!("Line {line} is outside the document (1–{line_count})");
        shell.show_status(StatusKind::Error, format!("Go to Line: {message}"));
        return Err(message);
    }
    let index = i32::try_from(line - 1).unwrap_or(i32::MAX);
    let Some(iter) = buffer.iter_at_line(index) else {
        let message = format!("Line {line} is outside the document (1–{line_count})");
        shell.show_status(StatusKind::Error, format!("Go to Line: {message}"));
        return Err(message);
    };
    buffer.place_cursor(&iter);
    let mark = buffer.get_insert();
    let view = match tab
        .split_workspace()
        .and_then(|workspace| workspace.focused())
    {
        Some(pane) => pane.view().clone(),
        None => tab.engine().view().clone(),
    };
    view.scroll_to_mark(&mark, 0.1, true, 0.0, 0.3);
    shell.show_status(StatusKind::Info, format!("Line {line}"));
    tab.focus_editor();
    Ok(true)
}

/// Small transient Go to Line dialog (one per window).
#[derive(Clone)]
pub struct GoToLineDialog {
    window: gtk::Window,
    entry: gtk::Entry,
    go: gtk::Button,
    cancel: gtk::Button,
    message: gtk::Label,
}

impl GoToLineDialog {
    pub fn window(&self) -> &gtk::Window {
        &self.window
    }

    pub fn entry(&self) -> &gtk::Entry {
        &self.entry
    }

    pub fn go_button(&self) -> &gtk::Button {
        &self.go
    }

    pub fn cancel_button(&self) -> &gtk::Button {
        &self.cancel
    }

    pub fn message_label(&self) -> &gtk::Label {
        &self.message
    }

    /// Explain a rejected line, keep the typed text exactly as entered, keep
    /// keyboard focus in the field and select the whole input so the next
    /// keystroke replaces it.
    fn reject(&self, message: &str) {
        self.message.set_text(message);
        self.focus_input();
    }

    /// Focus the line field with all of its text selected.
    fn focus_input(&self) {
        focus_entry_and_select(&self.entry);
    }

    /// True when keyboard focus is inside the line field.
    pub fn input_has_focus(&self) -> bool {
        entry_has_focus(&self.entry)
    }
}

fn go_to_line_hint(shell: &Shell) -> String {
    let Some(tab) = shell.current() else {
        return String::new();
    };
    if let Some(view) = tab.large_view() {
        let progress = view.viewer().index_progress();
        return match view.viewer().status().total_lines {
            Some(total) => format!("Line 1–{total} (read-only large-file viewer)"),
            None => format!(
                "Large file: indexing {:.0}% ({} lines seen); later lines are shown once reached",
                progress.percent(),
                progress.lines_seen
            ),
        };
    }
    let lines = tab.engine().buffer().line_count().max(1);
    format!("Line 1–{lines}")
}

/// Show (or re-present) the Go to Line dialog for `shell`.
pub fn show_go_to_line(shell: &Rc<Shell>) {
    // The modal dialog owns keyboard focus while it is open. Clear the main
    // window's stored focus widget so a rejected line cannot leave the large
    // viewer (or editor) appearing focused behind the dialog; valid and
    // cancelled submissions explicitly restore focus to the document.
    gtk::prelude::GtkWindowExt::set_focus(shell.window(), None::<&gtk::Widget>);
    if let Some(existing) = shell.go_to_line_dialog() {
        existing.message.set_text(&go_to_line_hint(shell));
        existing.window.present();
        existing.focus_input();
        return;
    }
    let window = gtk::Window::builder()
        .title("Go to Line")
        .transient_for(shell.window())
        .modal(true)
        .resizable(false)
        .build();
    let entry = gtk::Entry::new();
    entry.set_input_purpose(gtk::InputPurpose::Digits);
    entry.set_placeholder_text(Some("Line number"));
    let message = gtk::Label::new(Some(&go_to_line_hint(shell)));
    message.set_xalign(0.0);
    message.set_wrap(true);
    let go = gtk::Button::with_label("Go");
    let cancel = gtk::Button::with_label("Cancel");
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_halign(gtk::Align::End);
    buttons.append(&cancel);
    buttons.append(&go);
    let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
    root.set_margin_top(12);
    root.set_margin_bottom(12);
    root.set_margin_start(12);
    root.set_margin_end(12);
    root.append(&entry);
    root.append(&message);
    root.append(&buttons);
    window.set_child(Some(&root));

    let dialog = GoToLineDialog {
        window: window.clone(),
        entry: entry.clone(),
        go: go.clone(),
        cancel: cancel.clone(),
        message: message.clone(),
    };
    // Ownership (T091 fix-29): the dialog's own signal handlers must never
    // hold strong references to the dialog's widgets. The Entry/Go handlers
    // are owned by those widgets, so capturing a `GoToLineDialog` clone (or
    // the window) there formed a widget -> closure -> widget cycle and every
    // closed dialog leaked. Handlers capture only weak references and look
    // up the live dialog through the shell, which holds the single strong
    // Rust-side reference until the dialog is closed.
    let weak = Rc::downgrade(shell);
    let weak_window = window.downgrade();
    let submit: Rc<dyn Fn()> = {
        Rc::new(move || {
            let Some(shell) = weak.upgrade() else {
                return;
            };
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            // Only act for the dialog this handler belongs to.
            let Some(dialog) = shell
                .go_to_line_dialog()
                .filter(|dialog| dialog.window == window)
            else {
                return;
            };
            // Validation never rewrites the field: the typed text stays as
            // entered, focused and fully selected so it can be corrected.
            let text = dialog.entry.text();
            let line = match text.trim().parse::<u64>() {
                Ok(line) if line > 0 => line,
                _ => {
                    dialog.reject("Enter a line number of 1 or more");
                    return;
                }
            };
            match go_to_line(&shell, line) {
                Ok(_) => {
                    shell.clear_go_to_line_dialog();
                    dialog.window.destroy();
                    shell.focus_editor();
                }
                Err(error) => dialog.reject(&error),
            }
        })
    };
    {
        let submit = submit.clone();
        entry.connect_activate(move |_| submit());
    }
    go.connect_clicked(move |_| submit());
    {
        // Cancel is a child of the window, so it may only refer back to it
        // weakly; a strong clone here kept every cancelled dialog alive.
        let weak = Rc::downgrade(shell);
        let weak_window = window.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(shell) = weak.upgrade() {
                shell.clear_go_to_line_dialog();
                shell.focus_editor();
            }
            if let Some(window) = weak_window.upgrade() {
                window.destroy();
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        window.connect_close_request(move |_| {
            if let Some(shell) = weak.upgrade() {
                shell.clear_go_to_line_dialog();
                shell.focus_editor();
            }
            glib::Propagation::Proceed
        });
    }
    shell.set_go_to_line_dialog(dialog);
    window.present();
    let _ = entry.grab_focus();
}
