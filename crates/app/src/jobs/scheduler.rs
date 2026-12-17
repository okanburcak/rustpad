//! Bounded worker pool for every background operation in the window.
//!
//! The pool has a fixed number of OS threads (`JobBudget::max_workers`), a
//! bounded pending queue (`max_pending_jobs`) and a scheduler-wide result
//! budget (`max_queued_batches`, `max_queued_items`, `max_queued_bytes`).
//! Interactive jobs run ahead of queued background jobs and keep a reserved
//! worker slot so opening a document is not blocked by a folder search.
//!
//! Searches sharing a `supersede_key` replace one another: submitting a new
//! request cancels the previous job synchronously, drops it if it was still
//! queued, clears its queued result batches, and makes every later progress or
//! result update from the old job a no-op. The old worker still owns its
//! worker slot until it cooperatively observes the cancellation token, so the
//! concurrency cap can never be exceeded.

use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustpad_search::Cancellation;

use super::batch::{
    channel, JobResource, QueueError, ResultBudget, ResultLimits, ResultReceiver, ResultSender,
};
use super::progress::{
    JobId, JobPhase, JobPriority, JobProgress, ProgressSink, ProgressSource, ProgressValues,
    QueueDepth,
};

/// Visible resource budgets for the scheduler. All fields are public so the
/// UI and tests can show the exact limits in use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobBudget {
    /// Fixed number of worker threads.
    pub max_workers: usize,
    /// Worker slots that background jobs must leave free for interactive work.
    pub interactive_reserve: usize,
    /// Maximum jobs waiting for a worker slot.
    pub max_pending_jobs: usize,
    /// Maximum result batches queued across all jobs for the UI.
    pub max_queued_batches: usize,
    /// Maximum result items queued across all jobs for the UI.
    pub max_queued_items: usize,
    /// Maximum result bytes queued across all jobs for the UI.
    pub max_queued_bytes: usize,
    /// Default batch item limit for worker result channels.
    pub default_batch_items: usize,
    /// Default batch byte limit for worker result channels.
    pub default_batch_bytes: usize,
    /// Terminal progress snapshots retained for polling/batched UI updates.
    pub recent_progress_limit: usize,
}

impl Default for JobBudget {
    fn default() -> Self {
        Self {
            max_workers: 3,
            interactive_reserve: 1,
            max_pending_jobs: 16,
            max_queued_batches: 64,
            max_queued_items: 8192,
            max_queued_bytes: 4 * 1024 * 1024,
            default_batch_items: 128,
            default_batch_bytes: 64 * 1024,
            recent_progress_limit: 32,
        }
    }
}

impl JobBudget {
    /// Clamp zero/contradictory values into a usable budget.
    pub fn normalized(mut self) -> Self {
        self.max_workers = self.max_workers.max(1);
        self.interactive_reserve = self
            .interactive_reserve
            .min(self.max_workers.saturating_sub(1));
        self.max_pending_jobs = self.max_pending_jobs.max(1);
        self.max_queued_batches = self.max_queued_batches.max(1);
        self.max_queued_items = self.max_queued_items.max(1);
        self.max_queued_bytes = self.max_queued_bytes.max(1);
        self.default_batch_items = self.default_batch_items.clamp(1, self.max_queued_items);
        self.default_batch_bytes = self.default_batch_bytes.clamp(1, self.max_queued_bytes);
        self.recent_progress_limit = self.recent_progress_limit.max(1);
        self
    }

    /// Maximum background jobs that may run at the same time while preserving
    /// the interactive reserve.
    pub fn background_workers(&self) -> usize {
        let max_workers = self.max_workers.max(1);
        let reserved = self.interactive_reserve.min(max_workers - 1);
        max_workers.saturating_sub(reserved).max(1).min(max_workers)
    }

    pub fn default_result_limits(&self) -> ResultLimits {
        ResultLimits::new(self.default_batch_items, self.default_batch_bytes)
    }
}

/// Parameters for one submitted job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobSpec {
    pub name: String,
    pub priority: JobPriority,
    /// Jobs with the same non-empty key replace one another.
    pub supersede_key: Option<String>,
}

impl JobSpec {
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            name: if name.is_empty() {
                "job".to_owned()
            } else {
                name
            },
            priority: JobPriority::Background,
            supersede_key: None,
        }
    }

    pub fn interactive(name: impl Into<String>) -> Self {
        Self::new(name).with_priority(JobPriority::Interactive)
    }

    pub fn background(name: impl Into<String>) -> Self {
        Self::new(name).with_priority(JobPriority::Background)
    }

    pub fn with_priority(mut self, priority: JobPriority) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_supersede_key(mut self, key: impl Into<String>) -> Self {
        let key = key.into();
        self.supersede_key = if key.is_empty() { None } else { Some(key) };
        self
    }
}

/// Error returned by a job body. A cooperative worker returns
/// [`JobError::Cancelled`] after observing its token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobError {
    Cancelled,
    Failed(String),
}

impl fmt::Display for JobError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => out.write_str("job cancelled"),
            Self::Failed(message) => out.write_str(message),
        }
    }
}

impl std::error::Error for JobError {}

impl From<String> for JobError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<&str> for JobError {
    fn from(message: &str) -> Self {
        Self::Failed(message.to_owned())
    }
}

impl From<QueueError> for JobError {
    fn from(error: QueueError) -> Self {
        match error {
            QueueError::Cancelled => Self::Cancelled,
            other => Self::Failed(other.to_string()),
        }
    }
}

/// Why a job could not be submitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitError {
    QueueFull { limit: usize },
    Shutdown,
}

