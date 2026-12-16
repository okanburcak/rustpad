//! Cancellable Find in Files on folder snapshots (T045).
//!
//! This module is the GTK-independent worker behind folder search:
//!
//! * Enumeration and file reads happen on a background thread owned by
//!   [`InFilesService`]. Events are streamed to the caller's callback as
//!   [`SearchEvent`]s; UI callers must forward them to the GTK main thread.
//! * Hits are published in bounded batches (`1..=MAX_BATCH_SIZE`, default
//!   [`DEFAULT_BATCH_SIZE`]). Every batch, progress update, unsupported-file
//!   diagnostic and final result carries its [`RunId`].
//! * Starting a new request cancels the previous one and suppresses all later
//!   events from the superseded run. A cancelled run can still deliver its
//!   final [`SearchEvent::Finished`] with [`SearchError::Cancelled`]. The run
//!   id also lets a results panel reject any event that raced with a new run.
//! * Files the walker (or the read that follows) identifies as binary,
//!   invalid/unsupported encoded, too large or not regular files are reported
//!   as [`UnsupportedFile`] with the path and reason. Other walker skips
//!   (hidden, excluded, mask misses, symlink diagnostics, depth limits) remain
//!   available in [`SearchSummary::skipped`].
//! * Hits are [`SearchHit`] values with the full [`PathBuf`] as their
//!   [`SearchTarget::File`], a half-open UTF-8 byte range in the decoded file
//!   text, one-based line and column coordinates (Unicode scalars, CRLF as one
//!   break) and a bounded single-line preview around the match. Activation can
//!   therefore reopen the exact file and select the exact range without
//!   relying on display labels.
//! * Files are decoded with the storage encoding rules (UTF-8 with optional
//!   BOM, UTF-16 LE/BE with BOM). Search offsets refer to the decoded text, the
//!   same text the storage/editor layer produces when the file is opened.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread;

use rustpad_storage::{Encoding, LoadedText, StorageError};

use crate::regex::CompiledRegex;
use crate::walk::{self, SkipReason, SkippedFile, WalkOptions};
use crate::{Cancellation, SearchError, SearchHit, SearchQuery, SearchScope, SearchTarget};

/// Default number of hits emitted per batch.
pub const DEFAULT_BATCH_SIZE: usize = 128;
/// Maximum number of hits accepted in one streamed batch. Matches the results
/// panel's own batch bound.
pub const MAX_BATCH_SIZE: usize = 512;
/// Longest preview produced for one row, in Unicode scalars (including `…`).
pub const PREVIEW_CHARS: usize = 160;

/// A monotonically increasing identifier for one folder search run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RunId(u64);

impl RunId {
    /// Tag used by the synchronous [`search_folder`] helper.
    pub const LOCAL: Self = Self(0);

    pub fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}", self.0)
    }
}

/// Options for a folder search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InFilesOptions {
    /// Policy passed to the directory walker (masks, exclusions, size bound,
    /// hidden files, symlink handling, probe bytes and depth).
    pub walk: WalkOptions,
    /// Requested batch size. Values outside `1..=MAX_BATCH_SIZE` are clamped
    /// when a scan starts, so a producer can never exceed the panel bound.
    pub batch_size: usize,
}

impl Default for InFilesOptions {
    fn default() -> Self {
        Self {
            walk: WalkOptions::default(),
            batch_size: DEFAULT_BATCH_SIZE,
        }
    }
}

