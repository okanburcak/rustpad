//! Asynchronous opening of ordinary files (T080).
//!
//! Opening a file happens on a worker thread: the descriptor is opened
//! non-blocking, inspected to make sure it really is a regular file, then read
//! in bounded chunks and decoded with the same codec and `FileState` semantics
//! as a normal synchronous open. The UI thread never performs file I/O or
//! decoding; it receives progress events from a bounded channel and final
//! results from a bounded handoff queue.
//!
//! Every open operation is bound to the tab and operation that requested it.
//!
//! * Starting another open for the same tab (or closing the tab / cancelling
//!   the operation) invalidates the previous operation. A result that arrives
//!   afterwards is rejected and never enters the handoff queue for another tab.
//! * A decoder or I/O failure is delivered as `Err(OpenFailure)` for that
//!   operation. The service never mutates an editor buffer; callers therefore
//!   keep the existing buffer intact unless they apply an `Ok(OpenedFile)`.
//! * The number of active workers plus ready results, and the number of queued
//!   progress events, are explicitly bounded by [`AsyncOpenLimits`]. Visible
//!   [`AsyncOpenStats`] report the current usage and lifetimes counters.
//! * Cancelling or closing detaches the worker (`std::thread::JoinHandle` is
//!   dropped, never joined on the UI thread); the worker observes its cancel
//!   flag between bounded reads and discards its result.
//! * No GTK object is touched here. The caller presents `OpenedFile` on the
//!   main thread after checking the tab and operation ids.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use crate::codec::{self, check_editable_text, CodecError, DecodedText, Encoding as CodecEncoding};
use crate::files::FileState;
use crate::watch::{FileIdentity, FileVersion};
use crate::{
    Encoding as LegacyEncoding, FileFormat as LegacyFileFormat, LineEnding as LegacyLineEnding,
};

/// Default maximum file size accepted by asynchronous ordinary open.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Default read chunk used by a worker.
pub const DEFAULT_CHUNK_BYTES: usize = 64 * 1024;
/// Default maximum number of workers plus handoff results.
pub const DEFAULT_MAX_IN_FLIGHT: usize = 4;
/// Default number of final results held in the bounded handoff queue.
pub const DEFAULT_HANDOFF_CAPACITY: usize = 4;
/// Default number of progress events buffered for the UI thread.
pub const DEFAULT_PROGRESS_CAPACITY: usize = 64;
/// Default byte interval between progress events.
pub const DEFAULT_PROGRESS_STEP_BYTES: u64 = 256 * 1024;

/// Stable identifier for an editor tab. The application owns the mapping
/// between this token and its `DocumentId`/tab object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TabId(pub u64);

impl TabId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// Identifier for one open attempt. Every `open` call gets a new id, so a
/// completion can be checked against the operation that is still current for
/// its tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OperationId(pub u64);

impl OperationId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// Alias used by callers that prefer the longer name.
pub type OpenOperationId = OperationId;

/// Resource budgets for ordinary asynchronous open. All values are enforced
/// per service instance; zero values are normalized to safe minimums.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AsyncOpenLimits {
    /// Largest file a worker will read. A file larger than this fails with
    /// [`OpenFailure::TooLarge`] and no decoded buffer is produced.
    pub max_file_bytes: u64,
    /// Files strictly larger than this are not read into an editable buffer:
    /// the worker reports [`OpenFailure::RequiresLargeViewer`] as soon as the
    /// opened descriptor or a read crosses this limit so the caller can route
    /// the file to the bounded large-file viewer without a complete read.
    /// `u64::MAX` disables the check.
    pub large_view_bytes: u64,
    /// Read buffer size / bounded read chunk.
    pub chunk_bytes: usize,
    /// Maximum number of active workers plus ready handoff results.
    pub max_in_flight: usize,
    /// Capacity of the final-result handoff queue. Normalized to at least
    /// `max_in_flight`, so a completed worker never blocks trying to present
    /// its result.
    pub handoff_capacity: usize,
    /// Capacity of the bounded progress channel. When full, intermediate
    /// progress updates are dropped; read work still continues and completes.
    pub progress_capacity: usize,
    /// Report a reading progress event after this many additional bytes.
    pub progress_step_bytes: u64,
}

impl Default for AsyncOpenLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            large_view_bytes: u64::MAX,
            chunk_bytes: DEFAULT_CHUNK_BYTES,
            max_in_flight: DEFAULT_MAX_IN_FLIGHT,
            handoff_capacity: DEFAULT_HANDOFF_CAPACITY,
            progress_capacity: DEFAULT_PROGRESS_CAPACITY,
            progress_step_bytes: DEFAULT_PROGRESS_STEP_BYTES,
        }
    }
}

impl AsyncOpenLimits {
    /// The limits actually enforced by [`AsyncOpenService::new`]. Callers
    /// that display or persist budgets must use this instead of reimplementing
    /// the normalization, so the visible values always match the service.
    pub fn normalized(mut self) -> Self {
        self.max_file_bytes = self.max_file_bytes.max(1);
        self.large_view_bytes = self.large_view_bytes.max(1);
        self.chunk_bytes = self.chunk_bytes.max(1);
        self.max_in_flight = self.max_in_flight.max(1);
        self.handoff_capacity = self.handoff_capacity.max(self.max_in_flight);
        self.progress_capacity = self.progress_capacity.max(1);
        if self.progress_step_bytes == 0 {
            self.progress_step_bytes = self.chunk_bytes as u64;
        }
        self
    }
}

/// The phase reported by an [`OpenProgress`] event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenPhase {
    /// Reading raw bytes from the opened descriptor.
    Reading,
    /// Decoding the complete bounded byte buffer on the worker thread.
    Decoding,
}

/// Progress for one open operation. Progress updates are advisory: the
/// channel is bounded and intermediate reading events may be dropped when the
/// UI has not polled yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenProgress {
    pub tab: TabId,
    pub operation: OperationId,
    pub phase: OpenPhase,
    /// Bytes read so far (for `Decoding`, the complete raw byte count).
    pub bytes_read: u64,
    /// Size observed on the opened descriptor before reading, when available.
    pub total_bytes: Option<u64>,
}

/// Why an open failed. Failure leaves any existing editor buffer untouched;
/// the caller decides how to report the error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenFailure {
    NotRegularFile {
        path: PathBuf,
    },
    TooLarge {
        path: PathBuf,
        limit_bytes: u64,
        /// At least one byte more than the limit. For an oversized metadata
        /// length this is the observed length; during a growing read it is
        /// the size of the chunk that crossed the limit.
        observed_bytes: u64,
    },
    /// The file crossed the configured large-file viewer threshold while it
    /// was being opened. No decoded editable buffer was produced (and reading
    /// stopped at the threshold), so the caller can open the path in the
    /// bounded read-only viewer instead of showing an error.
    RequiresLargeViewer {
        path: PathBuf,
        threshold_bytes: u64,
        observed_bytes: u64,
    },
    Io {
        path: PathBuf,
        kind: io::ErrorKind,
        message: String,
    },
    /// Decoder error from the same strict codec used by normal open. Includes
    /// the encoding and byte offset for [`CodecError::InvalidEncoding`].
    Decode(CodecError),
}

impl OpenFailure {
    fn io(path: &Path, error: &io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            kind: error.kind(),
            message: error.to_string(),
        }
    }
}

