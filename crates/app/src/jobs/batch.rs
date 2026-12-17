//! Bounded, cancellable result batches between workers and the UI.
//!
//! A worker never gets an unbounded `mpsc` channel. [`ResultSender`] stages
//! items into bounded batches, then reserves quota from a scheduler-wide
//! [`ResultBudget`] (batches, items and bytes). If the UI has not drained yet
//! the worker blocks with a short cancellation-aware wait; cancelling or
//! superseding the job wakes it within a couple of milliseconds and clears all
//! queued batches so stale memory is released immediately.
//!
//! [`ResultReceiver::drain`] lets the GTK thread take at most a bounded number
//! of batches and items per tick. Results are tagged with their [`JobId`] and
//! are rejected once the job's cancellation token fires, so a stale worker can
//! never update a newer request.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustpad_search::Cancellation;

use super::progress::{JobId, QueueDepth};

/// How large one emitted batch may grow before it is handed to the UI queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResultLimits {
    pub max_batch_items: usize,
    pub max_batch_bytes: usize,
}

impl Default for ResultLimits {
    fn default() -> Self {
        Self {
            max_batch_items: 128,
            max_batch_bytes: 64 * 1024,
        }
    }
}

impl ResultLimits {
    pub fn new(max_batch_items: usize, max_batch_bytes: usize) -> Self {
        Self {
            max_batch_items: max_batch_items.max(1),
            max_batch_bytes: max_batch_bytes.max(1),
        }
    }

    pub(crate) fn clamped(self, max_items: usize, max_bytes: usize) -> Self {
        Self {
            max_batch_items: self.max_batch_items.clamp(1, max_items.max(1)),
            max_batch_bytes: self.max_batch_bytes.clamp(1, max_bytes.max(1)),
        }
    }
}

/// Why a worker could not queue a result batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueError {
    /// The job was cancelled or a newer request superseded it.
    Cancelled,
    /// The global result budget is full; retry after the UI drains.
    QueueFull,
    /// A single batch or item exceeds the configured global budget.
    ExceedsBudget,
    /// The UI dropped the receiver; nobody can consume this job's results.
    ReceiverGone,
}

impl fmt::Display for QueueError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Cancelled => "job cancelled",
            Self::QueueFull => "result queue is full",
            Self::ExceedsBudget => "result batch exceeds the queue budget",
            Self::ReceiverGone => "UI result receiver was dropped",
        })
    }
}

impl std::error::Error for QueueError {}

/// One batch of result items tagged with the job that produced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultBatch<T> {
    pub job: JobId,
    pub seq: u64,
    pub items: Vec<T>,
    pub bytes: usize,
}

/// Result of one bounded UI drain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drain<T> {
    pub batches: Vec<ResultBatch<T>>,
    pub items: usize,
    pub bytes: usize,
}

impl<T> Default for Drain<T> {
    fn default() -> Self {
        Self {
            batches: Vec::new(),
            items: 0,
            bytes: 0,
        }
    }
}

impl<T> Drain<T> {
    pub fn is_empty(&self) -> bool {
        self.items == 0 && self.batches.is_empty()
    }
}

/// Non-blocking receive error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecvError {
    Empty,
    Timeout,
    /// The job was cancelled/superseded, the sender finished, or the receiver
    /// was dropped.
    Closed,
}

impl fmt::Display for RecvError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Empty => "result queue is empty",
            Self::Timeout => "timed out waiting for a result batch",
            Self::Closed => "result queue is closed",
        })
    }
}

impl std::error::Error for RecvError {}

pub(crate) trait JobResource: Send + Sync {
    /// Release everything held by a cancelled or superseded job.
    fn release(&self);
}

pub(crate) struct BudgetSnapshot {
    pub batches: usize,
    pub items: usize,
    pub bytes: usize,
    pub peak_batches: usize,
    pub peak_items: usize,
    pub peak_bytes: usize,
    pub dropped_stale_batches: u64,
    pub dropped_stale_items: u64,
    pub dropped_stale_bytes: u64,
}

struct BudgetState {
    batches: usize,
    items: usize,
    bytes: usize,
    peak_batches: usize,
    peak_items: usize,
    peak_bytes: usize,
    dropped_stale_batches: u64,
    dropped_stale_items: u64,
    dropped_stale_bytes: u64,
    max_batches: usize,
    max_items: usize,
    max_bytes: usize,
}

/// Scheduler-wide result budget shared by every job's result queue.
pub(crate) struct ResultBudget {
    state: Mutex<BudgetState>,
    cv: Condvar,
}