impl InFilesOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn effective_batch_size(&self) -> usize {
        self.batch_size.clamp(1, MAX_BATCH_SIZE)
    }

    pub fn with_walk_options(mut self, walk: WalkOptions) -> Self {
        self.walk = walk;
        self
    }

    pub fn with_batch_size(mut self, batch_size: usize) -> Self {
        self.batch_size = batch_size.clamp(1, MAX_BATCH_SIZE);
        self
    }

    pub fn with_file_masks<I, S>(mut self, masks: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.walk = self.walk.with_file_masks(masks);
        self
    }

    pub fn with_exclusions<I, S>(mut self, exclusions: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.walk = self.walk.with_exclusions(exclusions);
        self
    }

    pub fn with_include_hidden(mut self, include_hidden: bool) -> Self {
        self.walk = self.walk.with_include_hidden(include_hidden);
        self
    }

    pub fn with_follow_symlinks(mut self, follow_symlinks: bool) -> Self {
        self.walk = self.walk.with_follow_symlinks(follow_symlinks);
        self
    }

    pub fn with_max_file_size(mut self, max_file_size: Option<u64>) -> Self {
        self.walk = self.walk.with_max_file_size(max_file_size);
        self
    }

    pub fn with_binary_probe_bytes(mut self, bytes: usize) -> Self {
        self.walk = self.walk.with_binary_probe_bytes(bytes);
        self
    }

    pub fn with_max_depth(mut self, max_depth: Option<usize>) -> Self {
        self.walk = self.walk.with_max_depth(max_depth);
        self
    }
}

/// One folder-search request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InFilesRequest {
    /// Folder (or file) root handed to the walker.
    pub folder: PathBuf,
    pub query: SearchQuery,
    pub options: InFilesOptions,
}

impl InFilesRequest {
    pub fn new(folder: impl Into<PathBuf>, query: SearchQuery) -> Self {
        Self {
            folder: folder.into(),
            query,
            options: InFilesOptions::default(),
        }
    }

    pub fn with_options(mut self, options: InFilesOptions) -> Self {
        self.options = options;
        self
    }

    pub fn with_walk_options(mut self, walk: WalkOptions) -> Self {
        self.options.walk = walk;
        self
    }

    /// Build a folder request from a dialog [`SearchScope`]. Non-folder scopes
    /// are rejected with [`SearchError::InvalidScope`].
    pub fn from_scope(scope: &SearchScope, query: SearchQuery) -> Result<Self, SearchError> {
        match scope {
            SearchScope::Folder(folder) => Ok(Self::new(folder.clone(), query)),
            _ => Err(SearchError::InvalidScope),
        }
    }
}

/// Alias for callers that name the request after the operation.
pub type SearchRequest = InFilesRequest;

/// Why a file cannot be searched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnsupportedReason {
    Binary,
    UnsupportedEncoding {
        encoding: Encoding,
        byte_offset: usize,
    },
    TooLarge {
        size: u64,
        limit: u64,
    },
    NotRegularFile,
}

impl fmt::Display for UnsupportedReason {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Binary => out.write_str("binary data"),
            Self::UnsupportedEncoding {
                encoding,
                byte_offset,
            } => write!(out, "unsupported {encoding:?} text at byte {byte_offset}"),
            Self::TooLarge { size, limit } => {
                write!(out, "too large ({size} bytes, limit {limit})")
            }
            Self::NotRegularFile => out.write_str("not a regular file"),
        }
    }
}

/// A file that could not be searched because of its content or type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsupportedFile {
    pub path: PathBuf,
    pub reason: UnsupportedReason,
}

impl fmt::Display for UnsupportedFile {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}: {}", self.path.display(), self.reason)
    }
}

/// An I/O problem that omitted a path without aborting the search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchIoError {
    pub path: PathBuf,
    pub message: String,
}

impl fmt::Display for SearchIoError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}: {}", self.path.display(), self.message)
    }
}

impl std::error::Error for SearchIoError {}

/// Which stage a progress update belongs to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchPhase {
    /// Enumerating roots. The file total is not known yet.
    #[default]
    Walking,
    /// Searching the enumerated candidate files.
    Searching,
}

/// Progress of one folder search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchProgress {
    pub phase: SearchPhase,
    /// Candidate files finished (searched, unsupported or failed to read).
    pub searched: usize,
    /// Total candidate files once enumeration has completed.
    pub total: Option<usize>,
    /// Hits found so far.
    pub matches: usize,
    /// Files containing at least one hit.
    pub files_with_matches: usize,
    /// Unsupported files reported so far.
    pub unsupported: usize,
}