impl fmt::Display for OpenFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenFailure::NotRegularFile { path } => {
                write!(f, "{} is not a regular file", path.display())
            }
            OpenFailure::TooLarge {
                path,
                limit_bytes,
                observed_bytes,
            } => write!(
                f,
                "{} is too large to open asynchronously ({observed_bytes} bytes; limit {limit_bytes} bytes)",
                path.display()
            ),
            OpenFailure::RequiresLargeViewer {
                path,
                threshold_bytes,
                observed_bytes,
            } => write!(
                f,
                "{} is above the editable-buffer viewer threshold ({observed_bytes} bytes; threshold {threshold_bytes} bytes) and must open in the large-file viewer",
                path.display()
            ),
            OpenFailure::Io {
                path, message, ..
            } => {
                if message.is_empty() {
                    write!(f, "{}: I/O error", path.display())
                } else {
                    write!(f, "{}: {message}", path.display())
                }
            }
            OpenFailure::Decode(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for OpenFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            OpenFailure::Decode(error) => Some(error),
            OpenFailure::TooLarge { .. }
            | OpenFailure::RequiresLargeViewer { .. }
            | OpenFailure::NotRegularFile { .. }
            | OpenFailure::Io { .. } => None,
        }
    }
}

/// Why an open request could not be started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartError {
    /// The tab was closed with [`AsyncOpenService::close_tab`] and has not
    /// been reopened for a new document.
    TargetClosed(TabId),
    /// The worker and handoff budget is full. Present an earlier result or
    /// cancel an earlier operation and retry.
    TooManyInFlight { limit: usize },
    Io {
        path: PathBuf,
        kind: io::ErrorKind,
        message: String,
    },
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::TargetClosed(tab) => write!(f, "tab {} is closed", tab.0),
            StartError::TooManyInFlight { limit } => {
                write!(f, "too many file opens in flight (limit {limit})")
            }
            StartError::Io { path, message, .. } => {
                write!(f, "{}: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for StartError {}

/// A successfully opened ordinary document. It carries the exact decoded text,
/// raw bytes, detected/explicit encoding, line-ending report, file identity and
/// the legacy [`FileState`] (path, saved text and save format) produced exactly
/// as a normal open does.
#[derive(Debug, PartialEq, Eq)]
pub struct OpenedFile {
    pub path: PathBuf,
    /// The same state a synchronous open installs for the tab. Untitled/clean
    /// bookkeeping and save/encoding fallback match `open_document`.
    pub state: FileState,
    /// Decoded text: no BOM, original line endings and missing final newline
    /// preserved.
    pub text: String,
    /// The authoritative codec encoding (including explicit single-byte or
    /// BOM-less UTF-16 choices, which legacy `FileState` maps to UTF-8).
    pub encoding: CodecEncoding,
    /// Codec format: encoding plus detected line-ending style.
    pub format: codec::FileFormat,
    pub line_endings: codec::LineEndingSummary,
    /// Identity of the descriptor that was actually opened, on filesystems
    /// that expose device/inode.
    pub identity: Option<FileIdentity>,
    /// Exact bytes the text was decoded from, usable as the watcher/save
    /// baseline without a second read.
    pub bytes: Vec<u8>,
    /// Watcher baseline (length, descriptor mtime, digest of `bytes`,
    /// identity) computed on the worker so installing the result needs no
    /// file I/O or hashing on the UI thread. `modified` is `None` when the
    /// file's size changed while it was read (the version is then not a
    /// stable disk state, and the next watcher poll reports the change).
    pub version: FileVersion,
    /// Whether the opened descriptor's permissions are read-only.
    pub read_only: bool,
}

/// One completed operation, tagged with the tab and operation it belongs to.
#[derive(Debug, PartialEq, Eq)]
pub struct OpenCompletion {
    pub tab: TabId,
    pub operation: OperationId,
    pub result: Result<OpenedFile, OpenFailure>,
}

/// Cumulative counters for one service, useful for tests and diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AsyncOpenCounters {
    pub started: u64,
    /// Results (success or reported failure) placed in the handoff queue.
    pub completed: u64,
    pub delivered_ok: u64,
    pub delivered_failed: u64,
    /// Operations, workers or queued results invalidated by cancel/close or by
    /// replacing an earlier open for the same tab.
    pub cancelled: u64,
    /// Worker results discarded because their tab/operation was no longer
    /// active, or stale results skipped when presenting.
    pub stale_rejected: u64,
}

/// Snapshot of the service's budgets and current occupancy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AsyncOpenStats {
    /// Workers currently reading or decoding.
    pub workers: usize,
    /// Final results waiting in the bounded handoff queue.
    pub ready_results: usize,
    pub max_in_flight: usize,
    pub handoff_capacity: usize,
    pub progress_capacity: usize,
    pub max_file_bytes: u64,
    pub large_view_bytes: u64,
    pub chunk_bytes: usize,
    pub counters: AsyncOpenCounters,
}

impl AsyncOpenStats {
    pub fn in_flight(&self) -> usize {
        self.workers + self.ready_results
    }
}

struct WorkerEntry {
    tab: TabId,
    cancel: Arc<AtomicBool>,
}

struct State {
    closed: HashSet<TabId>,
    latest: HashMap<TabId, OperationId>,
    workers: HashMap<OperationId, WorkerEntry>,
    handoff: VecDeque<OpenCompletion>,
    counters: AsyncOpenCounters,
}

struct Shared {
    limits: AsyncOpenLimits,
    state: Mutex<State>,
    next_operation: AtomicU64,
}

fn lock_state(shared: &Shared) -> MutexGuard<'_, State> {
    shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cancel_operation_in_state(state: &mut State, operation: OperationId) -> bool {
    // A worker still owns its slot until it actually returns, even if a
    // file read or decode delays cooperative cancellation.
    let cancelled_worker = state
        .workers
        .get(&operation)
        .is_some_and(|entry| !entry.cancel.swap(true, Ordering::AcqRel));
    let before = state.handoff.len();
    state.handoff.retain(|result| result.operation != operation);
    cancelled_worker || state.handoff.len() != before
}

/// Bounded asynchronous-open service. All methods are safe to call from the
/// UI thread; worker threads only communicate through shared state and the
/// bounded progress channel.
pub struct AsyncOpenService {
    shared: Arc<Shared>,
    progress_tx: SyncSender<OpenProgress>,
    progress_rx: Mutex<Receiver<OpenProgress>>,
}

impl fmt::Debug for AsyncOpenService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncOpenService")
            .field("limits", &self.shared.limits)
            .field("stats", &self.stats())
            .finish()
    }
}

impl AsyncOpenService {
    pub fn new(limits: AsyncOpenLimits) -> Self {
        let limits = limits.normalized();
        let (progress_tx, progress_rx) = mpsc::sync_channel(limits.progress_capacity);
        Self {
            shared: Arc::new(Shared {
                limits,
                state: Mutex::new(State {
                    closed: HashSet::new(),
                    latest: HashMap::new(),
                    workers: HashMap::new(),
                    handoff: VecDeque::new(),
                    counters: AsyncOpenCounters::default(),
                }),
                next_operation: AtomicU64::new(0),
            }),
            progress_tx,
            progress_rx: Mutex::new(progress_rx),
        }
    }

    /// The normalized limits currently enforced.
    pub fn limits(&self) -> AsyncOpenLimits {
        self.shared.limits
    }