impl ResultBudget {
    pub(crate) fn new(max_batches: usize, max_items: usize, max_bytes: usize) -> Self {
        Self {
            state: Mutex::new(BudgetState {
                batches: 0,
                items: 0,
                bytes: 0,
                peak_batches: 0,
                peak_items: 0,
                peak_bytes: 0,
                dropped_stale_batches: 0,
                dropped_stale_items: 0,
                dropped_stale_bytes: 0,
                max_batches: max_batches.max(1),
                max_items: max_items.max(1),
                max_bytes: max_bytes.max(1),
            }),
            cv: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BudgetState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn max_items(&self) -> usize {
        self.lock().max_items
    }

    pub(crate) fn max_bytes(&self) -> usize {
        self.lock().max_bytes
    }

    pub(crate) fn try_reserve(
        &self,
        batches: usize,
        items: usize,
        bytes: usize,
    ) -> Result<(), QueueError> {
        let mut state = self.lock();
        if batches > state.max_batches || items > state.max_items || bytes > state.max_bytes {
            return Err(QueueError::ExceedsBudget);
        }
        if state.batches + batches > state.max_batches
            || state.items + items > state.max_items
            || state.bytes + bytes > state.max_bytes
        {
            return Err(QueueError::QueueFull);
        }
        state.batches += batches;
        state.items += items;
        state.bytes += bytes;
        state.peak_batches = state.peak_batches.max(state.batches);
        state.peak_items = state.peak_items.max(state.items);
        state.peak_bytes = state.peak_bytes.max(state.bytes);
        Ok(())
    }

    pub(crate) fn release(&self, batches: usize, items: usize, bytes: usize) {
        let mut state = self.lock();
        state.batches = state.batches.saturating_sub(batches);
        state.items = state.items.saturating_sub(items);
        state.bytes = state.bytes.saturating_sub(bytes);
        self.cv.notify_all();
    }

    pub(crate) fn record_stale(&self, batches: u64, items: u64, bytes: u64) {
        let mut state = self.lock();
        state.dropped_stale_batches = state.dropped_stale_batches.saturating_add(batches);
        state.dropped_stale_items = state.dropped_stale_items.saturating_add(items);
        state.dropped_stale_bytes = state.dropped_stale_bytes.saturating_add(bytes);
    }

    pub(crate) fn wait_for_change(&self, timeout: Duration) {
        let state = self.lock();
        let _ = self.cv.wait_timeout(state, timeout);
    }

    pub(crate) fn snapshot(&self) -> BudgetSnapshot {
        let state = self.lock();
        BudgetSnapshot {
            batches: state.batches,
            items: state.items,
            bytes: state.bytes,
            peak_batches: state.peak_batches,
            peak_items: state.peak_items,
            peak_bytes: state.peak_bytes,
            dropped_stale_batches: state.dropped_stale_batches,
            dropped_stale_items: state.dropped_stale_items,
            dropped_stale_bytes: state.dropped_stale_bytes,
        }
    }
}

struct StoredItem<T> {
    value: T,
    bytes: usize,
}

struct StoredBatch<T> {
    seq: u64,
    items: Vec<StoredItem<T>>,
    bytes: usize,
}

struct QueueState<T> {
    batches: VecDeque<StoredBatch<T>>,
    items: usize,
    bytes: usize,
    next_seq: u64,
    released: bool,
    receiver_gone: bool,
    sender_gone: bool,
}

pub(crate) struct QueueInner<T> {
    job: JobId,
    limits: ResultLimits,
    token: Cancellation,
    budget: Arc<ResultBudget>,
    state: Mutex<QueueState<T>>,
    cv: Condvar,
}

impl<T> QueueInner<T> {
    fn lock(&self) -> MutexGuard<'_, QueueState<T>> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn abort_error(&self) -> Option<QueueError> {
        if self.token.is_cancelled() {
            return Some(QueueError::Cancelled);
        }
        let state = self.lock();
        if state.released {
            Some(QueueError::Cancelled)
        } else if state.receiver_gone {
            Some(QueueError::ReceiverGone)
        } else {
            None
        }
    }
}

impl<T: Send + 'static> QueueInner<T> {
    fn clear_stale(&self) {
        let (batches, items, bytes) = {
            let mut state = self.lock();
            let counts = (state.batches.len(), state.items, state.bytes);
            state.batches.clear();
            state.items = 0;
            state.bytes = 0;
            state.released = true;
            counts
        };
        if batches > 0 || items > 0 || bytes > 0 {
            self.budget.release(batches, items, bytes);
            self.budget
                .record_stale(batches as u64, items as u64, bytes as u64);
        }
        self.cv.notify_all();
    }