impl Default for SearchProgress {
    fn default() -> Self {
        Self {
            phase: SearchPhase::Walking,
            searched: 0,
            total: None,
            matches: 0,
            files_with_matches: 0,
            unsupported: 0,
        }
    }
}

impl SearchProgress {
    /// Progress fraction, or `None` while walking or if the total is unknown.
    pub fn fraction(&self) -> Option<f64> {
        match self.total {
            Some(0) => Some(1.0),
            Some(total) => Some((self.searched as f64 / total as f64).clamp(0.0, 1.0)),
            None => None,
        }
    }
}

/// Alias matching the results panel terminology.
pub type Progress = SearchProgress;

/// Final accounting of a completed folder search.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchSummary {
    /// Candidate files processed (including files that turned out to be
    /// unsupported or unreadable when reopened).
    pub files_scanned: usize,
    /// Files that produced at least one hit.
    pub files_matched: usize,
    /// Total hits emitted.
    pub matches: usize,
    /// Unsupported files in discovery order (walker diagnostics first, then
    /// files that changed while being re-read).
    pub unsupported: Vec<UnsupportedFile>,
    /// All walker skip diagnostics, including hidden/excluded/mask misses.
    pub skipped: Vec<SkippedFile>,
    /// I/O errors from the walker and from reading reopened candidates.
    pub errors: Vec<SearchIoError>,
    /// Duplicate paths removed by the walker.
    pub duplicates_removed: usize,
}

/// An event streamed by a folder search. Every event is tagged with its run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchEvent {
    Progress {
        run: RunId,
        progress: SearchProgress,
    },
    /// A bounded batch of hits (`hits.len() <= MAX_BATCH_SIZE`).
    Batch { run: RunId, hits: Vec<SearchHit> },
    /// One binary/unsupported/too-large/non-regular file.
    Unsupported { run: RunId, file: UnsupportedFile },
    /// One non-fatal I/O problem.
    IoError { run: RunId, error: SearchIoError },
    /// The run ended. Superseded runs do not deliver this event.
    Finished {
        run: RunId,
        result: Result<SearchSummary, SearchError>,
    },
}

impl SearchEvent {
    pub fn run(&self) -> RunId {
        match self {
            Self::Progress { run, .. }
            | Self::Batch { run, .. }
            | Self::Unsupported { run, .. }
            | Self::IoError { run, .. }
            | Self::Finished { run, .. } => *run,
        }
    }
}

/// Cancellation token and identifier for a started background search.
#[derive(Clone)]
pub struct RunHandle {
    id: RunId,
    cancellation: Cancellation,
    state: Arc<ServiceState>,
}

impl RunHandle {
    pub fn id(&self) -> RunId {
        self.id
    }

    pub fn cancellation(&self) -> Cancellation {
        self.cancellation.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    /// Stop this run, waiting for an in-flight event callback to return.
    /// Returns true when this call cancelled a still-active run.
    pub fn cancel(&self) -> bool {
        self.state.cancel_run(self.id)
    }
}

impl fmt::Debug for RunHandle {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("RunHandle")
            .field("id", &self.id)
            .field("cancelled", &self.cancellation.is_cancelled())
            .finish()
    }
}

struct ActiveRun {
    id: RunId,
    cancellation: Cancellation,
}

#[derive(Default)]
struct ServiceInner {
    next_id: u64,
    active: Option<ActiveRun>,
}