    /// Current occupancy and cumulative counters. Includes the effective
    /// handoff and progress bounds so callers can display them.
    pub fn stats(&self) -> AsyncOpenStats {
        let state = lock_state(&self.shared);
        AsyncOpenStats {
            workers: state.workers.len(),
            ready_results: state.handoff.len(),
            max_in_flight: self.shared.limits.max_in_flight,
            handoff_capacity: self.shared.limits.handoff_capacity,
            progress_capacity: self.shared.limits.progress_capacity,
            max_file_bytes: self.shared.limits.max_file_bytes,
            large_view_bytes: self.shared.limits.large_view_bytes,
            chunk_bytes: self.shared.limits.chunk_bytes,
            counters: state.counters,
        }
    }

    /// Ask a worker to read and decode `path` for `tab`.
    ///
    /// `encoding = None` uses BOM/UTF-8 detection, exactly like a normal open.
    /// `Some(encoding)` decodes with that explicit codec. Starting a new open
    /// for a tab invalidates/cancels its previous operation.
    pub fn open(
        &self,
        tab: TabId,
        path: impl AsRef<Path>,
        encoding: Option<CodecEncoding>,
    ) -> Result<OperationId, StartError> {
        let path = path.as_ref().to_path_buf();
        let mut state = lock_state(&self.shared);
        if state.closed.contains(&tab) {
            return Err(StartError::TargetClosed(tab));
        }
        if let Some(previous) = state.latest.remove(&tab) {
            if cancel_operation_in_state(&mut state, previous) {
                state.counters.cancelled += 1;
            }
        }
        if state.workers.len() + state.handoff.len() >= self.shared.limits.max_in_flight
            || state.handoff.len() >= self.shared.limits.handoff_capacity
        {
            return Err(StartError::TooManyInFlight {
                limit: self.shared.limits.max_in_flight,
            });
        }
        let operation = OperationId(
            self.shared
                .next_operation
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1),
        );
        let cancel = Arc::new(AtomicBool::new(false));
        state.workers.insert(
            operation,
            WorkerEntry {
                tab,
                cancel: cancel.clone(),
            },
        );
        state.latest.insert(tab, operation);
        state.counters.started += 1;
        drop(state);

        let shared = self.shared.clone();
        let progress_tx = self.progress_tx.clone();
        let limits = self.shared.limits;
        let worker_path = path.clone();
        let spawned = thread::Builder::new()
            .name(format!("rustpad-async-open-{}", operation.0))
            .spawn(move || {
                run_worker(
                    shared,
                    tab,
                    operation,
                    worker_path,
                    encoding,
                    limits,
                    cancel,
                    progress_tx,
                );
            });
        match spawned {
            Ok(handle) => {
                // Detach: closing/cancelling signals the worker through its
                // cancel flag; the UI thread never joins it.
                drop(handle);
                Ok(operation)
            }
            Err(error) => {
                let mut state = lock_state(&self.shared);
                if let Some(entry) = state.workers.remove(&operation) {
                    entry.cancel.store(true, Ordering::Release);
                }
                if state.latest.get(&tab) == Some(&operation) {
                    state.latest.remove(&tab);
                }
                state.counters.started = state.counters.started.saturating_sub(1);
                state.counters.stale_rejected += 1;
                Err(StartError::Io {
                    path,
                    kind: error.kind(),
                    message: error.to_string(),
                })
            }
        }
    }

    /// Cancel one operation and detach its worker. Returns whether an active
    /// worker was signalled or a ready result was removed. A later completion from that worker
    /// is rejected.
    pub fn cancel(&self, operation: OperationId) -> bool {
        let mut state = lock_state(&self.shared);
        let tab = state
            .workers
            .get(&operation)
            .map(|entry| entry.tab)
            .or_else(|| {
                state
                    .handoff
                    .iter()
                    .find(|completion| completion.operation == operation)
                    .map(|completion| completion.tab)
            })
            .or_else(|| {
                state
                    .latest
                    .iter()
                    .find_map(|(tab, latest)| (*latest == operation).then_some(*tab))
            });
        let mut changed = cancel_operation_in_state(&mut state, operation);
        if let Some(tab) = tab {
            if state.latest.get(&tab) == Some(&operation) {
                state.latest.remove(&tab);
                changed = true;
            }
        }
        if changed {
            state.counters.cancelled += 1;
        }
        changed
    }

    /// Close `tab`: reject future starts, cancel its active worker, and drop
    /// any ready result that has not been presented. Returns the number of
    /// queued results removed or workers signalled. Idempotent.
    pub fn close_tab(&self, tab: TabId) -> usize {
        let mut state = lock_state(&self.shared);
        state.closed.insert(tab);
        let mut removed = 0usize;
        if let Some(operation) = state.latest.remove(&tab) {
            if cancel_operation_in_state(&mut state, operation) {
                removed += 1;
            }
        }
        let remaining: Vec<OperationId> = state
            .workers
            .iter()
            .filter(|(_, entry)| entry.tab == tab)
            .map(|(operation, _)| *operation)
            .collect();
        for operation in remaining {
            if cancel_operation_in_state(&mut state, operation) {
                removed += 1;
            }
        }
        let before = state.handoff.len();
        state.handoff.retain(|completion| completion.tab != tab);
        removed += before - state.handoff.len();
        if removed > 0 {
            state.counters.cancelled += removed as u64;
        }
        removed
    }

    /// Allow `tab` to start opens again after [`Self::close_tab`]. Returns
    /// whether the tab had been marked closed.
    pub fn reopen_tab(&self, tab: TabId) -> bool {
        let mut state = lock_state(&self.shared);
        state.closed.remove(&tab)
    }

    pub fn is_closed(&self, tab: TabId) -> bool {
        let state = lock_state(&self.shared);
        state.closed.contains(&tab)
    }

    /// Pop one progress event, if one is buffered. Callers should ignore
    /// events whose tab/operation is no longer current.
    pub fn try_progress(&self) -> Option<OpenProgress> {
        let receiver = self
            .progress_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        receiver.try_recv().ok()
    }

    /// Drain every currently buffered progress event. The result length is
    /// bounded by the configured `progress_capacity`.
    pub fn drain_progress(&self) -> Vec<OpenProgress> {
        let receiver = self
            .progress_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut events = Vec::new();
        while let Ok(progress) = receiver.try_recv() {
            events.push(progress);
        }
        events
    }

    /// Present the next ready final result from the bounded handoff queue.
    ///
    /// Results for a closed tab or a no-longer-current operation are rejected
    /// (counted in `stale_rejected`) instead of being returned. A returned
    /// `Ok(OpenedFile)` is ready to install in the tab identified by
    /// `completion.tab`; an `Err(OpenFailure)` is the error for that operation
    /// and leaves whatever buffer is already in the tab untouched.
    pub fn try_complete(&self) -> Option<OpenCompletion> {
        let mut state = lock_state(&self.shared);
        loop {
            let completion = state.handoff.pop_front()?;
            if state.closed.contains(&completion.tab)
                || state.latest.get(&completion.tab) != Some(&completion.operation)
            {
                state.counters.stale_rejected += 1;
                continue;
            }
            state.latest.remove(&completion.tab);
            match completion.result {
                Ok(_) => state.counters.delivered_ok += 1,
                Err(_) => state.counters.delivered_failed += 1,
            }
            return Some(completion);
        }
    }
}