    fn mark_receiver_gone(&self) {
        let (batches, items, bytes) = {
            let mut state = self.lock();
            if state.receiver_gone {
                return;
            }
            state.receiver_gone = true;
            let counts = (state.batches.len(), state.items, state.bytes);
            state.batches.clear();
            state.items = 0;
            state.bytes = 0;
            counts
        };
        if batches > 0 || items > 0 || bytes > 0 {
            self.budget.release(batches, items, bytes);
        }
        self.cv.notify_all();
    }

    fn flush_blocking(
        &self,
        staging: &mut Vec<StoredItem<T>>,
        staging_bytes: &mut usize,
    ) -> Result<(), QueueError> {
        if staging.is_empty() {
            return Ok(());
        }
        let items = staging.len();
        let bytes = *staging_bytes;
        loop {
            if let Some(error) = self.abort_error() {
                staging.clear();
                *staging_bytes = 0;
                return Err(error);
            }
            match self.budget.try_reserve(1, items, bytes) {
                Ok(()) => break,
                Err(QueueError::QueueFull) => {
                    // Short waits keep cancellation latency bounded even though
                    // the result budget has no direct notification hook.
                    self.budget.wait_for_change(Duration::from_millis(2));
                }
                Err(error) => return Err(error),
            }
        }
        let stored = std::mem::take(staging);
        *staging_bytes = 0;
        let mut state = self.lock();
        if self.token.is_cancelled() || state.released || state.receiver_gone {
            let error = if state.receiver_gone {
                QueueError::ReceiverGone
            } else {
                QueueError::Cancelled
            };
            drop(state);
            self.budget.release(1, items, bytes);
            return Err(error);
        }
        let seq = state.next_seq;
        state.next_seq += 1;
        state.items += items;
        state.bytes += bytes;
        state.batches.push_back(StoredBatch {
            seq,
            items: stored,
            bytes,
        });
        drop(state);
        self.cv.notify_all();
        Ok(())
    }

    fn flush_nonblocking(
        &self,
        staging: &mut Vec<StoredItem<T>>,
        staging_bytes: &mut usize,
    ) -> Result<(), QueueError> {
        if staging.is_empty() {
            return Ok(());
        }
        if let Some(error) = self.abort_error() {
            staging.clear();
            *staging_bytes = 0;
            return Err(error);
        }
        let items = staging.len();
        let bytes = *staging_bytes;
        self.budget.try_reserve(1, items, bytes)?;
        let stored = std::mem::take(staging);
        *staging_bytes = 0;
        let mut state = self.lock();
        if self.token.is_cancelled() || state.released || state.receiver_gone {
            let error = if state.receiver_gone {
                QueueError::ReceiverGone
            } else {
                QueueError::Cancelled
            };
            drop(state);
            self.budget.release(1, items, bytes);
            return Err(error);
        }
        let seq = state.next_seq;
        state.next_seq += 1;
        state.items += items;
        state.bytes += bytes;
        state.batches.push_back(StoredBatch {
            seq,
            items: stored,
            bytes,
        });
        drop(state);
        self.cv.notify_all();
        Ok(())
    }
}

impl<T: Send + 'static> JobResource for QueueInner<T> {
    fn release(&self) {
        self.clear_stale();
    }
}

pub(crate) fn channel<T: Send + 'static>(
    job: JobId,
    limits: ResultLimits,
    token: Cancellation,
    budget: Arc<ResultBudget>,
) -> (ResultSender<T>, ResultReceiver<T>, Arc<QueueInner<T>>) {
    let limits = limits.clamped(budget.max_items(), budget.max_bytes());
    let inner = Arc::new(QueueInner {
        job,
        limits,
        token,
        budget,
        state: Mutex::new(QueueState {
            batches: VecDeque::new(),
            items: 0,
            bytes: 0,
            next_seq: 1,
            released: false,
            receiver_gone: false,
            sender_gone: false,
        }),
        cv: Condvar::new(),
    });
    let sender = ResultSender {
        inner: Arc::clone(&inner),
        staging: Vec::new(),
        staging_bytes: 0,
    };
    let receiver = ResultReceiver {
        inner: Arc::clone(&inner),
    };
    (sender, receiver, inner)
}

/// Worker-side bounded batch sender. Call [`ResultSender::flush`] before
/// returning from a job to surface backpressure/errors deterministically; a
/// final partial batch is also flushed on drop when space is available.
pub struct ResultSender<T: Send + 'static> {
    inner: Arc<QueueInner<T>>,
    staging: Vec<StoredItem<T>>,
    staging_bytes: usize,
}