#[derive(Default)]
struct ServiceState {
    inner: Mutex<ServiceInner>,
    /// Serializes event delivery with `start`/`cancel` so no callback from a
    /// superseded or cancelled run begins after the new call returns.
    delivery: Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl ServiceState {
    fn deliver_if_active<F>(&self, run: RunId, event: SearchEvent, callback: &mut F)
    where
        F: FnMut(SearchEvent),
    {
        let _delivery = lock(&self.delivery);
        let allowed = {
            let inner = lock(&self.inner);
            match &inner.active {
                Some(active) if active.id == run => !active.cancellation.is_cancelled(),
                _ => false,
            }
        };
        if allowed {
            callback(event);
        }
    }

    fn finish_run<F>(
        &self,
        run: RunId,
        result: Result<SearchSummary, SearchError>,
        callback: &mut F,
    ) where
        F: FnMut(SearchEvent),
    {
        let _delivery = lock(&self.delivery);
        let active = {
            let mut inner = lock(&self.inner);
            if inner.active.as_ref().is_some_and(|active| active.id == run) {
                inner.active = None;
                true
            } else {
                false
            }
        };
        if active {
            callback(SearchEvent::Finished { run, result });
        }
    }

    fn cancel_run(&self, run: RunId) -> bool {
        let _delivery = lock(&self.delivery);
        let inner = lock(&self.inner);
        match &inner.active {
            Some(active) if active.id == run && !active.cancellation.is_cancelled() => {
                active.cancellation.cancel();
                true
            }
            _ => false,
        }
    }

    fn cancel_current(&self) -> bool {
        let _delivery = lock(&self.delivery);
        let inner = lock(&self.inner);
        match &inner.active {
            Some(active) if !active.cancellation.is_cancelled() => {
                active.cancellation.cancel();
                true
            }
            _ => false,
        }
    }
}

/// Owns the active folder-search worker. Cheap to clone; clones share the
/// active run, so starting a search on one stops the others' active search.
#[derive(Clone, Default)]
pub struct InFilesService {
    state: Arc<ServiceState>,
}

impl fmt::Debug for InFilesService {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("InFilesService")
            .field("current", &self.current_run())
            .finish()
    }
}

impl InFilesService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start `request` on a background thread, cancelling any previous run.
    /// The callback is invoked on the worker thread; GTK callers must forward
    /// events to the main thread. Do not call `start` synchronously from the
    /// callback (use the main loop); doing so would deadlock the delivery lock.
    pub fn start<F>(&self, request: InFilesRequest, on_event: F) -> RunHandle
    where
        F: FnMut(SearchEvent) + Send + 'static,
    {
        self.start_with_cancellation(request, Cancellation::default(), on_event)
    }

    /// Start with a caller-owned cancellation token, e.g. the token handed to
    /// the results panel, so either side can cancel the worker.
    pub fn start_with_cancellation<F>(
        &self,
        request: InFilesRequest,
        cancellation: Cancellation,
        on_event: F,
    ) -> RunHandle
    where
        F: FnMut(SearchEvent) + Send + 'static,
    {
        let (run, cancellation) = {
            let _delivery = lock(&self.state.delivery);
            let mut inner = lock(&self.state.inner);
            if let Some(previous) = inner.active.take() {
                previous.cancellation.cancel();
            }
            inner.next_id = inner.next_id.checked_add(1).unwrap_or(1);
            let run = RunId(inner.next_id);
            inner.active = Some(ActiveRun {
                id: run,
                cancellation: cancellation.clone(),
            });
            (run, cancellation)
        };
        let state = self.state.clone();
        let worker_cancel = cancellation.clone();
        let mut on_event = on_event;
        thread::Builder::new()
            .name(format!("rustpad-in-files-{run}"))
            .spawn(move || {
                let mut result = {
                    let mut publish = |event: SearchEvent| {
                        state.deliver_if_active(run, event, &mut on_event);
                    };
                    run_scan(run, &request, &worker_cancel, &mut publish)
                };
                if result.is_ok() && worker_cancel.is_cancelled() {
                    result = Err(SearchError::Cancelled);
                }
                state.finish_run(run, result, &mut on_event);
            })
            .expect("failed to spawn Find in Files worker");
        RunHandle {
            id: run,
            cancellation,
            state: self.state.clone(),
        }
    }

    /// Convenience wrapper delivering events over an `mpsc` channel.
    pub fn start_with_channel(
        &self,
        request: InFilesRequest,
    ) -> (RunHandle, mpsc::Receiver<SearchEvent>) {
        self.start_with_channel_and_cancellation(request, Cancellation::default())
    }

    pub fn start_with_channel_and_cancellation(
        &self,
        request: InFilesRequest,
        cancellation: Cancellation,
    ) -> (RunHandle, mpsc::Receiver<SearchEvent>) {
        let (sender, receiver) = mpsc::channel();
        let handle = self.start_with_cancellation(request, cancellation, move |event| {
            let _ = sender.send(event);
        });
        (handle, receiver)
    }

    /// Cancel the active run, if any.
    pub fn cancel(&self) -> bool {
        self.state.cancel_current()
    }

    pub fn current_run(&self) -> Option<RunId> {
        lock(&self.state.inner)
            .active
            .as_ref()
            .map(|active| active.id)
    }

    pub fn is_running(&self) -> bool {
        self.current_run().is_some()
    }
}