impl fmt::Display for SubmitError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueFull { limit } => {
                write!(out, "background job queue is full (limit {limit})")
            }
            Self::Shutdown => out.write_str("job scheduler is shut down"),
        }
    }
}

impl std::error::Error for SubmitError {}

/// Terminal result of a job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobOutcome {
    Completed,
    Cancelled,
    Superseded,
    Rejected(String),
    Failed(String),
}

impl JobOutcome {
    pub fn is_completed(&self) -> bool {
        matches!(self, Self::Completed)
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Rejected(reason) | Self::Failed(reason) => Some(reason),
            _ => None,
        }
    }
}

impl fmt::Display for JobOutcome {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Completed => out.write_str("completed"),
            Self::Cancelled => out.write_str("cancelled"),
            Self::Superseded => out.write_str("superseded"),
            Self::Rejected(reason) => write!(out, "rejected: {reason}"),
            Self::Failed(reason) => write!(out, "failed: {reason}"),
        }
    }
}

/// Visible scheduler counters and current/peak depths.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SchedulerStats {
    pub workers: usize,
    pub submitted: u64,
    pub started: u64,
    pub completed: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub superseded: u64,
    pub rejected: u64,
    pub worker_panics: u64,
    /// Jobs currently occupying a worker thread (including cancelled jobs that
    /// have not yet returned).
    pub running: usize,
    pub running_background: usize,
    /// Cancelled/superseded jobs still unwinding on a worker.
    pub cancelling: usize,
    pub pending: usize,
    pub pending_interactive: usize,
    pub pending_background: usize,
    pub peak_running: usize,
    pub peak_running_background: usize,
    pub peak_pending_jobs: usize,
    pub queued_batches: usize,
    pub queued_items: usize,
    pub queued_bytes: usize,
    pub peak_queued_batches: usize,
    pub peak_queued_items: usize,
    pub peak_queued_bytes: usize,
    pub dropped_stale_batches: u64,
    pub dropped_stale_items: u64,
    pub dropped_stale_bytes: u64,
}

impl SchedulerStats {
    /// Current queued jobs and result bytes/items.
    pub fn queue_depth(&self) -> QueueDepth {
        QueueDepth {
            jobs: self.pending,
            batches: self.queued_batches,
            items: self.queued_items,
            bytes: self.queued_bytes,
        }
    }

    /// Highest observed queue depths since the scheduler started.
    pub fn peak_queue_depth(&self) -> QueueDepth {
        QueueDepth {
            jobs: self.peak_pending_jobs,
            batches: self.peak_queued_batches,
            items: self.peak_queued_items,
            bytes: self.peak_queued_bytes,
        }
    }
}

type JobTask = Box<dyn FnOnce(JobContext) -> Result<(), JobError> + Send + 'static>;

// Declare this before locking scheduler state so releases and closure
// destructors run after the lock is dropped, including on early returns.
#[derive(Default)]
struct CancelledWork {
    tasks: Vec<JobTask>,
    resources: Vec<Arc<dyn JobResource>>,
}

impl CancelledWork {
    fn take_pending(&mut self, entry: &JobEntry) {
        self.tasks.extend(entry.take_task());
        self.take_resources(entry);
    }

    fn take_resources(&mut self, entry: &JobEntry) {
        self.resources.extend(entry.take_resources());
    }
}

impl Drop for CancelledWork {
    fn drop(&mut self) {
        for resource in self.resources.drain(..) {
            resource.release();
        }
    }
}

struct JobRecord {
    phase: JobPhase,
    outcome: Option<JobOutcome>,
    finished: bool,
    progress: ProgressValues,
    /// True once the scheduler has recorded a cancellation/supersede in stats.
    cancel_accounted: bool,
}

struct JobEntry {
    id: JobId,
    spec: JobSpec,
    token: Cancellation,
    shared: Weak<Shared>,
    record: Mutex<JobRecord>,
    done_cv: Condvar,
    task: Mutex<Option<JobTask>>,
    resources: Mutex<Vec<Arc<dyn JobResource>>>,
}

fn lock_record(entry: &JobEntry) -> MutexGuard<'_, JobRecord> {
    entry
        .record
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

impl JobEntry {
    fn new(id: JobId, spec: JobSpec, shared: Weak<Shared>, task: JobTask) -> Self {
        Self {
            id,
            spec,
            token: Cancellation::default(),
            shared,
            record: Mutex::new(JobRecord {
                phase: JobPhase::Queued,
                outcome: None,
                finished: false,
                progress: ProgressValues::default(),
                cancel_accounted: false,
            }),
            done_cv: Condvar::new(),
            task: Mutex::new(Some(task)),
            resources: Mutex::new(Vec::new()),
        }
    }

    fn snapshot_from(&self, record: &JobRecord) -> JobProgress {
        JobProgress {
            job: self.id,
            name: self.spec.name.clone(),
            priority: self.spec.priority,
            phase: record.phase,
            units_done: record.progress.units_done,
            units_total: record.progress.units_total,
            bytes_done: record.progress.bytes_done,
            bytes_total: record.progress.bytes_total,
            message: record.progress.message.clone(),
        }
    }

    fn snapshot(&self) -> JobProgress {
        let record = lock_record(self);
        self.snapshot_from(&record)
    }

    fn phase(&self) -> JobPhase {
        lock_record(self).phase
    }

    fn is_current(&self) -> bool {
        if self.token.is_cancelled() {
            return false;
        }
        let record = lock_record(self);
        !record.finished && matches!(record.phase, JobPhase::Queued | JobPhase::Running)
    }