impl Drop for AsyncOpenService {
    fn drop(&mut self) {
        let mut state = lock_state(&self.shared);
        let operations: Vec<OperationId> = state.workers.keys().copied().collect();
        for operation in operations {
            cancel_operation_in_state(&mut state, operation);
        }
        state.latest.clear();
        state.handoff.clear();
    }
}

/// Map a codec encoding to the legacy `FileFormat` stored in `FileState`.
/// This is the only implementation: the application's synchronous open
/// (`rustpad_app::encoding::legacy_format_for`) delegates here, so async and
/// synchronous opens always agree on save/encoding semantics.
pub fn legacy_format_for(encoding: CodecEncoding, text: &str) -> LegacyFileFormat {
    let legacy = match encoding {
        CodecEncoding::Utf8Bom => LegacyEncoding::Utf8Bom,
        CodecEncoding::Utf16LeBom => LegacyEncoding::Utf16LeBom,
        CodecEncoding::Utf16BeBom => LegacyEncoding::Utf16BeBom,
        CodecEncoding::Utf8
        | CodecEncoding::Utf16Le
        | CodecEncoding::Utf16Be
        | CodecEncoding::Windows1254
        | CodecEncoding::Windows1252
        | CodecEncoding::Iso8859_9
        | CodecEncoding::Iso8859_1 => LegacyEncoding::Utf8,
    };
    LegacyFileFormat {
        encoding: legacy,
        line_ending: LegacyLineEnding::detect(text),
    }
}

fn identity_of(metadata: &fs::Metadata) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

/// Open a path read-only with `O_NONBLOCK`, then inspect the opened
/// descriptor. If the pathname was swapped for a FIFO or device between any
/// earlier check and this open, the non-blocking open still returns promptly
/// and the descriptor metadata rejects non-regular files without reading.
fn open_regular_descriptor(path: &Path) -> Result<(fs::File, fs::Metadata), OpenFailure> {
    let file = open_nonblocking(path).map_err(|error| OpenFailure::io(path, &error))?;
    let metadata = file
        .metadata()
        .map_err(|error| OpenFailure::io(path, &error))?;
    if !metadata.is_file() {
        return Err(OpenFailure::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    Ok((file, metadata))
}

fn open_nonblocking(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        const O_NONBLOCK: i32 = 0x0004;
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        )))]
        const O_NONBLOCK: i32 = 0;

        options.custom_flags(O_NONBLOCK);
    }
    options.open(path)
}

fn send_progress(
    progress: &SyncSender<OpenProgress>,
    tab: TabId,
    operation: OperationId,
    phase: OpenPhase,
    bytes_read: u64,
    total_bytes: Option<u64>,
) {
    // Bounded and non-blocking: if the UI is behind, drop this intermediate
    // update rather than blocking the worker. The final completion is carried
    // separately through the handoff queue.
    let _ = progress.try_send(OpenProgress {
        tab,
        operation,
        phase,
        bytes_read,
        total_bytes,
    });
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    shared: Arc<Shared>,
    tab: TabId,
    operation: OperationId,
    path: PathBuf,
    encoding: Option<CodecEncoding>,
    limits: AsyncOpenLimits,
    cancel: Arc<AtomicBool>,
    progress: SyncSender<OpenProgress>,
) {
    let outcome = read_and_decode(&path, encoding, limits, tab, operation, &cancel, &progress);
    let mut state = lock_state(&shared);
    let registered = state.workers.remove(&operation).is_some();
    let latest = state.latest.get(&tab) == Some(&operation);
    let active =
        registered && latest && !cancel.load(Ordering::Acquire) && !state.closed.contains(&tab);
    let outcome = match outcome {
        Some(outcome) if active => outcome,
        outcome => {
            if latest {
                state.latest.remove(&tab);
            }
            if outcome.is_some() {
                state.counters.stale_rejected += 1;
            }
            return;
        }
    };
    if state.handoff.len() >= limits.handoff_capacity {
        // Unreachable under the combined worker+handoff bound, but never
        // exceed the handoff budget even if invariants are violated.
        if state.latest.get(&tab) == Some(&operation) {
            state.latest.remove(&tab);
        }
        state.counters.stale_rejected += 1;
        return;
    }
    state.handoff.push_back(OpenCompletion {
        tab,
        operation,
        result: outcome,
    });
    state.counters.completed += 1;
}