/// Run a folder search synchronously on the caller's thread. Events use
/// [`RunId::LOCAL`]; prefer [`InFilesService`] off the UI thread in the shell.
pub fn search_folder<F>(
    request: &InFilesRequest,
    cancel: &Cancellation,
    mut publish: F,
) -> Result<SearchSummary, SearchError>
where
    F: FnMut(SearchEvent),
{
    run_scan(RunId::LOCAL, request, cancel, &mut publish)
}

/// Lower-level synchronous entry point with an explicit run tag.
pub fn run_scan<F>(
    run: RunId,
    request: &InFilesRequest,
    cancel: &Cancellation,
    publish: &mut F,
) -> Result<SearchSummary, SearchError>
where
    F: FnMut(SearchEvent),
{
    cancel.check()?;
    let batch_size = request.options.effective_batch_size();
    // Compile a regex once before touching the filesystem so a bad pattern
    // fails fast with the same diagnostic as the editor.
    let compiled = if request.query.regex && !request.query.text.is_empty() {
        Some(CompiledRegex::compile(&request.query)?)
    } else {
        None
    };

    let mut progress = SearchProgress::default();
    publish(SearchEvent::Progress { run, progress });

    let walk_result = walk::walk([request.folder.as_path()], &request.options.walk, cancel)?;
    let walk::WalkResult {
        candidates,
        skipped,
        errors,
        directories_visited: _,
        duplicates_removed,
    } = walk_result;

    let mut summary = SearchSummary {
        skipped,
        duplicates_removed,
        ..SearchSummary::default()
    };
    for skip in &summary.skipped {
        if let Some(reason) = unsupported_reason(&skip.reason) {
            let file = UnsupportedFile {
                path: skip.path.clone(),
                reason,
            };
            summary.unsupported.push(file.clone());
            publish(SearchEvent::Unsupported { run, file });
        }
    }
    for error in errors {
        let entry = SearchIoError {
            path: error.path,
            message: error.message,
        };
        summary.errors.push(entry.clone());
        publish(SearchEvent::IoError { run, error: entry });
    }

    progress = SearchProgress {
        phase: SearchPhase::Searching,
        searched: 0,
        total: Some(candidates.len()),
        matches: 0,
        files_with_matches: 0,
        unsupported: summary.unsupported.len(),
    };
    publish(SearchEvent::Progress { run, progress });

    let mut batch: Vec<SearchHit> = Vec::with_capacity(batch_size);

    for candidate in &candidates {
        cancel.check()?;
        let path = candidate.as_path();
        let text = match read_candidate(path, &request.options.walk, cancel)? {
            CandidateContent::Text(text) => text,
            CandidateContent::Unsupported(reason) => {
                let file = UnsupportedFile {
                    path: path.to_path_buf(),
                    reason,
                };
                summary.unsupported.push(file.clone());
                summary.files_scanned += 1;
                publish(SearchEvent::Unsupported { run, file });
                update_progress(&mut progress, &summary, summary.unsupported.len());
                publish(SearchEvent::Progress { run, progress });
                continue;
            }
            CandidateContent::Io(message) => {
                let error = SearchIoError {
                    path: path.to_path_buf(),
                    message,
                };
                summary.errors.push(error.clone());
                summary.files_scanned += 1;
                publish(SearchEvent::IoError { run, error });
                update_progress(&mut progress, &summary, summary.unsupported.len());
                publish(SearchEvent::Progress { run, progress });
                continue;
            }
        };

        let ranges: Vec<Range<usize>> = if request.query.regex {
            match &compiled {
                Some(compiled) => compiled
                    .find_all(&text, 0..text.len(), cancel)?
                    .into_iter()
                    .map(|matched| matched.range)
                    .collect(),
                None => Vec::new(),
            }
        } else {
            crate::literal::find_all(&text, &request.query, 0..text.len(), cancel)?
        };

        if !ranges.is_empty() {
            summary.files_matched += 1;
            let mut hits = HitBuilder::new(&text);
            for range in ranges {
                cancel.check()?;
                let Some(hit) = hits.hit(path, range) else {
                    continue;
                };
                summary.matches += 1;
                batch.push(hit);
                if batch.len() >= batch_size {
                    let hits = std::mem::replace(&mut batch, Vec::with_capacity(batch_size));
                    progress.matches = summary.matches;
                    publish(SearchEvent::Batch { run, hits });
                }
            }
        }
        summary.files_scanned += 1;
        update_progress(&mut progress, &summary, summary.unsupported.len());
        publish(SearchEvent::Progress { run, progress });
    }

    cancel.check()?;
    if !batch.is_empty() {
        publish(SearchEvent::Batch { run, hits: batch });
    }
    let final_progress = SearchProgress {
        phase: SearchPhase::Searching,
        searched: summary.files_scanned,
        total: Some(candidates.len()),
        matches: summary.matches,
        files_with_matches: summary.files_matched,
        unsupported: summary.unsupported.len(),
    };
    publish(SearchEvent::Progress {
        run,
        progress: final_progress,
    });
    cancel.check()?;
    Ok(summary)
}