    fn mark_running(&self) -> bool {
        if self.token.is_cancelled() {
            return false;
        }
        let mut record = lock_record(self);
        if record.finished || record.phase != JobPhase::Queued {
            return false;
        }
        record.phase = JobPhase::Running;
        true
    }

    fn take_task(&self) -> Option<JobTask> {
        self.task
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    fn update_progress(&self, update: impl FnOnce(&mut ProgressValues)) {
        {
            let mut record = lock_record(self);
            if record.finished
                || self.token.is_cancelled()
                || !matches!(record.phase, JobPhase::Queued | JobPhase::Running)
            {
                return;
            }
            update(&mut record.progress);
        }
        if let Some(shared) = self.shared.upgrade() {
            shared.mark_progress_dirty(self.id);
        }
    }

    fn register_resource(&self, resource: Arc<dyn JobResource>) {
        let active = {
            let record = lock_record(self);
            !record.finished
                && !self.token.is_cancelled()
                && matches!(record.phase, JobPhase::Queued | JobPhase::Running)
        };
        if !active {
            resource.release();
            return;
        }
        let mut resources = self
            .resources
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.token.is_cancelled() {
            drop(resources);
            resource.release();
            return;
        }
        resources.push(resource);
    }

    fn take_resources(&self) -> Vec<Arc<dyn JobResource>> {
        let mut resources = self
            .resources
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        std::mem::take(&mut *resources)
    }

    fn unregister_resources(&self) {
        drop(self.take_resources());
    }

    /// Move a still-running job into Cancelling/Superseded. The worker keeps
    /// its slot until it returns; cancellation is immediate.
    fn request_running_cancel(&self, phase: JobPhase) -> bool {
        let mut record = lock_record(self);
        if record.finished || record.phase != JobPhase::Running {
            return false;
        }
        record.phase = phase;
        record.cancel_accounted = true;
        drop(record);
        self.token.cancel();
        true
    }

    /// Finalize a job that has never started (cancel, supersede or eviction).
    fn finalize_pending(
        &self,
        phase: JobPhase,
        outcome: JobOutcome,
        cancelled: &mut CancelledWork,
    ) -> JobProgress {
        self.token.cancel();
        let snapshot = {
            let mut record = lock_record(self);
            record.phase = phase;
            record.outcome = Some(outcome);
            record.finished = true;
            record.cancel_accounted = true;
            self.snapshot_from(&record)
        };
        cancelled.take_pending(self);
        self.done_cv.notify_all();
        snapshot
    }

    fn finish(&self, result: Result<(), JobError>) -> FinishedRecord {
        let mut record = lock_record(self);
        let prior_phase = record.phase;
        let outcome = match prior_phase {
            JobPhase::Superseded => JobOutcome::Superseded,
            JobPhase::Cancelling => JobOutcome::Cancelled,
            _ => {
                if self.token.is_cancelled() {
                    JobOutcome::Cancelled
                } else {
                    match result {
                        Ok(()) => JobOutcome::Completed,
                        Err(JobError::Cancelled) => JobOutcome::Cancelled,
                        Err(JobError::Failed(message)) => JobOutcome::Failed(message),
                    }
                }
            }
        };
        let phase = match &outcome {
            JobOutcome::Completed => JobPhase::Completed,
            JobOutcome::Cancelled => JobPhase::Cancelled,
            JobOutcome::Superseded => JobPhase::Superseded,
            JobOutcome::Rejected(_) => JobPhase::Rejected,
            JobOutcome::Failed(_) => JobPhase::Failed,
        };
        record.phase = phase;
        record.outcome = Some(outcome.clone());
        record.finished = true;
        let cancel_accounted = record.cancel_accounted;
        let snapshot = self.snapshot_from(&record);
        drop(record);
        FinishedRecord {
            snapshot,
            outcome,
            prior_phase,
            cancel_accounted,
        }
    }
}

struct FinishedRecord {
    snapshot: JobProgress,
    outcome: JobOutcome,
    prior_phase: JobPhase,
    cancel_accounted: bool,
}

#[derive(Default)]
struct Counters {
    submitted: u64,
    started: u64,
    completed: u64,
    failed: u64,
    cancelled: u64,
    superseded: u64,
    rejected: u64,
    worker_panics: u64,
    peak_running: usize,
    peak_running_background: usize,
    peak_pending_jobs: usize,
}

struct SchedulerState {
    next_id: u64,
    pending_interactive: VecDeque<Arc<JobEntry>>,
    pending_background: VecDeque<Arc<JobEntry>>,
    active: HashMap<JobId, Arc<JobEntry>>,
    active_keys: HashMap<String, JobId>,
    running_total: usize,
    running_background: usize,
    running_cancelling: usize,
    shutdown: bool,
    counters: Counters,
    dirty_progress: VecDeque<JobId>,
    dirty_progress_set: HashSet<JobId>,
    recent_progress: VecDeque<JobProgress>,
}

impl SchedulerState {
    fn new() -> Self {
        Self {
            next_id: 0,
            pending_interactive: VecDeque::new(),
            pending_background: VecDeque::new(),
            active: HashMap::new(),
            active_keys: HashMap::new(),
            running_total: 0,
            running_background: 0,
            running_cancelling: 0,
            shutdown: false,
            counters: Counters::default(),
            dirty_progress: VecDeque::new(),
            dirty_progress_set: HashSet::new(),
            recent_progress: VecDeque::new(),
        }
    }

    fn pending_len(&self) -> usize {
        self.pending_interactive.len() + self.pending_background.len()
    }