fn read_and_decode(
    path: &Path,
    encoding: Option<CodecEncoding>,
    limits: AsyncOpenLimits,
    tab: TabId,
    operation: OperationId,
    cancel: &AtomicBool,
    progress: &SyncSender<OpenProgress>,
) -> Option<Result<OpenedFile, OpenFailure>> {
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let (mut file, metadata) = match open_regular_descriptor(path) {
        Ok(opened) => opened,
        Err(failure) => return Some(Err(failure)),
    };
    let total_bytes = Some(metadata.len());
    send_progress(progress, tab, operation, OpenPhase::Reading, 0, total_bytes);
    if metadata.len() > limits.large_view_bytes {
        return Some(Err(OpenFailure::RequiresLargeViewer {
            path: path.to_path_buf(),
            threshold_bytes: limits.large_view_bytes,
            observed_bytes: metadata.len(),
        }));
    }
    if metadata.len() > limits.max_file_bytes {
        return Some(Err(OpenFailure::TooLarge {
            path: path.to_path_buf(),
            limit_bytes: limits.max_file_bytes,
            observed_bytes: metadata.len(),
        }));
    }
    let identity = identity_of(&metadata);
    let initial_capacity = metadata
        .len()
        .min(limits.max_file_bytes)
        .min(limits.large_view_bytes)
        .min(1024 * 1024) as usize;
    let mut bytes = Vec::with_capacity(initial_capacity);
    let mut buffer = vec![0u8; limits.chunk_bytes];
    let mut last_progress = 0u64;

    loop {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                let new_len = bytes.len() as u64 + read as u64;
                // Check the viewer routing threshold before the ordinary
                // async limit: a file that grew past the viewer threshold
                // while it was being read must open in the bounded viewer
                // instead of failing as TooLarge.
                if new_len > limits.large_view_bytes {
                    return Some(Err(OpenFailure::RequiresLargeViewer {
                        path: path.to_path_buf(),
                        threshold_bytes: limits.large_view_bytes,
                        observed_bytes: new_len,
                    }));
                }
                if new_len > limits.max_file_bytes {
                    return Some(Err(OpenFailure::TooLarge {
                        path: path.to_path_buf(),
                        limit_bytes: limits.max_file_bytes,
                        observed_bytes: new_len,
                    }));
                }
                bytes.extend_from_slice(&buffer[..read]);
                let bytes_read = bytes.len() as u64;
                if bytes_read - last_progress >= limits.progress_step_bytes {
                    send_progress(
                        progress,
                        tab,
                        operation,
                        OpenPhase::Reading,
                        bytes_read,
                        total_bytes,
                    );
                    last_progress = bytes_read;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Some(Err(OpenFailure::io(path, &error))),
        }
    }

    let bytes_read = bytes.len() as u64;
    if last_progress != bytes_read {
        send_progress(
            progress,
            tab,
            operation,
            OpenPhase::Reading,
            bytes_read,
            total_bytes,
        );
    }
    send_progress(
        progress,
        tab,
        operation,
        OpenPhase::Decoding,
        bytes_read,
        total_bytes,
    );
    if cancel.load(Ordering::Acquire) {
        return None;
    }

    let decoded = match encoding {
        Some(explicit) => DecodedText::decode_explicit(&bytes, explicit),
        None => DecodedText::from_bytes(&bytes),
    };
    let decoded = match decoded {
        Ok(decoded) => decoded,
        Err(error) => return Some(Err(OpenFailure::Decode(error))),
    };
    if cancel.load(Ordering::Acquire) {
        return None;
    }

    let format = decoded.format;
    let line_endings = decoded.line_endings;
    let text = decoded.text;
    if let Err(error) = check_editable_text(&text) {
        return Some(Err(OpenFailure::Decode(error)));
    }
    let legacy_format = legacy_format_for(format.encoding, &text);
    let mut state = FileState::untitled();
    state.adopt_saved(Some(path), &text, legacy_format);
    // A size change during the read means the metadata does not describe
    // the bytes; drop the mtime so the baseline cannot match by accident.
    let modified = (metadata.len() == bytes.len() as u64)
        .then(|| metadata.modified().ok())
        .flatten();
    let version = FileVersion::of_loaded_bytes(&bytes, modified, identity);
    Some(Ok(OpenedFile {
        path: path.to_path_buf(),
        state,
        text,
        encoding: format.encoding,
        format,
        line_endings,
        identity,
        bytes,
        version,
        read_only: metadata.permissions().readonly(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t080-{tag}-{}-{}",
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

    fn wait_completion(service: &AsyncOpenService, timeout: Duration) -> Option<OpenCompletion> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(completion) = service.try_complete() {
                return Some(completion);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while !condition() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
        true
    }

    #[test]
    fn t080_async_open_matches_normal_decode_format_and_identity() {
        let scratch = Scratch::new("match");
        let limits = AsyncOpenLimits {
            chunk_bytes: 128,
            progress_step_bytes: 128,
            progress_capacity: 1024,
            ..AsyncOpenLimits::default()
        };
        let service = AsyncOpenService::new(limits);

        let cases = [
            (
                "utf8_bom_crlf.txt",
                CodecEncoding::Utf8Bom
                    .encode_checked("alpha\r\nbeta")
                    .unwrap(),
                None,
                CodecEncoding::Utf8Bom,
                "alpha\r\nbeta",
                codec::LineEnding::CrLf,
            ),
            (
                "utf16le_bom.txt",
                CodecEncoding::Utf16LeBom
                    .encode_checked("İzmir\r\nson")
                    .unwrap(),
                None,
                CodecEncoding::Utf16LeBom,
                "İzmir\r\nson",
                codec::LineEnding::CrLf,
            ),
            (
                "utf8_no_final.txt",
                b"one\ntwo".to_vec(),
                None,
                CodecEncoding::Utf8,
                "one\ntwo",
                codec::LineEnding::Lf,
            ),
            (
                "empty.txt",
                Vec::new(),
                None,
                CodecEncoding::Utf8,
                "",
                codec::LineEnding::Lf,
            ),
            (
                "explicit_windows_1254.txt",
                CodecEncoding::Windows1254
                    .encode_checked("Türkçe İzmir\r\nson")
                    .unwrap(),
                Some(CodecEncoding::Windows1254),
                CodecEncoding::Windows1254,
                "Türkçe İzmir\r\nson",
                codec::LineEnding::CrLf,
            ),
        ];

        for (index, (name, bytes, explicit, encoding, text, ending)) in
            cases.into_iter().enumerate()
        {
            let tab = TabId(index as u64 + 1);
            let path = scratch.path(name);
            fs::write(&path, &bytes).unwrap();
            let operation = service.open(tab, &path, explicit).unwrap();
            let completion = wait_completion(&service, Duration::from_secs(3))
                .unwrap_or_else(|| panic!("{name}: completion timed out"));
            assert_eq!(completion.tab, tab);
            assert_eq!(completion.operation, operation);
            let opened = completion.result.unwrap_or_else(|e| panic!("{name}: {e}"));

            assert_eq!(opened.path, path);
            assert_eq!(opened.text, text, "{name}");
            assert_eq!(opened.bytes, bytes, "{name}");
            assert_eq!(opened.encoding, encoding, "{name}");
            assert_eq!(opened.format.encoding, encoding, "{name}");
            assert_eq!(opened.format.line_ending, ending, "{name}");
            assert_eq!(opened.state.path(), Some(path.as_path()), "{name}");
            assert_eq!(opened.state.saved_text(), text, "{name}");
            assert!(!opened.state.is_dirty(&opened.text), "{name}");
            assert_eq!(
                opened.state.format(),
                legacy_format_for(encoding, text),
                "{name}"
            );
            assert_eq!(
                opened.format.encoding.encode_checked(&opened.text).unwrap(),
                bytes,
                "{name}: decoded text must re-encode to the exact bytes"
            );

            if explicit.is_none() {
                // Every auto-detected case must match the synchronous open
                // path exactly: text, legacy FileState and line ending.
                let (sync_state, sync_text) =
                    FileState::open(&crate::files::LocalFiles, &path).unwrap();
                assert_eq!(opened.text, sync_text, "{name}");
                assert_eq!(opened.state, sync_state, "{name}");
                let loaded = crate::LoadedText::from_bytes(&bytes).unwrap();
                let loaded_ending = match loaded.format.line_ending {
                    LegacyLineEnding::Lf => codec::LineEnding::Lf,
                    LegacyLineEnding::CrLf => codec::LineEnding::CrLf,
                    LegacyLineEnding::Cr => codec::LineEnding::Cr,
                    LegacyLineEnding::Mixed => codec::LineEnding::Mixed,
                };
                assert_eq!(opened.format.line_ending, loaded_ending, "{name}");
            }

            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let metadata = fs::metadata(&path).unwrap();
                assert_eq!(
                    opened.identity,
                    Some(FileIdentity {
                        device: metadata.dev(),
                        inode: metadata.ino(),
                    }),
                    "{name}"
                );
            }

            let progress = service.drain_progress();
            assert!(
                progress.iter().any(|event| event.operation == operation
                    && event.tab == tab
                    && event.phase == OpenPhase::Reading),
                "{name}: missing reading progress"
            );
            assert!(
                progress.iter().any(|event| event.operation == operation
                    && event.phase == OpenPhase::Decoding
                    && event.bytes_read == bytes.len() as u64
                    && event.total_bytes == Some(bytes.len() as u64)),
                "{name}: missing decoding progress: {progress:?}"
            );
        }
        assert_eq!(service.try_complete(), None);
    }

    /// Regression (T091 fix-02): the worker supplies the watcher baseline so
    /// installing a result never re-reads or re-hashes the file on the UI
    /// thread. The baseline must equal the watcher's own capture of the
    /// unchanged file and still detect a later external write.
    #[test]
    fn t091_worker_version_is_a_quiet_watcher_baseline_and_detects_changes() {
        let scratch = Scratch::new("version");
        let path = scratch.path("watched.txt");
        fs::write(&path, "first line\r\nsecond").unwrap();
        let service = AsyncOpenService::new(AsyncOpenLimits {
            chunk_bytes: 4,
            progress_step_bytes: 4,
            ..AsyncOpenLimits::default()
        });
        service.open(TabId(1), &path, None).unwrap();
        let opened = wait_completion(&service, Duration::from_secs(3))
            .unwrap()
            .result
            .unwrap();
        assert_eq!(opened.version.len, opened.bytes.len() as u64);
        assert!(opened.version.modified.is_some());
        assert_eq!(opened.version.identity, opened.identity);
        assert!(!opened.read_only);

        let watcher = crate::watch::FileWatcher::with_loaded_version(&path, opened.version.clone());
        assert_eq!(watcher.poll(), None, "unchanged file must be quiet");
        // Same digest as the watcher's own baseline for the same bytes.
        assert!(watcher.rebase_to_bytes(&opened.bytes));

        let watcher = crate::watch::FileWatcher::with_loaded_version(&path, opened.version);
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&path, "external change\n").unwrap();
        assert!(watcher.poll().is_some(), "external write must be reported");
    }

    #[test]
    fn t080_codec_and_legacy_line_endings_agree_for_every_style() {
        let scratch = Scratch::new("eol-bridge");
        let service = AsyncOpenService::new(AsyncOpenLimits {
            chunk_bytes: 7,
            progress_step_bytes: 7,
            ..AsyncOpenLimits::default()
        });
        let cases = [
            (
                "lf.txt",
                "one\ntwo\n",
                codec::LineEnding::Lf,
                LegacyLineEnding::Lf,
            ),
            (
                "crlf.txt",
                "one\r\ntwo\r\n",
                codec::LineEnding::CrLf,
                LegacyLineEnding::CrLf,
            ),
            (
                "cr.txt",
                "one\rtwo\r",
                codec::LineEnding::Cr,
                LegacyLineEnding::Cr,
            ),
            (
                "mixed.txt",
                "a\nb\r\nc",
                codec::LineEnding::Mixed,
                LegacyLineEnding::Mixed,
            ),
        ];

        for (index, (name, text, codec_ending, legacy_ending)) in cases.into_iter().enumerate() {
            let path = scratch.path(name);
            fs::write(&path, text).unwrap();
            let tab = TabId(100 + index as u64);
            let operation = service.open(tab, &path, None).unwrap();
            let completion = wait_completion(&service, Duration::from_secs(3))
                .unwrap_or_else(|| panic!("{name}: completion timed out"));
            assert_eq!(completion.tab, tab);
            assert_eq!(completion.operation, operation);
            let opened = completion
                .result
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(opened.text, text, "{name}");
            assert_eq!(opened.format.line_ending, codec_ending, "{name}");
            assert_eq!(opened.state.format().line_ending, legacy_ending, "{name}");
        }
    }

    #[test]
    fn t080_open_two_files_close_first_before_completion_cannot_populate_other_tab() {
        let scratch = Scratch::new("two-files");
        let first = scratch.path("first.txt");
        let mut first_bytes = vec![b'a'; 384 * 1024];
        first_bytes.push(b'\n');
        fs::write(&first, &first_bytes).unwrap();
        let second = scratch.path("second.txt");
        fs::write(&second, "second\r\n").unwrap();

        let service = AsyncOpenService::new(AsyncOpenLimits {
            chunk_bytes: 128,
            progress_step_bytes: 128,
            progress_capacity: 8192,
            ..AsyncOpenLimits::default()
        });
        let first_tab = TabId(1);
        let second_tab = TabId(2);
        let first_operation = service.open(first_tab, &first, None).unwrap();
        let second_operation = service.open(second_tab, &second, None).unwrap();

        // Wait until the first worker has actually started, then close its tab
        // without having presented its result.
        assert!(
            wait_until(
                || {
                    if let Some(progress) = service.try_progress() {
                        if progress.tab == first_tab && progress.operation == first_operation {
                            return true;
                        }
                    }
                    false
                },
                Duration::from_secs(3),
            ),
            "first open worker did not report progress"
        );
        assert_eq!(service.close_tab(first_tab), 1);
        assert!(service.is_closed(first_tab));

        let completion =
            wait_completion(&service, Duration::from_secs(5)).expect("second tab completion");
        assert_eq!(completion.tab, second_tab);
        assert_eq!(completion.operation, second_operation);
        let document = completion.result.expect("second file decodes");
        assert_eq!(document.text, "second\r\n");

        // The closed tab's result must never be delivered, even if its worker
        // finished after the close.
        assert_eq!(service.try_complete(), None);
        thread::sleep(Duration::from_millis(40));
        assert_eq!(service.try_complete(), None);
        assert!(wait_until(
            || service.stats().workers == 0 && service.stats().ready_results == 0,
            Duration::from_secs(3),
        ));

        // A closed tab refuses new starts; reopening makes retry possible.
        assert_eq!(
            service.open(first_tab, &second, None),
            Err(StartError::TargetClosed(first_tab))
        );
        assert!(service.reopen_tab(first_tab));
        let retry = service.open(first_tab, &second, None).unwrap();
        assert_ne!(retry, first_operation);
        let completion = wait_completion(&service, Duration::from_secs(3)).unwrap();
        assert_eq!(completion.tab, first_tab);
        assert_eq!(completion.operation, retry);
        assert_eq!(completion.result.unwrap().text, "second\r\n");
    }

    #[test]
    fn t080_replacing_operation_on_same_tab_rejects_stale_result() {
        let scratch = Scratch::new("stale-same-tab");
        let slow = scratch.path("slow.txt");
        let mut slow_bytes = vec![b'b'; 256 * 1024];
        slow_bytes.push(b'\n');
        fs::write(&slow, &slow_bytes).unwrap();
        let fast = scratch.path("fast.txt");
        fs::write(&fast, "fresh\n").unwrap();

        let service = AsyncOpenService::new(AsyncOpenLimits {
            chunk_bytes: 64,
            progress_step_bytes: 64,
            progress_capacity: 256,
            ..AsyncOpenLimits::default()
        });
        let tab = TabId(7);
        let stale_operation = service.open(tab, &slow, None).unwrap();
        let current_operation = service.open(tab, &fast, None).unwrap();
        assert_ne!(stale_operation, current_operation);

        let completion = wait_completion(&service, Duration::from_secs(3)).unwrap();
        assert_eq!(completion.tab, tab);
        assert_eq!(completion.operation, current_operation);
        assert_eq!(completion.result.unwrap().text, "fresh\n");

        thread::sleep(Duration::from_millis(30));
        assert_eq!(service.try_complete(), None);
        let stats = service.stats();
        assert!(stats.counters.cancelled >= 1);
        assert_eq!(stats.workers, 0);
        assert_eq!(stats.ready_results, 0);
    }

    #[test]
    fn t080_failed_open_reports_errors_and_leaves_existing_buffer_intact() {
        let scratch = Scratch::new("failures");
        let service = AsyncOpenService::new(AsyncOpenLimits {
            max_file_bytes: 128,
            chunk_bytes: 8,
            progress_step_bytes: 8,
            progress_capacity: 128,
            ..AsyncOpenLimits::default()
        });
        let tab = TabId(10);

        // Simulate an existing editor buffer and only apply Ok results.
        let mut existing_buffer = String::from("existing buffer\r\n");
        let existing_state_format = legacy_format_for(CodecEncoding::Utf8, &existing_buffer);

        let invalid = scratch.path("invalid.txt");
        fs::write(&invalid, b"ok\xFFno").unwrap();
        let missing = scratch.path("missing.txt");
        let directory = scratch.path("directory");
        fs::create_dir_all(&directory).unwrap();
        let too_large = scratch.path("too_large.txt");
        fs::write(&too_large, vec![b'x'; 256]).unwrap();
        let bad_utf16 = scratch.path("bad_utf16.txt");
        fs::write(&bad_utf16, [0xFF, 0xFE, 0x41]).unwrap();

        type RejectedOpen = (PathBuf, Option<CodecEncoding>, fn(&OpenFailure) -> bool);
        let checks: [RejectedOpen; 5] = [
            (invalid.clone(), None, |failure| {
                matches!(
                    failure,
                    OpenFailure::Decode(CodecError::InvalidEncoding {
                        encoding: CodecEncoding::Utf8,
                        byte_offset: 2,
                    })
                )
            }),
            (bad_utf16.clone(), None, |failure| {
                matches!(
                    failure,
                    OpenFailure::Decode(CodecError::InvalidEncoding {
                        encoding: CodecEncoding::Utf16LeBom,
                        byte_offset: 2,
                    })
                )
            }),
            (missing.clone(), None, |failure| {
                matches!(
                    failure,
                    OpenFailure::Io {
                        kind: io::ErrorKind::NotFound,
                        ..
                    }
                )
            }),
            (directory.clone(), None, |failure| {
                matches!(failure, OpenFailure::NotRegularFile { .. })
            }),
            (too_large.clone(), None, |failure| {
                matches!(
                    failure,
                    OpenFailure::TooLarge {
                        limit_bytes: 128,
                        observed_bytes,
                        ..
                    } if *observed_bytes > 128
                )
            }),
        ];

        for (index, (path, encoding, check)) in checks.into_iter().enumerate() {
            let operation = service.open(tab, &path, encoding).unwrap();
            let completion = wait_completion(&service, Duration::from_secs(3))
                .unwrap_or_else(|| panic!("case {index}: completion timed out"));
            assert_eq!(completion.tab, tab);
            assert_eq!(completion.operation, operation);
            let failure = completion.result.expect_err("operation must fail");
            assert!(check(&failure), "case {index}: unexpected {failure:?}");
            assert_eq!(
                existing_buffer, "existing buffer\r\n",
                "case {index}: failure changed the existing buffer"
            );
            assert_eq!(
                legacy_format_for(CodecEncoding::Utf8, &existing_buffer),
                existing_state_format
            );
            assert_eq!(service.try_complete(), None);
        }

        // Retry with a valid file after failures succeeds and is the only
        // result applied to the simulated buffer.
        let good = scratch.path("good.txt");
        fs::write(&good, "after failures\r\n").unwrap();
        let operation = service.open(tab, &good, None).unwrap();
        let completion = wait_completion(&service, Duration::from_secs(3)).unwrap();
        assert_eq!(completion.operation, operation);
        let document = completion.result.expect("valid file opens");
        existing_buffer = document.text;
        assert_eq!(existing_buffer, "after failures\r\n");
        let stats = service.stats();
        assert_eq!(stats.counters.started, 6);
        assert_eq!(stats.counters.delivered_failed, 5);
        assert_eq!(stats.counters.delivered_ok, 1);
    }

    /// Regression (T091 fix-21): the asynchronous ordinary open worker checks
    /// decoded text for U+0000 (not raw bytes, so UTF-16 zero bytes are fine)
    /// and returns a decoder failure instead of producing an empty/truncated
    /// editable document.
    #[test]
    fn t091_async_open_rejects_decoded_nul_and_allows_utf16_zero_bytes() {
        let scratch = Scratch::new("decoded-nul");
        let service = AsyncOpenService::new(AsyncOpenLimits {
            max_file_bytes: 4096,
            chunk_bytes: 4,
            progress_step_bytes: 4,
            ..AsyncOpenLimits::default()
        });

        let nul = scratch.path("nul.txt");
        fs::write(&nul, b"head\0tail\n").unwrap();
        let operation = service.open(TabId(1), &nul, None).unwrap();
        let completion = wait_completion(&service, Duration::from_secs(3))
            .expect("NUL open must complete as a failure");
        assert_eq!(completion.operation, operation);
        match completion.result {
            Err(OpenFailure::Decode(CodecError::NulCharacter { byte_offset: 4 })) => {}
            other => panic!("expected a NUL decode failure, got {other:?}"),
        }

        let utf16 = scratch.path("utf16.txt");
        let bytes = CodecEncoding::Utf16LeBom
            .encode_checked("head tail\n")
            .unwrap();
        assert!(bytes.contains(&0u8));
        fs::write(&utf16, bytes).unwrap();
        let operation = service.open(TabId(2), &utf16, None).unwrap();
        let completion =
            wait_completion(&service, Duration::from_secs(3)).expect("UTF-16 completion");
        assert_eq!(completion.operation, operation);
        let opened = completion.result.expect("UTF-16 zero bytes decode as text");
        assert_eq!(opened.text, "head tail\n");
        assert_eq!(opened.encoding, CodecEncoding::Utf16LeBom);
    }

    #[cfg(unix)]
    #[test]
    fn t080_worker_rejects_fifo_and_other_non_regular_files_without_blocking() {
        let scratch = Scratch::new("fifo");
        let fifo = scratch.path("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");

        let service = AsyncOpenService::new(AsyncOpenLimits {
            max_file_bytes: 1024,
            chunk_bytes: 16,
            ..AsyncOpenLimits::default()
        });
        let started = Instant::now();
        let operation = service.open(TabId(1), &fifo, None).unwrap();
        let completion = wait_completion(&service, Duration::from_secs(2))
            .expect("FIFO must be rejected promptly, never block");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(completion.operation, operation);
        match completion.result {
            Err(OpenFailure::NotRegularFile { path }) => assert_eq!(path, fifo),
            other => panic!("expected NotRegularFile, got {other:?}"),
        }
    }

    #[test]
    fn t080_work_and_handoff_are_bounded_until_results_are_presented() {
        let scratch = Scratch::new("bounded");
        let first = scratch.path("first.txt");
        fs::write(&first, "first\n").unwrap();
        let second = scratch.path("second.txt");
        fs::write(&second, "second\n").unwrap();

        let service = AsyncOpenService::new(AsyncOpenLimits {
            max_in_flight: 1,
            handoff_capacity: 1,
            progress_capacity: 2,
            chunk_bytes: 1,
            progress_step_bytes: 1,
            ..AsyncOpenLimits::default()
        });
        assert_eq!(service.limits().max_in_flight, 1);
        let first_tab = TabId(1);
        let second_tab = TabId(2);
        let first_operation = service.open(first_tab, &first, None).unwrap();

        // A second start is refused while the first worker/result occupies the
        // sole in-flight slot.
        assert_eq!(
            service.open(second_tab, &second, None),
            Err(StartError::TooManyInFlight { limit: 1 })
        );
        assert!(wait_until(
            || service.stats().ready_results == 1,
            Duration::from_secs(3)
        ));
        let stats = service.stats();
        assert_eq!(stats.workers, 0);
        assert_eq!(stats.ready_results, 1);
        assert_eq!(stats.handoff_capacity, 1);
        assert_eq!(stats.in_flight(), 1);
        // Even after the worker finished, an unpresented result still occupies
        // the budget, so retries/busy limit cannot grow unboundedly.
        assert_eq!(
            service.open(second_tab, &second, None),
            Err(StartError::TooManyInFlight { limit: 1 })
        );

        let presented = service.try_complete().expect("first result");
        assert_eq!(presented.operation, first_operation);
        assert_eq!(presented.result.unwrap().text, "first\n");

        // Freeing the slot allows the next open to start.
        let second_operation = service.open(second_tab, &second, None).unwrap();
        let presented = wait_completion(&service, Duration::from_secs(3)).unwrap();
        assert_eq!(presented.tab, second_tab);
        assert_eq!(presented.operation, second_operation);
        assert_eq!(presented.result.unwrap().text, "second\n");

        let progress = service.drain_progress();
        assert!(
            progress.len() <= 2,
            "progress channel exceeded its bound: {}",
            progress.len()
        );
        let stats = service.stats();
        assert_eq!(stats.workers, 0);
        assert_eq!(stats.ready_results, 0);
        assert_eq!(stats.counters.started, 2);
        assert_eq!(stats.counters.delivered_ok, 2);
    }

    #[test]
    fn t080_cancelled_worker_occupies_capacity_until_it_returns() {
        let scratch = Scratch::new("cancel-capacity");
        let path = scratch.path("worker.txt");
        fs::write(&path, "ready\n").unwrap();
        let service = AsyncOpenService::new(AsyncOpenLimits {
            max_in_flight: 1,
            ..AsyncOpenLimits::default()
        });
        let tab = TabId(1);
        let operation = OperationId(1);
        let cancellation = Arc::new(AtomicBool::new(false));
        // Register a worker that is blocked in a read until the test lets it
        // finish. This makes the cancellation window deterministic.
        {
            let mut state = lock_state(&service.shared);
            state.latest.insert(tab, operation);
            state.workers.insert(
                operation,
                WorkerEntry {
                    tab,
                    cancel: cancellation.clone(),
                },
            );
            service.shared.next_operation.store(1, Ordering::Relaxed);
        }

        assert!(service.cancel(operation));
        assert!(cancellation.load(Ordering::Acquire));
        assert!(!service.cancel(operation));
        assert_eq!(service.stats().workers, 1);
        assert_eq!(
            service.open(TabId(2), &path, None),
            Err(StartError::TooManyInFlight { limit: 1 })
        );

        run_worker(
            service.shared.clone(),
            tab,
            operation,
            path.clone(),
            None,
            service.limits(),
            cancellation,
            service.progress_tx.clone(),
        );
        assert_eq!(service.stats().workers, 0);
        assert!(service.try_complete().is_none());
        let next = service.open(TabId(2), &path, None).unwrap();
        let completion = wait_completion(&service, Duration::from_secs(3)).unwrap();
        assert_eq!(completion.operation, next);
        assert_eq!(completion.result.unwrap().text, "ready\n");
    }

    #[test]
    fn t080_cancel_close_and_drop_detach_workers_and_allow_retry() {
        let scratch = Scratch::new("cancel");
        let slow = scratch.path("slow.txt");
        let mut slow_bytes = vec![b'c'; 256 * 1024];
        slow_bytes.push(b'\n');
        fs::write(&slow, &slow_bytes).unwrap();
        let small = scratch.path("small.txt");
        fs::write(&small, "retry\n").unwrap();

        let service = AsyncOpenService::new(AsyncOpenLimits {
            chunk_bytes: 64,
            progress_step_bytes: 64,
            progress_capacity: 32,
            ..AsyncOpenLimits::default()
        });
        let tab = TabId(20);
        assert_eq!(service.close_tab(tab), 0);
        assert_eq!(
            service.open(tab, &small, None),
            Err(StartError::TargetClosed(tab))
        );
        assert!(service.reopen_tab(tab));
        assert!(!service.reopen_tab(tab));

        let operation = service.open(tab, &slow, None).unwrap();
        assert!(service.cancel(operation));
        assert!(!service.cancel(operation));
        thread::sleep(Duration::from_millis(30));
        assert_eq!(service.try_complete(), None);

        let retry = service.open(tab, &small, None).unwrap();
        let completion = wait_completion(&service, Duration::from_secs(3)).unwrap();
        assert_eq!(completion.tab, tab);
        assert_eq!(completion.operation, retry);
        assert_eq!(completion.result.unwrap().text, "retry\n");

        // Closing a tab with a ready-but-unpresented result drops it.
        let closed_tab = TabId(21);
        let closed_operation = service.open(closed_tab, &small, None).unwrap();
        assert!(wait_until(
            || service.stats().ready_results == 1,
            Duration::from_secs(3)
        ));
        assert_eq!(service.close_tab(closed_tab), 1);
        assert_eq!(service.try_complete(), None);
        assert_eq!(service.close_tab(closed_tab), 0);
        assert!(closed_operation != retry);

        // Dropping the service cancels active workers without joining them.
        let dropping_tab = TabId(22);
        let dropped_operation = service.open(dropping_tab, &slow, None).unwrap();
        drop(service);
        thread::sleep(Duration::from_millis(10));
        assert!(dropped_operation != retry);
    }

    /// Regression (T091 fix-24): a file that crosses the large-file viewer
    /// threshold after an ordinary open started (either before the worker
    /// opened its descriptor or while it was reading) must stop as
    /// `RequiresLargeViewer`, not decode a full buffer and not fail as
    /// `TooLarge` once it also passes `max_file_bytes`.
    #[test]
    fn t091_async_open_reports_large_viewer_required_before_buffer_or_too_large() {
        let scratch = Scratch::new("large-view-route");

        // Metadata already beyond the viewer threshold (and beyond the async
        // limit): the viewer route takes precedence over TooLarge.
        let already_large = scratch.path("already-large.txt");
        fs::write(&already_large, vec![b'a'; 512]).unwrap();
        let service = AsyncOpenService::new(AsyncOpenLimits {
            max_file_bytes: 1024,
            large_view_bytes: 256,
            chunk_bytes: 16,
            ..AsyncOpenLimits::default()
        });
        assert_eq!(service.limits().large_view_bytes, 256);
        let operation = service.open(TabId(1), &already_large, None).unwrap();
        let completion = wait_completion(&service, Duration::from_secs(3)).unwrap();
        assert_eq!(completion.operation, operation);
        match completion.result {
            Err(OpenFailure::RequiresLargeViewer {
                path,
                threshold_bytes,
                observed_bytes,
            }) => {
                assert_eq!(path, already_large);
                assert_eq!(threshold_bytes, 256);
                assert_eq!(observed_bytes, 512);
            }
            other => panic!("expected RequiresLargeViewer, got {other:?}"),
        }

        // The file starts below the viewer threshold but grows past both it
        // and max_file_bytes while the worker is reading.
        let growing = scratch.path("growing.txt");
        fs::write(&growing, vec![b'g'; 128 * 1024]).unwrap();
        let service = AsyncOpenService::new(AsyncOpenLimits {
            max_file_bytes: 512 * 1024,
            large_view_bytes: 256 * 1024,
            chunk_bytes: 1,
            progress_step_bytes: 1024 * 1024,
            ..AsyncOpenLimits::default()
        });
        let operation = service.open(TabId(2), &growing, None).unwrap();
        {
            use std::io::Write;
            let mut file = fs::OpenOptions::new().append(true).open(&growing).unwrap();
            file.write_all(&vec![b'h'; 512 * 1024]).unwrap();
        }
        let completion = wait_completion(&service, Duration::from_secs(10)).unwrap();
        assert_eq!(completion.operation, operation);
        match completion.result {
            Err(OpenFailure::RequiresLargeViewer {
                threshold_bytes,
                observed_bytes,
                ..
            }) => {
                assert_eq!(threshold_bytes, 256 * 1024);
                assert!(
                    observed_bytes > threshold_bytes,
                    "worker must stop only after crossing the viewer threshold"
                );
            }
            other => panic!("expected RequiresLargeViewer for growing file, got {other:?}"),
        }
    }
}