fn update_progress(progress: &mut SearchProgress, summary: &SearchSummary, unsupported: usize) {
    progress.searched = summary.files_scanned;
    progress.matches = summary.matches;
    progress.files_with_matches = summary.files_matched;
    progress.unsupported = unsupported;
}

fn unsupported_reason(reason: &SkipReason) -> Option<UnsupportedReason> {
    match reason {
        SkipReason::Binary => Some(UnsupportedReason::Binary),
        SkipReason::UnsupportedEncoding {
            encoding,
            byte_offset,
        } => Some(UnsupportedReason::UnsupportedEncoding {
            encoding: *encoding,
            byte_offset: *byte_offset,
        }),
        SkipReason::TooLarge { size, limit } => Some(UnsupportedReason::TooLarge {
            size: *size,
            limit: *limit,
        }),
        SkipReason::NotRegularFile => Some(UnsupportedReason::NotRegularFile),
        SkipReason::Hidden
        | SkipReason::Excluded
        | SkipReason::NotMatchingMask
        | SkipReason::SymlinkDirectory
        | SkipReason::SymlinkCycle { .. }
        | SkipReason::BrokenSymlink
        | SkipReason::DepthLimit => None,
    }
}

enum CandidateContent {
    Text(String),
    Unsupported(UnsupportedReason),
    Io(String),
}

fn open_candidate_file(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        // A concurrent rename can replace a candidate with a FIFO between the
        // walk and the search. O_NONBLOCK keeps that open from stalling; the
        // opened descriptor is rechecked with metadata before reading.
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

        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_NONBLOCK)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