    fn remove_pending(&mut self, id: JobId) -> bool {
        if let Some(position) = self
            .pending_interactive
            .iter()
            .position(|entry| entry.id == id)
        {
            self.pending_interactive.remove(position);
            return true;
        }
        if let Some(position) = self
            .pending_background
            .iter()
            .position(|entry| entry.id == id)
        {
            self.pending_background.remove(position);
            return true;
        }
        false
    }

    fn mark_dirty(&mut self, id: JobId) {
        if self.dirty_progress_set.insert(id) {
            self.dirty_progress.push_back(id);
        }
    }

    fn remember_progress(&mut self, progress: JobProgress, limit: usize) {
        self.recent_progress
            .retain(|recent| recent.job != progress.job);
        self.recent_progress.push_back(progress);
        while self.recent_progress.len() > limit {
            if let Some(expired) = self.recent_progress.pop_front() {
                if self.dirty_progress_set.remove(&expired.job) {
                    self.dirty_progress.retain(|id| *id != expired.job);
                }
            }
        }
    }
}

struct Shared {
    budget: JobBudget,
    state: Mutex<SchedulerState>,
    cv: Condvar,
    results: Arc<ResultBudget>,
}

fn lock_state(shared: &Shared) -> MutexGuard<'_, SchedulerState> {
    shared
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn remove_active_key(state: &mut SchedulerState, entry: &JobEntry) {
    if let Some(key) = &entry.spec.supersede_key {
        if state.active_keys.get(key).copied() == Some(entry.id) {
            state.active_keys.remove(key);
        }
    }
}

impl Shared {
    fn new(budget: JobBudget) -> Self {
        let budget = budget.normalized();
        let results = Arc::new(ResultBudget::new(
            budget.max_queued_batches,
            budget.max_queued_items,
            budget.max_queued_bytes,
        ));
        Self {
            budget,
            state: Mutex::new(SchedulerState::new()),
            cv: Condvar::new(),
            results,
        }
    }

    fn mark_progress_dirty(&self, id: JobId) {
        let mut state = lock_state(self);
        if state.active.contains_key(&id) {
            state.mark_dirty(id);
        }
    }

    fn submit(shared: &Arc<Self>, spec: JobSpec, task: JobTask) -> Result<JobHandle, SubmitError> {
        let mut cancelled = CancelledWork::default();
        let mut state = lock_state(shared);
        if state.shutdown {
            state.counters.rejected += 1;
            return Err(SubmitError::Shutdown);
        }

        if let Some(key) = spec.supersede_key.clone() {
            if let Some(old_id) = state.active_keys.remove(&key) {
                if let Some(old) = state.active.get(&old_id).cloned() {
                    match old.phase() {
                        JobPhase::Queued => {
                            state.remove_pending(old_id);
                            state.counters.superseded += 1;
                            let snapshot = old.finalize_pending(
                                JobPhase::Superseded,
                                JobOutcome::Superseded,
                                &mut cancelled,
                            );
                            state.active.remove(&old_id);
                            remove_active_key(&mut state, &old);
                            state.remember_progress(snapshot, shared.budget.recent_progress_limit);
                            state.mark_dirty(old_id);
                        }
                        JobPhase::Running => {
                            if old.request_running_cancel(JobPhase::Superseded) {
                                cancelled.take_resources(&old);
                                state.running_cancelling += 1;
                                state.counters.superseded += 1;
                                state.mark_dirty(old_id);
                            }
                            remove_active_key(&mut state, &old);
                        }
                        _ => {
                            remove_active_key(&mut state, &old);
                        }
                    }
                }
            }
        }

        if state.pending_len() >= shared.budget.max_pending_jobs {
            if spec.priority == JobPriority::Interactive {
                if let Some(victim) = state.pending_background.pop_back() {
                    state.counters.rejected += 1;
                    let snapshot = victim.finalize_pending(
                        JobPhase::Rejected,
                        JobOutcome::Rejected(
                            "evicted from the queue by an interactive job".to_owned(),
                        ),
                        &mut cancelled,
                    );
                    state.active.remove(&victim.id);
                    remove_active_key(&mut state, &victim);
                    state.remember_progress(snapshot, shared.budget.recent_progress_limit);
                    state.mark_dirty(victim.id);
                } else {
                    state.counters.rejected += 1;
                    return Err(SubmitError::QueueFull {
                        limit: shared.budget.max_pending_jobs,
                    });
                }
            } else {
                state.counters.rejected += 1;
                return Err(SubmitError::QueueFull {
                    limit: shared.budget.max_pending_jobs,
                });
            }
        }

        let id = JobId::new(state.next_id + 1);
        state.next_id += 1;
        let entry = Arc::new(JobEntry::new(id, spec, Arc::downgrade(shared), task));
        if let Some(key) = entry.spec.supersede_key.clone() {
            state.active_keys.insert(key, id);
        }
        state.active.insert(id, Arc::clone(&entry));
        match entry.spec.priority {
            JobPriority::Interactive => state.pending_interactive.push_back(Arc::clone(&entry)),
            JobPriority::Background => state.pending_background.push_back(Arc::clone(&entry)),
        }
        state.counters.submitted += 1;
        let pending = state.pending_len();
        state.counters.peak_pending_jobs = state.counters.peak_pending_jobs.max(pending);
        let handle = JobHandle { entry };
        drop(state);
        drop(cancelled);
        shared.cv.notify_all();
        Ok(handle)
    }