impl<T: Send + 'static> ResultSender<T> {
    pub fn job_id(&self) -> JobId {
        self.inner.job
    }

    pub fn limits(&self) -> ResultLimits {
        self.inner.limits
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.token.is_cancelled()
    }

    /// Stage one item using its in-memory size as the byte weight. For payloads
    /// that own heap buffers (search previews, decoded lines), use
    /// [`ResultSender::send_weighted`] so the byte budget is exact.
    pub fn send(&mut self, item: T) -> Result<(), QueueError> {
        let bytes = std::mem::size_of_val(&item).max(1);
        self.send_weighted(item, bytes)
    }

    /// Stage one item accounting `bytes` against the byte budget.
    pub fn send_weighted(&mut self, item: T, bytes: usize) -> Result<(), QueueError> {
        let bytes = bytes.max(1);
        if let Some(error) = self.inner.abort_error() {
            return Err(error);
        }
        if bytes > self.inner.budget.max_bytes() || self.inner.limits.max_batch_items == 0 {
            return Err(QueueError::ExceedsBudget);
        }
        if !self.staging.is_empty()
            && (self.staging.len() >= self.inner.limits.max_batch_items
                || self.staging_bytes.saturating_add(bytes) > self.inner.limits.max_batch_bytes)
        {
            self.flush()?;
        }
        self.staging.push(StoredItem { value: item, bytes });
        self.staging_bytes = self.staging_bytes.saturating_add(bytes);
        if self.staging.len() >= self.inner.limits.max_batch_items
            || self.staging_bytes >= self.inner.limits.max_batch_bytes
        {
            self.flush()?;
        }
        Ok(())
    }

    /// Try to stage one item, flushing synchronously if the batch becomes full.
    /// Returns [`QueueError::QueueFull`] instead of waiting when the global
    /// result budget is exhausted.
    pub fn try_send_weighted(&mut self, item: T, bytes: usize) -> Result<(), QueueError> {
        let bytes = bytes.max(1);
        if let Some(error) = self.inner.abort_error() {
            return Err(error);
        }
        if bytes > self.inner.budget.max_bytes() {
            return Err(QueueError::ExceedsBudget);
        }
        if !self.staging.is_empty()
            && (self.staging.len() >= self.inner.limits.max_batch_items
                || self.staging_bytes.saturating_add(bytes) > self.inner.limits.max_batch_bytes)
        {
            self.try_flush()?;
        }
        self.staging.push(StoredItem { value: item, bytes });
        self.staging_bytes = self.staging_bytes.saturating_add(bytes);
        if self.staging.len() >= self.inner.limits.max_batch_items
            || self.staging_bytes >= self.inner.limits.max_batch_bytes
        {
            self.try_flush()?;
        }
        Ok(())
    }

    /// Flush the staged batch, waiting with bounded latency for UI space.
    pub fn flush(&mut self) -> Result<(), QueueError> {
        self.inner
            .flush_blocking(&mut self.staging, &mut self.staging_bytes)
    }

    /// Flush without waiting. The staged items are retained if the queue is
    /// full so the caller can retry after the UI drains.
    pub fn try_flush(&mut self) -> Result<(), QueueError> {
        self.inner
            .flush_nonblocking(&mut self.staging, &mut self.staging_bytes)
    }
}

impl<T: Send + 'static> Drop for ResultSender<T> {
    fn drop(&mut self) {
        let _ = self.try_flush();
        let mut state = self.inner.lock();
        state.sender_gone = true;
        drop(state);
        self.inner.cv.notify_all();
    }
}

/// UI-side result queue. Only drain on the GTK main thread; the receiver has
/// no GTK dependency and is safe to own in a `RefCell`/handler closure.
pub struct ResultReceiver<T: Send + 'static> {
    inner: Arc<QueueInner<T>>,
}