/// Re-read a candidate with a bounded buffer and cancellation checks. The
/// walker already probed it, but a file may change between enumeration and
/// reading, so every condition is verified on the reopened content again.
fn read_candidate(
    path: &Path,
    options: &WalkOptions,
    cancel: &Cancellation,
) -> Result<CandidateContent, SearchError> {
    cancel.check()?;
    let mut file = match open_candidate_file(path) {
        Ok(file) => file,
        Err(error) => return Ok(CandidateContent::Io(error.to_string())),
    };
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => return Ok(CandidateContent::Io(error.to_string())),
    };
    if !metadata.is_file() {
        return Ok(CandidateContent::Unsupported(
            UnsupportedReason::NotRegularFile,
        ));
    }
    let limit = options.max_file_size;
    if let Some(limit) = limit {
        let size = metadata.len();
        if size > limit {
            return Ok(CandidateContent::Unsupported(UnsupportedReason::TooLarge {
                size,
                limit,
            }));
        }
    }

    let mut bytes = Vec::with_capacity(metadata.len().min(1 << 20) as usize);
    let mut chunk = [0u8; 64 * 1024];
    loop {
        cancel.check()?;
        let read = match file.read(&mut chunk) {
            Ok(read) => read,
            Err(error) => return Ok(CandidateContent::Io(error.to_string())),
        };
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(limit) = limit {
            if bytes.len() as u64 > limit {
                return Ok(CandidateContent::Unsupported(UnsupportedReason::TooLarge {
                    size: bytes.len() as u64,
                    limit,
                }));
            }
        }
    }
    cancel.check()?;

    let encoding = Encoding::detect(&bytes);
    if matches!(encoding, Encoding::Utf8 | Encoding::Utf8Bom) && bytes.contains(&0) {
        return Ok(CandidateContent::Unsupported(UnsupportedReason::Binary));
    }
    match LoadedText::from_bytes(&bytes) {
        Ok(loaded) => Ok(CandidateContent::Text(loaded.text)),
        Err(StorageError::InvalidEncoding {
            encoding,
            byte_offset,
        }) => Ok(CandidateContent::Unsupported(
            UnsupportedReason::UnsupportedEncoding {
                encoding,
                byte_offset,
            },
        )),
        Err(StorageError::Io(error)) => Ok(CandidateContent::Io(error.to_string())),
    }
}

/// Build one [`SearchHit`] for `range` in `text`. Returns `None` for an
/// invalid or non-boundary range. Coordinates and previews match the results
/// panel's conventions.
pub fn make_file_hit(path: &Path, text: &str, range: Range<usize>) -> Option<SearchHit> {
    let mut builder = HitBuilder::new(text);
    builder.hit(path, range)
}

/// Preview for the line containing `range`, bounded to [`PREVIEW_CHARS`].
pub fn line_preview(text: &str, range: &Range<usize>) -> String {
    let mut start = range.start.min(text.len());
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = range.end.min(text.len()).max(start);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let line_start = text[..start]
        .rfind(['\n', '\r'])
        .map_or(0, |index| index + 1);
    let line_end = text[start..]
        .find(['\n', '\r'])
        .map_or(text.len(), |offset| start + offset);
    preview_window(
        &text[line_start..line_end],
        start.saturating_sub(line_start),
        end.saturating_sub(line_start),
    )
}

/// Incremental hit builder for sorted match ranges in one decoded file: scans
/// the text once instead of recomputing line/column from the start per hit.
struct HitBuilder<'a> {
    text: &'a str,
    line_starts: Vec<usize>,
    pos: usize,
    line: usize,
    column: usize,
    after_cr: bool,
    cached_line_start: usize,
    cached_line_end: usize,
}