    fn cancel(&self, id: JobId) -> bool {
        let mut cancelled = CancelledWork::default();
        let mut state = lock_state(self);
        let Some(entry) = state.active.get(&id).cloned() else {
            return false;
        };
        match entry.phase() {
            JobPhase::Queued => {
                state.remove_pending(id);
                state.counters.cancelled += 1;
                let snapshot = entry.finalize_pending(
                    JobPhase::Cancelled,
                    JobOutcome::Cancelled,
                    &mut cancelled,
                );
                state.active.remove(&id);
                remove_active_key(&mut state, &entry);
                state.remember_progress(snapshot, self.budget.recent_progress_limit);
                state.mark_dirty(id);
                drop(state);
                drop(cancelled);
                self.cv.notify_all();
                true
            }
            JobPhase::Running => {
                if entry.request_running_cancel(JobPhase::Cancelling) {
                    cancelled.take_resources(&entry);
                    state.running_cancelling += 1;
                    state.counters.cancelled += 1;
                    remove_active_key(&mut state, &entry);
                    state.mark_dirty(id);
                    drop(state);
                    drop(cancelled);
                    self.cv.notify_all();
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn cancel_key(&self, key: &str) -> bool {
        let id = {
            let state = lock_state(self);
            state.active_keys.get(key).copied()
        };
        id.is_some_and(|id| self.cancel(id))
    }

    fn cancel_all(&self) -> usize {
        let ids: Vec<JobId> = {
            let state = lock_state(self);
            state.active.keys().copied().collect()
        };
        ids.into_iter().filter(|id| self.cancel(*id)).count()
    }

    fn is_current(&self, id: JobId) -> bool {
        let entry = {
            let state = lock_state(self);
            state.active.get(&id).cloned()
        };
        entry.is_some_and(|entry| entry.is_current())
    }

    fn current_for_key(&self, key: &str) -> Option<JobId> {
        let state = lock_state(self);
        let id = state.active_keys.get(key).copied()?;
        let entry = state.active.get(&id)?;
        if entry.is_current() {
            Some(id)
        } else {
            None
        }
    }

    fn progress(&self, id: JobId) -> Option<JobProgress> {
        let entry = {
            let state = lock_state(self);
            state.active.get(&id).cloned()
        };
        if let Some(entry) = entry {
            return Some(entry.snapshot());
        }
        let state = lock_state(self);
        state
            .recent_progress
            .iter()
            .find(|progress| progress.job == id)
            .cloned()
    }

    fn active_progress(&self) -> Vec<JobProgress> {
        let entries: Vec<Arc<JobEntry>> = {
            let state = lock_state(self);
            state.active.values().cloned().collect()
        };
        let mut progress: Vec<JobProgress> = entries.iter().map(|entry| entry.snapshot()).collect();
        progress.sort_by_key(|item| item.job);
        progress
    }

    /// Take up to `max` coalesced progress snapshots. Multiple updates from
    /// the same job collapse into its latest snapshot, so a busy worker never
    /// fills the GTK event queue.
    fn take_progress(&self, max: usize) -> Vec<JobProgress> {
        if max == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut state = lock_state(self);
        while out.len() < max {
            let Some(id) = state.dirty_progress.pop_front() else {
                break;
            };
            state.dirty_progress_set.remove(&id);
            let snapshot = if let Some(entry) = state.active.get(&id) {
                Some(entry.snapshot())
            } else {
                state
                    .recent_progress
                    .iter()
                    .find(|progress| progress.job == id)
                    .cloned()
            };
            if let Some(snapshot) = snapshot {
                out.push(snapshot);
            }
        }
        out
    }

    fn stats(&self) -> SchedulerStats {
        let (counters, running, running_background, running_cancelling, pending_i, pending_b) = {
            let state = lock_state(self);
            (
                Counters {
                    submitted: state.counters.submitted,
                    started: state.counters.started,
                    completed: state.counters.completed,
                    failed: state.counters.failed,
                    cancelled: state.counters.cancelled,
                    superseded: state.counters.superseded,
                    rejected: state.counters.rejected,
                    worker_panics: state.counters.worker_panics,
                    peak_running: state.counters.peak_running,
                    peak_running_background: state.counters.peak_running_background,
                    peak_pending_jobs: state.counters.peak_pending_jobs,
                },
                state.running_total,
                state.running_background,
                state.running_cancelling,
                state.pending_interactive.len(),
                state.pending_background.len(),
            )
        };
        let budget = self.results.snapshot();
        SchedulerStats {
            workers: self.budget.max_workers,
            submitted: counters.submitted,
            started: counters.started,
            completed: counters.completed,
            failed: counters.failed,
            cancelled: counters.cancelled,
            superseded: counters.superseded,
            rejected: counters.rejected,
            worker_panics: counters.worker_panics,
            running,
            running_background,
            cancelling: running_cancelling,
            pending: pending_i + pending_b,
            pending_interactive: pending_i,
            pending_background: pending_b,
            peak_running: counters.peak_running,
            peak_running_background: counters.peak_running_background,
            peak_pending_jobs: counters.peak_pending_jobs,
            queued_batches: budget.batches,
            queued_items: budget.items,
            queued_bytes: budget.bytes,
            peak_queued_batches: budget.peak_batches,
            peak_queued_items: budget.peak_items,
            peak_queued_bytes: budget.peak_bytes,
            dropped_stale_batches: budget.dropped_stale_batches,
            dropped_stale_items: budget.dropped_stale_items,
            dropped_stale_bytes: budget.dropped_stale_bytes,
        }
    }

    fn begin_shutdown(&self) {
        let mut cancelled = CancelledWork::default();
        let mut state = lock_state(self);
        if state.shutdown {
            drop(state);
            self.cv.notify_all();
            return;
        }
        state.shutdown = true;
        let pending_interactive = std::mem::take(&mut state.pending_interactive);
        let pending_background = std::mem::take(&mut state.pending_background);
        for entry in pending_interactive.into_iter().chain(pending_background) {
            state.counters.rejected += 1;
            let snapshot = entry.finalize_pending(
                JobPhase::Rejected,
                JobOutcome::Rejected("scheduler shut down".to_owned()),
                &mut cancelled,
            );
            state.active.remove(&entry.id);
            remove_active_key(&mut state, &entry);
            state.remember_progress(snapshot, self.budget.recent_progress_limit);
            state.mark_dirty(entry.id);
        }
        let active: Vec<Arc<JobEntry>> = state.active.values().cloned().collect();
        for entry in active {
            if entry.phase() == JobPhase::Running
                && entry.request_running_cancel(JobPhase::Cancelling)
            {
                cancelled.take_resources(&entry);
                state.running_cancelling += 1;
                state.counters.cancelled += 1;
                remove_active_key(&mut state, &entry);
                state.mark_dirty(entry.id);
            }
        }
        drop(state);
        drop(cancelled);
        self.cv.notify_all();
    }

    fn take_next_job(&self, state: &mut SchedulerState) -> Option<Arc<JobEntry>> {
        loop {
            if state.running_total >= self.budget.max_workers {
                return None;
            }
            if let Some(entry) = state.pending_interactive.pop_front() {
                if entry.mark_running() {
                    Self::start_running(state, entry.clone(), false);
                    return Some(entry);
                }
                continue;
            }
            if state.running_background >= self.budget.background_workers() {
                return None;
            }
            let Some(entry) = state.pending_background.pop_front() else {
                return None;
            };
            if entry.mark_running() {
                Self::start_running(state, entry.clone(), true);
                return Some(entry);
            }
        }
    }

    fn start_running(state: &mut SchedulerState, entry: Arc<JobEntry>, background: bool) {
        state.running_total += 1;
        if background {
            state.running_background += 1;
            state.counters.peak_running_background = state
                .counters
                .peak_running_background
                .max(state.running_background);
        }
        state.counters.started += 1;
        state.counters.peak_running = state.counters.peak_running.max(state.running_total);
        state.mark_dirty(entry.id);
    }

    fn run_task(shared: Arc<Self>, entry: Arc<JobEntry>) {
        let result = if let Some(task) = entry.take_task() {
            let context = JobContext {
                entry: Arc::clone(&entry),
                shared: Arc::clone(&shared),
            };
            match catch_unwind(AssertUnwindSafe(|| task(context))) {
                Ok(result) => result,
                Err(payload) => {
                    shared.note_panic();
                    Err(JobError::Failed(format!(
                        "worker panicked: {}",
                        panic_message(payload)
                    )))
                }
            }
        } else {
            Err(JobError::Cancelled)
        };
        shared.finish_running(entry, result);
    }

    fn note_panic(&self) {
        let mut state = lock_state(self);
        state.counters.worker_panics += 1;
    }

    fn finish_running(&self, entry: Arc<JobEntry>, result: Result<(), JobError>) {
        let finished = entry.finish(result);
        entry.unregister_resources();
        let mut state = lock_state(self);
        state.running_total = state.running_total.saturating_sub(1);
        if entry.spec.priority == JobPriority::Background {
            state.running_background = state.running_background.saturating_sub(1);
        }
        if matches!(
            finished.prior_phase,
            JobPhase::Cancelling | JobPhase::Superseded
        ) {
            state.running_cancelling = state.running_cancelling.saturating_sub(1);
        }
        match &finished.outcome {
            JobOutcome::Completed => state.counters.completed += 1,
            JobOutcome::Failed(_) => state.counters.failed += 1,
            JobOutcome::Cancelled => {
                if !finished.cancel_accounted {
                    state.counters.cancelled += 1;
                }
            }
            JobOutcome::Superseded => {
                if !finished.cancel_accounted {
                    state.counters.superseded += 1;
                }
            }
            JobOutcome::Rejected(_) => {}
        }
        state.active.remove(&entry.id);
        remove_active_key(&mut state, &entry);
        state.remember_progress(finished.snapshot, self.budget.recent_progress_limit);
        state.mark_dirty(entry.id);
        drop(state);
        entry.done_cv.notify_all();
        self.cv.notify_all();
    }
}

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

fn worker_loop(shared: Arc<Shared>) {
    loop {
        let entry = {
            let mut state = lock_state(&shared);
            loop {
                if state.shutdown {
                    return;
                }
                if let Some(entry) = shared.take_next_job(&mut state) {
                    break entry;
                }
                state = shared
                    .cv
                    .wait(state)
                    .unwrap_or_else(|error| error.into_inner());
            }
        };
        Shared::run_task(shared.clone(), entry);
    }
}

struct SchedulerInner {
    shared: Arc<Shared>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl SchedulerInner {
    fn join_workers(&self) {
        let handles: Vec<JoinHandle<()>> = {
            let mut workers = self
                .workers
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *workers)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for SchedulerInner {
    fn drop(&mut self) {
        self.shared.begin_shutdown();
        self.join_workers();
    }
}

/// Cloneable handle to the shared bounded worker pool. Dropping the last clone
/// cancels active jobs and joins the worker threads.
#[derive(Clone)]
pub struct JobScheduler {
    inner: Arc<SchedulerInner>,
}

impl JobScheduler {
    pub fn new(budget: JobBudget) -> Self {
        let shared = Arc::new(Shared::new(budget));
        let mut workers = Vec::with_capacity(shared.budget.max_workers);
        for index in 0..shared.budget.max_workers {
            let worker_shared = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .name(format!("rustpad-job-{index}"))
                .spawn(move || worker_loop(worker_shared))
                .expect("spawn RustPad worker thread");
            workers.push(handle);
        }
        Self {
            inner: Arc::new(SchedulerInner {
                shared,
                workers: Mutex::new(workers),
            }),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(JobBudget::default())
    }

    pub fn budget(&self) -> &JobBudget {
        &self.inner.shared.budget
    }

    pub fn submit<F>(&self, spec: JobSpec, task: F) -> Result<JobHandle, SubmitError>
    where
        F: FnOnce(JobContext) -> Result<(), JobError> + Send + 'static,
    {
        Shared::submit(&self.inner.shared, spec, Box::new(task))
    }

    /// Cancel one job by id. Returns false when it is already finished or
    /// already cancelling/superseded.
    pub fn cancel(&self, id: JobId) -> bool {
        self.inner.shared.cancel(id)
    }

    /// Cancel the current job registered under a supersede key.
    pub fn cancel_key(&self, key: &str) -> bool {
        self.inner.shared.cancel_key(key)
    }

    /// Request cancellation of every active job.
    pub fn cancel_all(&self) -> usize {
        self.inner.shared.cancel_all()
    }

    /// True only for the current, non-cancelled request.
    pub fn is_current(&self, id: JobId) -> bool {
        self.inner.shared.is_current(id)
    }

    /// Job currently registered for a supersede key, if still current.
    pub fn current_for_key(&self, key: &str) -> Option<JobId> {
        self.inner.shared.current_for_key(key)
    }

    pub fn progress(&self, id: JobId) -> Option<JobProgress> {
        self.inner.shared.progress(id)
    }

    pub fn active_progress(&self) -> Vec<JobProgress> {
        self.inner.shared.active_progress()
    }

    /// Drain at most `max` coalesced progress snapshots for batched UI updates.
    pub fn take_progress(&self, max: usize) -> Vec<JobProgress> {
        self.inner.shared.take_progress(max)
    }

    pub fn stats(&self) -> SchedulerStats {
        self.inner.shared.stats()
    }

    /// Stop accepting work, cancel active jobs and join the worker threads.
    /// Idempotent; also called when the last scheduler clone is dropped.
    pub fn shutdown(&self) {
        self.inner.shared.begin_shutdown();
        self.inner.join_workers();
    }
}

/// Handle returned to the submitter. Dropping it does not cancel the job.
pub struct JobHandle {
    entry: Arc<JobEntry>,
}

impl JobHandle {
    pub fn id(&self) -> JobId {
        self.entry.id
    }

    pub fn name(&self) -> &str {
        &self.entry.spec.name
    }

    pub fn priority(&self) -> JobPriority {
        self.entry.spec.priority
    }

    pub fn supersede_key(&self) -> Option<&str> {
        self.entry.spec.supersede_key.as_deref()
    }

    pub fn token(&self) -> Cancellation {
        self.entry.token.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.entry.token.is_cancelled()
    }

    pub fn is_finished(&self) -> bool {
        lock_record(&self.entry).finished
    }

    pub fn is_current(&self) -> bool {
        self.entry.is_current()
    }

    pub fn outcome(&self) -> Option<JobOutcome> {
        lock_record(&self.entry).outcome.clone()
    }

    pub fn progress(&self) -> JobProgress {
        self.entry.snapshot()
    }

    pub fn wait(&self) -> JobOutcome {
        let mut record = lock_record(&self.entry);
        loop {
            if record.finished {
                return record
                    .outcome
                    .clone()
                    .unwrap_or_else(|| JobOutcome::Failed("job has no outcome".to_owned()));
            }
            record = self
                .entry
                .done_cv
                .wait(record)
                .unwrap_or_else(|error| error.into_inner());
        }
    }

    pub fn wait_timeout(&self, timeout: Duration) -> Option<JobOutcome> {
        let deadline = Instant::now() + timeout;
        let mut record = lock_record(&self.entry);
        loop {
            if record.finished {
                return Some(
                    record
                        .outcome
                        .clone()
                        .unwrap_or_else(|| JobOutcome::Failed("job has no outcome".to_owned())),
                );
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (next, _) = self
                .entry
                .done_cv
                .wait_timeout(record, remaining)
                .unwrap_or_else(|error| error.into_inner());
            record = next;
        }
    }
}

impl ProgressSource for JobHandle {
    fn progress(&self) -> JobProgress {
        self.entry.snapshot()
    }
}

/// Worker context passed to each job closure. All worker types use the same
/// cancellation token, progress reporter and bounded result channel.
pub struct JobContext {
    entry: Arc<JobEntry>,
    shared: Arc<Shared>,
}

impl JobContext {
    pub fn id(&self) -> JobId {
        self.entry.id
    }

    pub fn name(&self) -> &str {
        &self.entry.spec.name
    }

    pub fn priority(&self) -> JobPriority {
        self.entry.spec.priority
    }

    pub fn cancellation(&self) -> &Cancellation {
        &self.entry.token
    }

    pub fn token(&self) -> Cancellation {
        self.entry.token.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.entry.token.is_cancelled()
    }

    /// True while this is still the current request (not cancelled, superseded
    /// or finished).
    pub fn is_current(&self) -> bool {
        self.entry.is_current()
    }

    pub fn check_current(&self) -> Result<(), JobError> {
        if self.entry.is_current() {
            Ok(())
        } else {
            Err(JobError::Cancelled)
        }
    }

    pub fn progress(&self) -> ProgressReporter {
        ProgressReporter {
            entry: Arc::clone(&self.entry),
        }
    }

    /// Open a bounded, cancellable result channel for this job. The queue is
    /// registered as a job resource, so cancelling or superseding clears any
    /// queued batches immediately.
    pub fn results<T: Send + 'static>(
        &self,
        limits: ResultLimits,
    ) -> (ResultSender<T>, ResultReceiver<T>) {
        let (sender, receiver, inner) = channel(
            self.entry.id,
            limits,
            self.entry.token.clone(),
            Arc::clone(&self.shared.results),
        );
        let resource: Arc<dyn JobResource> = inner;
        self.entry.register_resource(resource);
        (sender, receiver)
    }

    /// Convenience for workers using the scheduler's default batch limits.
    pub fn default_results<T: Send + 'static>(&self) -> (ResultSender<T>, ResultReceiver<T>) {
        self.results(self.shared.budget.default_result_limits())
    }
}

/// Cloneable worker progress reporter implementing the common
/// [`ProgressSink`] interface. Updates after cancellation/finish are ignored.
#[derive(Clone)]
pub struct ProgressReporter {
    entry: Arc<JobEntry>,
}

impl ProgressReporter {
    pub fn job_id(&self) -> JobId {
        self.entry.id
    }

    fn update(&self, update: impl FnOnce(&mut ProgressValues)) {
        self.entry.update_progress(update);
    }

    pub fn set_units(&self, done: u64, total: Option<u64>) {
        self.update(|progress| {
            progress.units_done = done;
            progress.units_total = total;
        });
    }

    pub fn set_total(&self, total: Option<u64>) {
        self.update(|progress| progress.units_total = total);
    }

    pub fn advance_units(&self, delta: u64) {
        self.update(|progress| {
            progress.units_done = progress.units_done.saturating_add(delta);
        });
    }

    pub fn set_bytes(&self, done: u64, total: Option<u64>) {
        self.update(|progress| {
            progress.bytes_done = done;
            progress.bytes_total = total;
        });
    }

    pub fn advance_bytes(&self, delta: u64) {
        self.update(|progress| {
            progress.bytes_done = progress.bytes_done.saturating_add(delta);
        });
    }

    pub fn set_message(&self, message: impl Into<String>) {
        self.update(|progress| progress.message = Some(message.into()));
    }

    pub fn clear_message(&self) {
        self.update(|progress| progress.message = None);
    }
}

impl ProgressSink for ProgressReporter {
    fn report(&self, values: ProgressValues) {
        self.update(|progress| *progress = values);
    }
}

impl ProgressSource for ProgressReporter {
    fn progress(&self) -> JobProgress {
        self.entry.snapshot()
    }
}

impl fmt::Debug for JobHandle {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("JobHandle")
            .field("id", &self.id())
            .field("name", &self.name())
            .field("priority", &self.priority())
            .finish()
    }
}

impl fmt::Debug for ProgressReporter {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("ProgressReporter")
            .field("job", &self.job_id())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const TIMEOUT: Duration = Duration::from_secs(3);

    #[test]
    fn t083_progress_queue_retains_only_recent_completed_jobs() {
        let scheduler = JobScheduler::new(JobBudget {
            recent_progress_limit: 2,
            ..JobBudget::default()
        });

        let mut completed = Vec::new();
        for index in 0..40 {
            let handle = scheduler
                .submit(JobSpec::background(format!("job {index}")), |_| Ok(()))
                .unwrap();
            assert_eq!(handle.wait_timeout(TIMEOUT), Some(JobOutcome::Completed));
            completed.push(handle.id());
        }
        let deadline = Instant::now() + TIMEOUT;
        while scheduler.stats().completed != 40 {
            assert!(
                Instant::now() < deadline,
                "terminal snapshots were not recorded"
            );
            thread::yield_now();
        }
        let state = lock_state(&scheduler.inner.shared);
        assert_eq!(state.dirty_progress.len(), 2);
        assert_eq!(state.dirty_progress_set.len(), 2);
        drop(state);
        let reported: Vec<_> = scheduler
            .take_progress(10)
            .into_iter()
            .map(|progress| progress.job)
            .collect();
        assert_eq!(reported, completed[38..]);
    }

    struct ReadStatsOnDrop {
        scheduler: JobScheduler,
        sender: mpsc::Sender<usize>,
    }

    impl Drop for ReadStatsOnDrop {
        fn drop(&mut self) {
            let _ = self.sender.send(self.scheduler.stats().pending);
        }
    }

    #[test]
    fn t083_cancelled_task_releases_captures_outside_scheduler_lock() {
        let (complete, completed) = mpsc::channel();
        thread::spawn(move || {
            let scheduler = JobScheduler::new(JobBudget {
                max_workers: 1,
                ..JobBudget::default()
            });
            let (started, running) = mpsc::channel();
            let blocker = scheduler
                .submit(JobSpec::background("blocking"), move |ctx| {
                    started.send(()).unwrap();
                    while !ctx.is_cancelled() {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Ok(())
                })
                .unwrap();
            running.recv_timeout(TIMEOUT).unwrap();
            let (send_stats, stats) = mpsc::channel();
            let on_drop = ReadStatsOnDrop {
                scheduler: scheduler.clone(),
                sender: send_stats,
            };
            let queued = scheduler
                .submit(JobSpec::background("queued"), move |_| {
                    drop(on_drop);
                    Ok(())
                })
                .unwrap();
            assert!(scheduler.cancel(queued.id()));
            assert_eq!(queued.wait_timeout(TIMEOUT), Some(JobOutcome::Cancelled));
            assert_eq!(stats.recv_timeout(TIMEOUT).unwrap(), 0);
            assert!(scheduler.cancel(blocker.id()));
            complete.send(()).unwrap();
        });
        completed
            .recv_timeout(TIMEOUT)
            .expect("cancellation must allow destructors to query the scheduler");
    }
}