impl<T: Send + 'static> ResultReceiver<T> {
    pub fn job_id(&self) -> JobId {
        self.inner.job
    }

    pub fn limits(&self) -> ResultLimits {
        self.inner.limits
    }

    pub fn queued(&self) -> QueueDepth {
        let state = self.inner.lock();
        QueueDepth {
            jobs: 0,
            batches: state.batches.len(),
            items: state.items,
            bytes: state.bytes,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.token.is_cancelled()
    }

    /// Pop at most `max_batches` and `max_items` items. The first item budget
    /// may split a queued batch; the remaining items stay queued for the next
    /// UI tick. Stale/cancelled queues are cleared and return an empty drain.
    pub fn drain(&self, max_batches: usize, max_items: usize) -> Drain<T> {
        if max_batches == 0 || max_items == 0 {
            return Drain::default();
        }
        let mut out: Drain<T> = Drain::default();
        let mut release_batches = 0usize;
        let mut release_items = 0usize;
        let mut release_bytes = 0usize;
        let mut stale_batches = 0usize;
        let mut stale_items = 0usize;
        let mut stale_bytes = 0usize;
        {
            let mut state = self.inner.lock();
            if self.inner.token.is_cancelled() || state.released {
                stale_batches = state.batches.len();
                stale_items = state.items;
                stale_bytes = state.bytes;
                state.batches.clear();
                state.items = 0;
                state.bytes = 0;
                state.released = true;
                release_batches += stale_batches;
                release_items += stale_items;
                release_bytes += stale_bytes;
            } else {
                while out.batches.len() < max_batches && out.items < max_items {
                    let remaining = max_items - out.items;
                    let (take, whole, seq) = match state.batches.front() {
                        Some(front) => {
                            let take = remaining.min(front.items.len());
                            (take, take == front.items.len(), front.seq)
                        }
                        None => break,
                    };
                    if take == 0 {
                        break;
                    }
                    if whole {
                        let batch = match state.batches.pop_front() {
                            Some(batch) => batch,
                            None => break,
                        };
                        release_batches += 1;
                        release_items += batch.items.len();
                        release_bytes += batch.bytes;
                        state.items = state.items.saturating_sub(batch.items.len());
                        state.bytes = state.bytes.saturating_sub(batch.bytes);
                        let items: Vec<T> =
                            batch.items.into_iter().map(|item| item.value).collect();
                        out.items += items.len();
                        out.bytes += batch.bytes;
                        out.batches.push(ResultBatch {
                            job: self.inner.job,
                            seq,
                            items,
                            bytes: batch.bytes,
                        });
                    } else {
                        let taken: Vec<StoredItem<T>> = {
                            let Some(front) = state.batches.front_mut() else {
                                break;
                            };
                            front.items.drain(..take).collect()
                        };
                        let taken_bytes: usize = taken.iter().map(|item| item.bytes).sum();
                        if let Some(front) = state.batches.front_mut() {
                            front.bytes = front.bytes.saturating_sub(taken_bytes);
                        }
                        state.items = state.items.saturating_sub(take);
                        state.bytes = state.bytes.saturating_sub(taken_bytes);
                        release_items += take;
                        release_bytes += taken_bytes;
                        let items: Vec<T> = taken.into_iter().map(|item| item.value).collect();
                        out.items += items.len();
                        out.bytes += taken_bytes;
                        out.batches.push(ResultBatch {
                            job: self.inner.job,
                            seq,
                            items,
                            bytes: taken_bytes,
                        });
                    }
                }
            }
        }
        if release_batches > 0 || release_items > 0 || release_bytes > 0 {
            self.inner
                .budget
                .release(release_batches, release_items, release_bytes);
        }
        if stale_batches > 0 || stale_items > 0 || stale_bytes > 0 {
            self.inner.budget.record_stale(
                stale_batches as u64,
                stale_items as u64,
                stale_bytes as u64,
            );
        }
        out
    }

    /// Try to receive one whole queued batch.
    pub fn try_recv_batch(&self) -> Result<ResultBatch<T>, RecvError> {
        let mut drained = self.drain(1, usize::MAX);
        if let Some(batch) = drained.batches.pop() {
            return Ok(batch);
        }
        let state = self.inner.lock();
        if self.inner.token.is_cancelled() || state.released || state.sender_gone {
            Err(RecvError::Closed)
        } else {
            Err(RecvError::Empty)
        }
    }

    /// Wait up to `timeout` for a batch, waking early on push, close or cancel.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<ResultBatch<T>, RecvError> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.try_recv_batch() {
                Ok(batch) => return Ok(batch),
                Err(RecvError::Closed) => return Err(RecvError::Closed),
                Err(RecvError::Empty) | Err(RecvError::Timeout) => {}
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RecvError::Timeout);
            }
            let state = self.inner.lock();
            if self.inner.token.is_cancelled() || state.released {
                drop(state);
                continue;
            }
            if !state.batches.is_empty() || state.sender_gone {
                drop(state);
                continue;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (state, _) = self
                .inner
                .cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(|error| error.into_inner());
            drop(state);
        }
    }
}

impl<T: Send + 'static> Drop for ResultReceiver<T> {
    fn drop(&mut self) {
        self.inner.mark_receiver_gone();
    }
}