impl<'a> HitBuilder<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            line_starts: build_line_starts(text),
            pos: 0,
            line: 1,
            column: 1,
            after_cr: false,
            cached_line_start: usize::MAX,
            cached_line_end: 0,
        }
    }

    fn hit(&mut self, path: &Path, range: Range<usize>) -> Option<SearchHit> {
        if range.start > range.end
            || range.end > self.text.len()
            || !self.text.is_char_boundary(range.start)
            || !self.text.is_char_boundary(range.end)
        {
            return None;
        }
        if range.start < self.pos {
            // The scanner always feeds sorted ranges; stay correct for a
            // direct caller that violates that expectation.
            let text = self.text;
            *self = Self::new(text);
        }
        self.advance_to(range.start);
        let line = self.line;
        let column = self.column;

        let line_start = self.line_start_for(range.start);
        let line_end = if line_start == self.cached_line_start {
            self.cached_line_end
        } else {
            let end = self.text[line_start..]
                .find(['\r', '\n'])
                .map_or(self.text.len(), |offset| line_start + offset);
            self.cached_line_start = line_start;
            self.cached_line_end = end;
            end
        };
        let preview = preview_window(
            &self.text[line_start..line_end],
            range.start.saturating_sub(line_start),
            range.end.saturating_sub(line_start),
        );
        Some(SearchHit {
            target: SearchTarget::File(path.to_path_buf()),
            range,
            line,
            column,
            preview,
        })
    }

    fn advance_to(&mut self, target: usize) {
        if target == self.pos {
            return;
        }
        for ch in self.text[self.pos..target].chars() {
            match ch {
                '\n' if self.after_cr => {}
                '\r' | '\n' => {
                    self.line += 1;
                    self.column = 1;
                }
                _ => self.column += 1,
            }
            self.after_cr = ch == '\r';
        }
        self.pos = target;
    }

    fn line_start_for(&self, target: usize) -> usize {
        let bytes = self.text.as_bytes();
        // A match can start on the LF half of a CRLF; the results panel's
        // line-start rule is "after the previous CR or LF byte".
        if target > 0
            && target < bytes.len()
            && bytes[target] == b'\n'
            && bytes[target - 1] == b'\r'
        {
            return target;
        }
        let index = self.line_starts.partition_point(|start| *start <= target);
        if index == 0 {
            0
        } else {
            self.line_starts[index - 1]
        }
    }
}

fn build_line_starts(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut starts = Vec::new();
    starts.push(0);
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => {
                index += if bytes.get(index + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                starts.push(index);
            }
            b'\n' => {
                index += 1;
                starts.push(index);
            }
            _ => index += 1,
        }
    }
    starts
}

fn preview_window(line: &str, match_start: usize, match_end: usize) -> String {
    let total = line.chars().count();
    if total <= PREVIEW_CHARS {
        return line.to_owned();
    }
    let mut start_rel = match_start.min(line.len());
    while start_rel > 0 && !line.is_char_boundary(start_rel) {
        start_rel -= 1;
    }
    let mut end_rel = match_end.min(line.len()).max(start_rel);
    while !line.is_char_boundary(end_rel) {
        end_rel -= 1;
    }
    let prefix_chars = line[..start_rel].chars().count();
    let match_chars = line[start_rel..end_rel].chars().count().max(1);
    let budget = PREVIEW_CHARS.saturating_sub(2).max(1);
    let context = budget.saturating_sub(match_chars.min(budget)) / 2;
    let start_char = prefix_chars.saturating_sub(context);
    let end_char = (start_char + budget).min(total);
    let start_byte = byte_at_char(line, start_char);
    let end_byte = byte_at_char(line, end_char);
    let mut preview = String::new();
    if start_char > 0 {
        preview.push('…');
    }
    preview.push_str(&line[start_byte..end_byte]);
    if end_char < total {
        preview.push('…');
    }
    preview
}

fn byte_at_char(text: &str, index: usize) -> usize {
    text.char_indices()
        .nth(index)
        .map_or(text.len(), |(byte, _)| byte)
}

#[cfg(test)]
mod tests;
