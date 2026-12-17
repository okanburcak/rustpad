//! Sparse, cancellable line index over bounded file windows (T087).
//!
//! The index scans the raw bytes of a [`WindowedFile`] one bounded window at a
//! time. It never decodes the complete file into memory and never allocates a
//! copy of a line. The only long-lived allocation is a sparse, bounded list of
//! [`LineAnchor`] checkpoints:
//!
//! * at most every `line_stride` lines (at a line start), and
//! * at most every `byte_stride` bytes (inside a line when a line is huge).
//!
//! That second rule matters for a multi-megabyte line: lookups still jump to a
//! nearby byte checkpoint and scan only a bounded distance instead of from the
//! beginning of the file. Anchor storage is also hard-capped by
//! `max_anchors`; when the cap is reached the index thins existing anchors and
//! doubles the effective strides, so memory stays bounded even for very large
//! files while every lookup remains correct. [`LineIndex::progress`] exposes
//! bytes scanned, lines seen, anchor count, completion and estimated peak
//! memory at any time.
//!
//! Line breaks follow the rest of RustPad's byte-level line utilities: `\n`,
//! `\r\n` and a lone `\r` each terminate one line, CRLF counts as one break, and
//! bytes are treated as raw data (so a multibyte UTF-8 sequence is never split
//! or mistaken for a break). A trailing line break starts a final empty line;
//! a missing final newline yields a final line whose content and terminator
//! both end at EOF.
//! Line starts, content ends, line ends, offsets and columns are all original
//! file byte offsets.
//!
//! Scanning is incremental and cancellable. Cancellation is checked before
//! each read and periodically inside a chunk; partial progress is committed
//! safely so a later call resumes exactly where it stopped. A source change
//! (truncation, growth, replacement, removal or in-place rewrite) detected by
//! [`WindowedFile`] is returned as an error and stale line results are never
//! served: every lookup re-verifies the source version first. [`LineIndex::reopen`]
//! adopts a new version and resets the incremental scan for retry.

use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::windows::{AccessPolicy, WindowConfig, WindowError, WindowedFile};

/// Default anchor interval in lines.
pub const DEFAULT_LINE_STRIDE: u64 = 256;
/// Default anchor interval in bytes, used to bound lookups inside long lines.
pub const DEFAULT_BYTE_STRIDE: u64 = 64 * 1024;
/// Default bounded read size (also the default window budget for [`LineIndex::open`]).
pub const DEFAULT_READ_BYTES: usize = 64 * 1024;
/// Default hard cap on stored anchors.
pub const DEFAULT_MAX_ANCHORS: usize = 32 * 1024;
/// Default byte interval between progress callbacks.
pub const DEFAULT_PROGRESS_STEP_BYTES: u64 = 64 * 1024;

const CANCEL_STRIDE: usize = 8 * 1024;

/// Alias for callers that prefer the shorter configuration name.
pub type IndexConfig = LineIndexConfig;
/// Alias for callers that prefer the shorter error name.
pub type IndexError = LineIndexError;
/// Sparse line index alias used by large-view callers.
pub type SparseLineIndex = LineIndex;

/// A cooperative cancellation flag that may be cloned and shared with a UI
/// thread. Callers can also pass any `FnMut() -> bool` closure to the
/// cancellable methods instead.
#[derive(Clone, Debug, Default)]
pub struct CancelFlag {
    flag: Arc<AtomicBool>,
}

impl CancelFlag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
    }

    pub fn reset(&self) {
        self.flag.store(false, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    pub fn as_closure(&self) -> impl FnMut() -> bool + '_ {
        move || self.is_cancelled()
    }
}

/// Budgets and sparsity for [`LineIndex`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineIndexConfig {
    /// Add a line-start anchor at least every this many lines. Must be >= 1.
    pub line_stride: u64,
    /// Add an anchor at least every this many bytes, even inside one line.
    /// Must be >= 1.
    pub byte_stride: u64,
    /// Maximum bytes requested from the opened window per bounded read. This
    /// is clamped to the [`WindowedFile`]'s window budget when the index is
    /// attached to an existing handle.
    pub read_bytes: usize,
    /// Hard upper bound on stored anchors. Values below 2 are normalized to 2.
    pub max_anchors: usize,
    /// Invoke a progress callback after at least this many additional bytes.
    pub progress_step_bytes: u64,
}

impl Default for LineIndexConfig {
    fn default() -> Self {
        Self {
            line_stride: DEFAULT_LINE_STRIDE,
            byte_stride: DEFAULT_BYTE_STRIDE,
            read_bytes: DEFAULT_READ_BYTES,
            max_anchors: DEFAULT_MAX_ANCHORS,
            progress_step_bytes: DEFAULT_PROGRESS_STEP_BYTES,
        }
    }
}

impl LineIndexConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_line_stride(mut self, line_stride: u64) -> Self {
        self.line_stride = line_stride;
        self
    }

    pub fn with_byte_stride(mut self, byte_stride: u64) -> Self {
        self.byte_stride = byte_stride;
        self
    }

    pub fn with_read_bytes(mut self, read_bytes: usize) -> Self {
        self.read_bytes = read_bytes;
        self
    }

    pub fn with_max_anchors(mut self, max_anchors: usize) -> Self {
        self.max_anchors = max_anchors;
        self
    }

    pub fn with_progress_step_bytes(mut self, progress_step_bytes: u64) -> Self {
        self.progress_step_bytes = progress_step_bytes;
        self
    }

    fn normalized(self) -> Self {
        let read_bytes = if self.read_bytes == 0 {
            DEFAULT_READ_BYTES
        } else {
            self.read_bytes.min(crate::windows::MAX_WINDOW_BYTES)
        };
        Self {
            line_stride: self.line_stride.max(1),
            byte_stride: self.byte_stride.max(1),
            read_bytes,
            max_anchors: self.max_anchors.max(2),
            progress_step_bytes: if self.progress_step_bytes == 0 {
                read_bytes as u64
            } else {
                self.progress_step_bytes
            },
        }
    }
}

/// One sparse checkpoint. `line` is the line containing `offset`; `line_start`
/// is that line's starting byte offset. Anchors are never recorded between the
/// two bytes of a CRLF split or in the middle of an unresolved CR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineAnchor {
    pub offset: u64,
    pub line: u64,
    pub line_start: u64,
}

/// Byte bounds of one logical line in original file offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineSpan {
    /// Zero-based line number.
    pub line: u64,
    /// First byte of the line (0 for line 0).
    pub start: u64,
    /// End of the line content, excluding its `\r\n`, `\r` or `\n` terminator.
    pub content_end: u64,
    /// End of the line including its terminator (equal to the next line start).
    pub end: u64,
}

impl LineSpan {
    /// Full line range including its line terminator.
    pub fn range(&self) -> Range<u64> {
        self.start..self.end
    }

    /// Line range excluding its line terminator.
    pub fn content_range(&self) -> Range<u64> {
        self.start..self.content_end
    }

    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    pub fn content_len(&self) -> u64 {
        self.content_end.saturating_sub(self.start)
    }

    pub fn is_empty(&self) -> bool {
        self.end == self.start
    }
}

/// Line and byte-column position of one file offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinePosition {
    /// The queried byte offset in the original file.
    pub offset: u64,
    /// Zero-based line containing `offset`.
    pub line: u64,
    /// Start byte offset of that line.
    pub line_start: u64,
    /// Byte column within the line (`offset - line_start`).
    pub column: u64,
}

/// Snapshot of indexing progress and resource usage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexProgress {
    /// Bytes processed from the start of the file.
    pub bytes_scanned: u64,
    /// Total file length of the opened version.
    pub total_bytes: u64,
    /// Lines observed so far (breaks committed plus the current line).
    pub lines_seen: u64,
    /// Number of stored sparse anchors.
    pub anchors: usize,
    /// True once the whole file has been scanned and any final CR resolved.
    pub complete: bool,
    /// Estimated peak bytes used by the index state and one bounded read.
    pub peak_memory_bytes: usize,
}

impl IndexProgress {
    pub fn bytes_remaining(&self) -> u64 {
        self.total_bytes.saturating_sub(self.bytes_scanned)
    }

    /// Fraction in `0.0..=1.0`; an empty file is complete at 1.0.
    pub fn fraction(&self) -> f64 {
        if self.total_bytes == 0 || self.complete {
            1.0
        } else {
            (self.bytes_scanned as f64 / self.total_bytes as f64).clamp(0.0, 1.0)
        }
    }

    pub fn percent(&self) -> f64 {
        self.fraction() * 100.0
    }
}

/// Errors from opening, indexing or querying a line index.
#[derive(Debug)]
pub enum LineIndexError {
    /// Underlying bounded-window I/O, sizing or staleness error.
    Window(WindowError),
    /// A cancellable operation stopped at a safe checkpoint; progress is kept.
    Cancelled,
    /// Requested read/index offset is beyond the opened file.
    OutOfOffset { offset: u64, file_len: u64 },
    /// A line copy or read would exceed the caller's explicit byte budget.
    BudgetExceeded { requested: u64, max: usize },
    /// Decoded line content is not valid UTF-8 at the reported file offset.
    InvalidUtf8 { offset: u64 },
}

impl LineIndexError {
    /// True when the file changed underneath the index and results are stale.
    pub fn is_stale(&self) -> bool {
        matches!(self, LineIndexError::Window(WindowError::FileChanged(_)))
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, LineIndexError::Cancelled)
    }
}

impl fmt::Display for LineIndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LineIndexError::Window(error) => write!(f, "{error}"),
            LineIndexError::Cancelled => f.write_str("line indexing was cancelled"),
            LineIndexError::OutOfOffset { offset, file_len } => {
                write!(f, "offset {offset} is outside the file length {file_len}")
            }
            LineIndexError::BudgetExceeded { requested, max } => write!(
                f,
                "requested {requested} bytes exceeds the line-copy budget of {max} bytes"
            ),
            LineIndexError::InvalidUtf8 { offset } => {
                write!(f, "invalid UTF-8 line content at byte {offset}")
            }
        }
    }
}

impl std::error::Error for LineIndexError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LineIndexError::Window(error) => Some(error),
            _ => None,
        }
    }
}

impl From<WindowError> for LineIndexError {
    fn from(error: WindowError) -> Self {
        Self::Window(error)
    }
}

/// Current resident set size (`VmRSS`) on Linux, for test/reporting use.
pub fn current_rss_bytes() -> Option<u64> {
    rss_field("VmRSS:")
}

/// Peak resident set size (`VmHWM`) on Linux, for test/reporting use.
pub fn peak_rss_bytes() -> Option<u64> {
    rss_field("VmHWM:")
}

fn rss_field(field: &str) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            let Some(rest) = line.strip_prefix(field) else {
                continue;
            };
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kib.saturating_mul(1024));
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = field;
        None
    }
}

/// Sparse, cancellable line index over one [`WindowedFile`].
pub struct LineIndex {
    windowed: WindowedFile,
    config: LineIndexConfig,
    anchors: Vec<LineAnchor>,
    scan_offset: u64,
    scan_line: u64,
    scan_line_start: u64,
    pending_cr_offset: Option<u64>,
    complete: bool,
    effective_line_stride: u64,
    effective_byte_stride: u64,
    next_line_anchor: u64,
    last_progress_offset: u64,
    peak_memory_bytes: usize,
}

impl fmt::Debug for LineIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LineIndex")
            .field("path", &self.windowed.path())
            .field("config", &self.config)
            .field("progress", &self.progress())
            .field("anchors", &self.anchors.len())
            .finish()
    }
}

impl LineIndex {
    /// Open `path` with the live access policy and default budgets.
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self, LineIndexError> {
        Self::open_config(path, LineIndexConfig::default())
    }

    /// Open `path` with a custom index configuration and the live policy.
    pub fn open_config(
        path: impl AsRef<std::path::Path>,
        config: LineIndexConfig,
    ) -> Result<Self, LineIndexError> {
        Self::open_with_policy(path, AccessPolicy::Live, config)
    }

    /// Open `path` with an explicit access policy and index configuration.
    pub fn open_with_policy(
        path: impl AsRef<std::path::Path>,
        policy: AccessPolicy,
        config: LineIndexConfig,
    ) -> Result<Self, LineIndexError> {
        let config = config.normalized();
        let windowed = WindowedFile::open_with(
            path,
            WindowConfig::new(policy).with_window_bytes(config.read_bytes),
        )?;
        Self::from_windowed(windowed, config)
    }

    /// Open `path` with both a caller-supplied window configuration and index
    /// configuration. The index read size is clamped to the window budget.
    pub fn open_with_window_config(
        path: impl AsRef<std::path::Path>,
        window_config: WindowConfig,
        config: LineIndexConfig,
    ) -> Result<Self, LineIndexError> {
        let windowed = WindowedFile::open_with(path, window_config)?;
        Self::from_windowed(windowed, config)
    }

    /// Attach an index to an already opened [`WindowedFile`]. The effective
    /// read size is clamped to `windowed.window_bytes()` so every bounded read
    /// respects the window budget.
    pub fn from_windowed(
        windowed: WindowedFile,
        config: LineIndexConfig,
    ) -> Result<Self, LineIndexError> {
        let mut config = config.normalized();
        config.read_bytes = config.read_bytes.min(windowed.window_bytes()).max(1);
        let file_len = windowed.len();
        let mut index = Self {
            windowed,
            config,
            anchors: Vec::new(),
            scan_offset: 0,
            scan_line: 0,
            scan_line_start: 0,
            pending_cr_offset: None,
            complete: file_len == 0,
            effective_line_stride: config.line_stride,
            effective_byte_stride: config.byte_stride,
            next_line_anchor: config.line_stride,
            last_progress_offset: 0,
            peak_memory_bytes: 0,
        };
        index.anchors.push(LineAnchor {
            offset: 0,
            line: 0,
            line_start: 0,
        });
        index.update_memory();
        Ok(index)
    }

    /// Alias for [`LineIndex::from_windowed`].
    pub fn new(windowed: WindowedFile, config: LineIndexConfig) -> Result<Self, LineIndexError> {
        Self::from_windowed(windowed, config)
    }

    /// Underlying bounded window handle.
    pub fn windowed(&self) -> &WindowedFile {
        &self.windowed
    }

    pub fn config(&self) -> LineIndexConfig {
        self.config
    }

    pub fn path(&self) -> &std::path::Path {
        self.windowed.path()
    }

    pub fn file_len(&self) -> u64 {
        self.windowed.len()
    }

    pub fn version(&self) -> &crate::windows::SourceVersion {
        self.windowed.version()
    }

    /// Sparse anchors currently stored, sorted by offset and line.
    pub fn anchors(&self) -> &[LineAnchor] {
        &self.anchors
    }

    /// Current progress and resource snapshot.
    pub fn progress(&self) -> IndexProgress {
        IndexProgress {
            bytes_scanned: self.scan_offset,
            total_bytes: self.windowed.len(),
            lines_seen: self.scan_line.saturating_add(1),
            anchors: self.anchors.len(),
            complete: self.complete,
            peak_memory_bytes: self.peak_memory_bytes,
        }
    }

    /// Estimated current index memory in bytes (anchor capacity plus metadata
    /// and the bounded read working set).
    pub fn memory_bytes(&self) -> usize {
        self.estimate_memory()
    }

    /// Estimated peak memory reached while building or thinning anchors.
    pub fn peak_memory_bytes(&self) -> usize {
        self.peak_memory_bytes
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// Total line count once indexing reached EOF. `None` while incomplete.
    pub fn line_count(&self) -> Option<u64> {
        if self.complete {
            Some(self.scan_line.saturating_add(1))
        } else {
            None
        }
    }

    /// Alias for [`LineIndex::line_count`].
    pub fn total_lines(&self) -> Option<u64> {
        self.line_count()
    }

    /// Verify that the opened source version is still current without reading
    /// file data.
    pub fn verify_unchanged(&self) -> Result<(), LineIndexError> {
        self.windowed.verify_unchanged().map_err(Into::into)
    }

    /// Reopen the source path with the same policy/window budget after an
    /// accepted reload, then reset the incremental scan for the new version.
    /// On error the previous handle and index remain intact.
    pub fn reopen(&mut self) -> Result<IndexProgress, LineIndexError> {
        self.windowed.reopen()?;
        self.config = self.config.normalized();
        self.config.read_bytes = self
            .config
            .read_bytes
            .min(self.windowed.window_bytes())
            .max(1);
        self.anchors.clear();
        self.anchors.push(LineAnchor {
            offset: 0,
            line: 0,
            line_start: 0,
        });
        self.scan_offset = 0;
        self.scan_line = 0;
        self.scan_line_start = 0;
        self.pending_cr_offset = None;
        self.complete = self.windowed.len() == 0;
        self.effective_line_stride = self.config.line_stride;
        self.effective_byte_stride = self.config.byte_stride;
        self.next_line_anchor = self.config.line_stride;
        self.last_progress_offset = 0;
        self.peak_memory_bytes = 0;
        self.update_memory();
        Ok(self.progress())
    }

    /// Advance the index by at most `max_bytes` further file bytes. Passing
    /// `u64::MAX` means "until EOF". Partial progress is kept on cancellation
    /// or source-change errors; call again (or [`LineIndex::reopen`]) to retry.
    pub fn advance(&mut self, max_bytes: u64) -> Result<IndexProgress, LineIndexError> {
        let mut cancelled = || false;
        let mut progress = |_: IndexProgress| {};
        self.advance_core(max_bytes, &mut cancelled, &mut progress)
    }

    /// Like [`LineIndex::advance`] with a cooperative cancellation closure.
    pub fn advance_cancellable<F>(
        &mut self,
        max_bytes: u64,
        mut cancelled: F,
    ) -> Result<IndexProgress, LineIndexError>
    where
        F: FnMut() -> bool,
    {
        let mut progress = |_: IndexProgress| {};
        self.advance_core(max_bytes, &mut cancelled, &mut progress)
    }

    /// Like [`LineIndex::advance`] with both cancellation and progress
    /// callbacks. Progress is emitted after each configured byte step and when
    /// EOF is reached.
    pub fn advance_with_progress<F, P>(
        &mut self,
        max_bytes: u64,
        mut cancelled: F,
        mut on_progress: P,
    ) -> Result<IndexProgress, LineIndexError>
    where
        F: FnMut() -> bool,
        P: FnMut(IndexProgress),
    {
        self.advance_core(max_bytes, &mut cancelled, &mut on_progress)
    }

    /// Build the complete sparse index to EOF.
    pub fn index_to_eof(&mut self) -> Result<IndexProgress, LineIndexError> {
        self.advance(u64::MAX)
    }

    /// Build the complete index with cancellation support.
    pub fn index_to_eof_cancellable<F>(
        &mut self,
        cancelled: F,
    ) -> Result<IndexProgress, LineIndexError>
    where
        F: FnMut() -> bool,
    {
        self.advance_cancellable(u64::MAX, cancelled)
    }

    /// Build the complete index with cancellation and progress callbacks.
    pub fn index_to_eof_with_progress<F, P>(
        &mut self,
        cancelled: F,
        progress: P,
    ) -> Result<IndexProgress, LineIndexError>
    where
        F: FnMut() -> bool,
        P: FnMut(IndexProgress),
    {
        self.advance_with_progress(u64::MAX, cancelled, progress)
    }

    /// Alias for [`LineIndex::index_to_eof`].
    pub fn build(&mut self) -> Result<IndexProgress, LineIndexError> {
        self.index_to_eof()
    }

    /// Incrementally index far enough that every byte strictly before
    /// `end_offset` has been scanned, without scanning past the visible window.
    pub fn index_through_offset(
        &mut self,
        end_offset: u64,
    ) -> Result<IndexProgress, LineIndexError> {
        let mut cancelled = || false;
        let mut progress = |_: IndexProgress| {};
        self.index_through_offset_core(end_offset, &mut cancelled, &mut progress)
    }

    /// Cancellable variant of [`LineIndex::index_through_offset`].
    pub fn index_through_offset_cancellable<F>(
        &mut self,
        end_offset: u64,
        mut cancelled: F,
    ) -> Result<IndexProgress, LineIndexError>
    where
        F: FnMut() -> bool,
    {
        let mut progress = |_: IndexProgress| {};
        self.index_through_offset_core(end_offset, &mut cancelled, &mut progress)
    }

    /// Cancellable/progress variant of [`LineIndex::index_through_offset`].
    pub fn index_through_offset_with_progress<F, P>(
        &mut self,
        end_offset: u64,
        mut cancelled: F,
        mut on_progress: P,
    ) -> Result<IndexProgress, LineIndexError>
    where
        F: FnMut() -> bool,
        P: FnMut(IndexProgress),
    {
        self.index_through_offset_core(end_offset, &mut cancelled, &mut on_progress)
    }

    /// Alias for [`LineIndex::index_through_offset`].
    pub fn index_to_offset(&mut self, end_offset: u64) -> Result<IndexProgress, LineIndexError> {
        self.index_through_offset(end_offset)
    }

    /// Look up the byte bounds of `line`. Returns `Ok(None)` when the line is
    /// past EOF, and an error when the source changed or a read fails.
    pub fn line_span(&self, line: u64) -> Result<Option<LineSpan>, LineIndexError> {
        let mut cancelled = || false;
        self.scan_line_span(line, &mut cancelled)
    }

    /// Cancellable line-span lookup. Anchor scans and bounded reads check the
    /// closure so a lookup of a very long line can be interrupted promptly.
    pub fn line_span_cancellable<F>(
        &self,
        line: u64,
        mut cancelled: F,
    ) -> Result<Option<LineSpan>, LineIndexError>
    where
        F: FnMut() -> bool,
    {
        self.scan_line_span(line, &mut cancelled)
    }

    /// Byte start offset of `line`, if it exists.
    pub fn line_start(&self, line: u64) -> Result<Option<u64>, LineIndexError> {
        Ok(self.line_span(line)?.map(|span| span.start))
    }

    /// Spans of a bounded visible line window. Missing trailing lines stop the
    /// result early; the returned vector never exceeds `count` entries.
    pub fn line_spans(
        &self,
        first_line: u64,
        count: usize,
    ) -> Result<Vec<LineSpan>, LineIndexError> {
        let mut cancelled = || false;
        self.line_spans_core(first_line, count, &mut cancelled)
    }

    /// Cancellable visible-window line spans.
    pub fn line_spans_cancellable<F>(
        &self,
        first_line: u64,
        count: usize,
        mut cancelled: F,
    ) -> Result<Vec<LineSpan>, LineIndexError>
    where
        F: FnMut() -> bool,
    {
        self.line_spans_core(first_line, count, &mut cancelled)
    }

    /// Resolve one byte offset to its line, line start and byte column.
    /// Returns `Ok(None)` for offsets beyond EOF.
    pub fn offset_to_line(&self, offset: u64) -> Result<Option<LinePosition>, LineIndexError> {
        let mut cancelled = || false;
        self.scan_offset_position(offset, &mut cancelled)
    }

    /// Cancellable offset lookup.
    pub fn offset_to_line_cancellable<F>(
        &self,
        offset: u64,
        mut cancelled: F,
    ) -> Result<Option<LinePosition>, LineIndexError>
    where
        F: FnMut() -> bool,
    {
        self.scan_offset_position(offset, &mut cancelled)
    }

    /// Alias for [`LineIndex::offset_to_line`].
    pub fn line_at_offset(&self, offset: u64) -> Result<Option<LinePosition>, LineIndexError> {
        self.offset_to_line(offset)
    }

    /// True when `offset` is a UTF-8 character boundary (and within the file).
    /// Only one bounded byte read is needed: a position in valid UTF-8 is on a
    /// boundary exactly when it is EOF or its byte is not a continuation byte.
    pub fn is_char_boundary(&self, offset: u64) -> Result<bool, LineIndexError> {
        self.windowed.verify_unchanged()?;
        let file_len = self.windowed.len();
        if offset > file_len {
            return Err(LineIndexError::OutOfOffset { offset, file_len });
        }
        if offset == file_len {
            return Ok(true);
        }
        let window = self.windowed.read_window(offset, 1)?;
        Ok(window
            .as_bytes()
            .first()
            .is_none_or(|byte| byte & 0xC0 != 0x80))
    }

    /// Copy an exact byte range in bounded windows, refusing allocations above
    /// `max_bytes` before reading anything. Offsets remain original file bytes.
    pub fn read_bytes(
        &self,
        start: u64,
        end: u64,
        max_bytes: usize,
    ) -> Result<Vec<u8>, LineIndexError> {
        self.windowed.verify_unchanged()?;
        let file_len = self.windowed.len();
        if start > end || end > file_len {
            return Err(LineIndexError::OutOfOffset {
                offset: if start > end { start } else { end },
                file_len,
            });
        }
        let requested = end - start;
        if requested > max_bytes as u64 {
            return Err(LineIndexError::BudgetExceeded {
                requested,
                max: max_bytes,
            });
        }
        let mut bytes = Vec::with_capacity(requested as usize);
        let mut offset = start;
        while offset < end {
            let window = self.windowed.read_window(
                offset,
                (end - offset).min(self.config.read_bytes as u64) as usize,
            )?;
            if window.is_empty() {
                break;
            }
            bytes.extend_from_slice(window.as_bytes());
            offset += window.len() as u64;
        }
        Ok(bytes)
    }

    /// Copy one line's content (without its terminator) as strict UTF-8, with
    /// an explicit byte budget. A multi-megabyte line is rejected with
    /// [`LineIndexError::BudgetExceeded`] instead of being allocated.
    pub fn line_text(&self, line: u64, max_bytes: usize) -> Result<Option<String>, LineIndexError> {
        let Some(span) = self.line_span(line)? else {
            return Ok(None);
        };
        let bytes = self.read_bytes(span.start, span.content_end, max_bytes)?;
        match String::from_utf8(bytes) {
            Ok(text) => Ok(Some(text)),
            Err(error) => Err(LineIndexError::InvalidUtf8 {
                offset: span.start + error.utf8_error().valid_up_to() as u64,
            }),
        }
    }

    fn advance_core<F, P>(
        &mut self,
        max_bytes: u64,
        cancelled: &mut F,
        on_progress: &mut P,
    ) -> Result<IndexProgress, LineIndexError>
    where
        F: FnMut() -> bool,
        P: FnMut(IndexProgress),
    {
        if cancelled() {
            return Err(LineIndexError::Cancelled);
        }
        if self.complete {
            let progress = self.progress();
            on_progress(progress);
            return Ok(progress);
        }
        let total = self.windowed.len();
        let bounded = max_bytes != u64::MAX;
        let mut processed: u64 = 0;

        while !self.complete {
            if bounded && processed >= max_bytes {
                break;
            }
            if self.scan_offset >= total {
                self.finish_scan();
                break;
            }
            if cancelled() {
                self.report_if_due(on_progress);
                return Err(LineIndexError::Cancelled);
            }
            let remaining = total - self.scan_offset;
            let budget_remaining = if bounded {
                max_bytes - processed
            } else {
                remaining
            };
            let want = remaining
                .min(budget_remaining)
                .min(self.config.read_bytes as u64)
                .max(1);
            let window = self.windowed.read_window(self.scan_offset, want as usize)?;
            if window.is_empty() {
                self.finish_scan();
                break;
            }
            self.note_read_bytes(window.len());
            let chunk_start = self.scan_offset;
            let chunk_len = window.len();
            let bytes = window.as_bytes();
            let mut j = 0usize;
            while j < chunk_len {
                if j > 0 && j.is_multiple_of(CANCEL_STRIDE) && cancelled() {
                    self.report_if_due(on_progress);
                    return Err(LineIndexError::Cancelled);
                }
                let i = chunk_start + j as u64;
                let byte = bytes[j];

                if let Some(_cr_offset) = self.pending_cr_offset.take() {
                    if byte == b'\n' {
                        // CRLF is one break ending just after this LF.
                        self.scan_line += 1;
                        self.scan_line_start = i + 1;
                        self.maybe_line_anchor(i + 1, self.scan_line, i + 1);
                        self.scan_offset = i + 1;
                        j += 1;
                        processed += 1;
                        continue;
                    }
                    // A CR followed by anything else was a lone CR ending at i.
                    self.scan_line += 1;
                    self.scan_line_start = i;
                    self.maybe_line_anchor(i, self.scan_line, i);
                }

                self.maybe_byte_anchor(i);
                match byte {
                    b'\r' => {
                        self.pending_cr_offset = Some(i);
                        self.scan_offset = i + 1;
                    }
                    b'\n' => {
                        self.scan_line += 1;
                        self.scan_line_start = i + 1;
                        self.maybe_line_anchor(i + 1, self.scan_line, i + 1);
                        self.scan_offset = i + 1;
                    }
                    _ => {
                        self.scan_offset = i + 1;
                    }
                }
                j += 1;
                processed += 1;
            }

            self.update_memory();
            if self.scan_offset - self.last_progress_offset >= self.config.progress_step_bytes {
                self.last_progress_offset = self.scan_offset;
                on_progress(self.progress());
            }
            if self.scan_offset >= total {
                self.finish_scan();
                self.last_progress_offset = self.scan_offset;
                on_progress(self.progress());
                break;
            }
        }

        if self.complete && self.last_progress_offset < self.scan_offset {
            self.last_progress_offset = self.scan_offset;
            on_progress(self.progress());
        }
        Ok(self.progress())
    }

    fn index_through_offset_core<F, P>(
        &mut self,
        end_offset: u64,
        cancelled: &mut F,
        on_progress: &mut P,
    ) -> Result<IndexProgress, LineIndexError>
    where
        F: FnMut() -> bool,
        P: FnMut(IndexProgress),
    {
        if cancelled() {
            return Err(LineIndexError::Cancelled);
        }
        let file_len = self.windowed.len();
        if end_offset > file_len {
            return Err(LineIndexError::OutOfOffset {
                offset: end_offset,
                file_len,
            });
        }
        while self.scan_offset < end_offset && !self.complete {
            if cancelled() {
                return Err(LineIndexError::Cancelled);
            }
            let remaining = end_offset - self.scan_offset;
            let step = remaining.min(self.config.read_bytes as u64).max(1);
            self.advance_core(step, cancelled, on_progress)?;
        }
        Ok(self.progress())
    }

    fn report_if_due<P>(&mut self, on_progress: &mut P)
    where
        P: FnMut(IndexProgress),
    {
        if self.scan_offset - self.last_progress_offset >= self.config.progress_step_bytes {
            self.last_progress_offset = self.scan_offset;
            on_progress(self.progress());
        }
    }

    fn finish_scan(&mut self) {
        if self.complete {
            return;
        }
        let file_len = self.windowed.len();
        if self.pending_cr_offset.take().is_some() {
            // A final CR at EOF is a complete lone-CR terminator.
            self.scan_line += 1;
            self.scan_line_start = file_len;
            self.maybe_line_anchor(file_len, self.scan_line, file_len);
        }
        self.scan_offset = file_len;
        self.complete = true;
        self.update_memory();
    }

    fn maybe_line_anchor(&mut self, offset: u64, line: u64, line_start: u64) {
        if line >= self.next_line_anchor {
            self.record_anchor(LineAnchor {
                offset,
                line,
                line_start,
            });
            self.next_line_anchor = line.saturating_add(self.effective_line_stride);
        }
    }

    fn maybe_byte_anchor(&mut self, offset: u64) {
        if offset == 0 {
            return;
        }
        let last_offset = self.anchors.last().map_or(0, |anchor| anchor.offset);
        if offset.saturating_sub(last_offset) >= self.effective_byte_stride
            && self
                .anchors
                .last()
                .is_none_or(|anchor| anchor.offset < offset)
        {
            self.record_anchor(LineAnchor {
                offset,
                line: self.scan_line,
                line_start: self.scan_line_start,
            });
        }
    }

    fn record_anchor(&mut self, anchor: LineAnchor) {
        if self
            .anchors
            .last()
            .is_some_and(|last| last.offset == anchor.offset)
        {
            return;
        }
        if self.anchors.len() >= self.config.max_anchors {
            self.thin_anchors();
        }
        self.anchors.push(anchor);
        self.update_memory();
    }

    fn thin_anchors(&mut self) {
        let mut write = 0usize;
        for read in 0..self.anchors.len() {
            if read.is_multiple_of(2) {
                if write != read {
                    self.anchors.swap(write, read);
                }
                write += 1;
            }
        }
        self.anchors.truncate(write);
        self.effective_line_stride = self.effective_line_stride.saturating_mul(2);
        self.effective_byte_stride = self.effective_byte_stride.saturating_mul(2);
        self.next_line_anchor = self
            .scan_line
            .saturating_add(self.effective_line_stride)
            .max(self.next_line_anchor);
        self.update_memory();
    }

    fn scan_line_span<F>(
        &self,
        target: u64,
        cancelled: &mut F,
    ) -> Result<Option<LineSpan>, LineIndexError>
    where
        F: FnMut() -> bool,
    {
        if cancelled() {
            return Err(LineIndexError::Cancelled);
        }
        self.windowed.verify_unchanged()?;
        if self.complete && target >= self.scan_line.saturating_add(1) {
            return Ok(None);
        }
        let total = self.windowed.len();
        let index = self.anchors.partition_point(|anchor| anchor.line <= target);
        if index == 0 {
            return Ok(None);
        }
        let anchor = self.anchors[index - 1];
        let mut line = anchor.line;
        let mut line_start = anchor.line_start;
        let mut target_start = (line == target).then_some(line_start);
        let mut pending_cr: Option<u64> = None;
        let mut offset = anchor.offset;

        while offset < total {
            if cancelled() {
                return Err(LineIndexError::Cancelled);
            }
            let want = (total - offset).min(self.config.read_bytes as u64) as usize;
            let window = self.windowed.read_window(offset, want)?;
            let bytes = window.as_bytes();
            if bytes.is_empty() {
                break;
            }
            for (j, &byte) in bytes.iter().enumerate() {
                if j > 0 && j.is_multiple_of(CANCEL_STRIDE) && cancelled() {
                    return Err(LineIndexError::Cancelled);
                }
                let i = offset + j as u64;
                if let Some(cr) = pending_cr.take() {
                    if byte == b'\n' {
                        if line == target {
                            return Ok(Some(LineSpan {
                                line,
                                start: target_start.unwrap_or(line_start),
                                content_end: cr,
                                end: i + 1,
                            }));
                        }
                        line += 1;
                        line_start = i + 1;
                        if line == target {
                            target_start = Some(line_start);
                        }
                        continue;
                    }
                    if line == target {
                        return Ok(Some(LineSpan {
                            line,
                            start: target_start.unwrap_or(line_start),
                            content_end: cr,
                            end: i,
                        }));
                    }
                    line += 1;
                    line_start = i;
                    if line == target {
                        target_start = Some(line_start);
                    }
                }
                match byte {
                    b'\r' => pending_cr = Some(i),
                    b'\n' => {
                        if line == target {
                            return Ok(Some(LineSpan {
                                line,
                                start: target_start.unwrap_or(line_start),
                                content_end: i,
                                end: i + 1,
                            }));
                        }
                        line += 1;
                        line_start = i + 1;
                        if line == target {
                            target_start = Some(line_start);
                        }
                    }
                    _ => {}
                }
            }
            offset += bytes.len() as u64;
        }

        if let Some(cr) = pending_cr {
            if line == target {
                return Ok(Some(LineSpan {
                    line,
                    start: target_start.unwrap_or(line_start),
                    content_end: cr,
                    end: total,
                }));
            }
            line += 1;
            line_start = total;
            if line == target {
                target_start = Some(total);
            }
        }
        if line == target {
            Ok(Some(LineSpan {
                line,
                start: target_start.unwrap_or(line_start),
                content_end: total,
                end: total,
            }))
        } else {
            Ok(None)
        }
    }

    fn scan_offset_position<F>(
        &self,
        target: u64,
        cancelled: &mut F,
    ) -> Result<Option<LinePosition>, LineIndexError>
    where
        F: FnMut() -> bool,
    {
        if cancelled() {
            return Err(LineIndexError::Cancelled);
        }
        self.windowed.verify_unchanged()?;
        let total = self.windowed.len();
        if target > total {
            return Ok(None);
        }
        let index = self
            .anchors
            .partition_point(|anchor| anchor.offset <= target);
        if index == 0 {
            return Ok(None);
        }
        let anchor = self.anchors[index - 1];
        let mut line = anchor.line;
        let mut line_start = anchor.line_start;
        let mut pending_cr: Option<u64> = None;
        let mut offset = anchor.offset;

        while offset < target {
            if cancelled() {
                return Err(LineIndexError::Cancelled);
            }
            let want = (target - offset).min(self.config.read_bytes as u64) as usize;
            let window = self.windowed.read_window(offset, want)?;
            let bytes = window.as_bytes();
            if bytes.is_empty() {
                break;
            }
            for (j, &byte) in bytes.iter().enumerate() {
                if j > 0 && j.is_multiple_of(CANCEL_STRIDE) && cancelled() {
                    return Err(LineIndexError::Cancelled);
                }
                let i = offset + j as u64;
                if let Some(_cr) = pending_cr.take() {
                    if byte == b'\n' {
                        line += 1;
                        line_start = i + 1;
                        continue;
                    }
                    line += 1;
                    line_start = i;
                }
                match byte {
                    b'\r' => pending_cr = Some(i),
                    b'\n' => {
                        line += 1;
                        line_start = i + 1;
                    }
                    _ => {}
                }
            }
            offset += bytes.len() as u64;
        }

        if pending_cr.is_some() {
            let next_is_lf = if target < total {
                let window = self.windowed.read_window(target, 1)?;
                window.as_bytes().first() == Some(&b'\n')
            } else {
                false
            };
            if !next_is_lf {
                line += 1;
                line_start = target;
            }
        }
        Ok(Some(LinePosition {
            offset: target,
            line,
            line_start,
            column: target.saturating_sub(line_start),
        }))
    }

    fn line_spans_core<F>(
        &self,
        first_line: u64,
        count: usize,
        cancelled: &mut F,
    ) -> Result<Vec<LineSpan>, LineIndexError>
    where
        F: FnMut() -> bool,
    {
        let mut spans = Vec::new();
        for index in 0..count {
            if cancelled() {
                return Err(LineIndexError::Cancelled);
            }
            let Some(line) = first_line.checked_add(index as u64) else {
                break;
            };
            let Some(span) = self.scan_line_span(line, cancelled)? else {
                break;
            };
            spans.push(span);
        }
        Ok(spans)
    }

    fn estimate_memory(&self) -> usize {
        let anchor_bytes = self
            .anchors
            .capacity()
            .saturating_mul(std::mem::size_of::<LineAnchor>());
        let working = self.config.read_bytes.saturating_mul(2);
        anchor_bytes
            .saturating_add(working)
            .saturating_add(std::mem::size_of::<Self>())
    }

    fn update_memory(&mut self) {
        let current = self.estimate_memory();
        if current > self.peak_memory_bytes {
            self.peak_memory_bytes = current;
        }
    }

    fn note_read_bytes(&mut self, read: usize) {
        let current = self
            .anchors
            .capacity()
            .saturating_mul(std::mem::size_of::<LineAnchor>())
            .saturating_add(read)
            .saturating_add(std::mem::size_of::<Self>());
        if current > self.peak_memory_bytes {
            self.peak_memory_bytes = current;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let directory = std::env::temp_dir().join(format!(
                "rustpad-t087-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&directory);
            fs::create_dir_all(&directory).unwrap();
            Self(directory)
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

    /// Independent reference implementation of the documented line-break rule.
    fn reference_line_starts(bytes: &[u8]) -> Vec<u64> {
        let mut starts = vec![0u64];
        let mut index = 0usize;
        while index < bytes.len() {
            match bytes[index] {
                b'\r' => {
                    index += if bytes.get(index + 1) == Some(&b'\n') {
                        2
                    } else {
                        1
                    };
                    starts.push(index as u64);
                }
                b'\n' => {
                    index += 1;
                    starts.push(index as u64);
                }
                _ => index += 1,
            }
        }
        starts
    }

    fn reference_span(bytes: &[u8], starts: &[u64], line: u64) -> Option<LineSpan> {
        let start = *starts.get(line as usize)?;
        let end = starts
            .get(line as usize + 1)
            .copied()
            .unwrap_or(bytes.len() as u64);
        let content_end = if end > start {
            if end >= 2 && bytes[(end - 2) as usize..end as usize] == *b"\r\n" {
                end - 2
            } else if matches!(bytes[(end - 1) as usize], b'\r' | b'\n') {
                end - 1
            } else {
                end
            }
        } else {
            start
        };
        Some(LineSpan {
            line,
            start,
            content_end,
            end,
        })
    }

    fn reference_position(starts: &[u64], offset: u64) -> LinePosition {
        let index = starts.partition_point(|&start| start <= offset) - 1;
        let line_start = starts[index];
        LinePosition {
            offset,
            line: index as u64,
            line_start,
            column: offset - line_start,
        }
    }

    fn mixed_text() -> String {
        let seeds = ["alpha", "İstanbul 😀", "café", "", "日本語", "x", "é🦀"];
        let mut text = String::new();
        for index in 0..140usize {
            text.push_str(seeds[index % seeds.len()]);
            match index % 5 {
                0 => text.push_str("\n"),
                1 => text.push_str("\r\n"),
                2 => text.push_str("\r"),
                3 => text.push_str(" \n\r\n"),
                _ => {}
            }
        }
        // Deliberately missing a final newline.
        text.push_str("tail-é🦀-no-final-newline");
        text
    }

    fn assert_lookups_match(index: &LineIndex, bytes: &[u8], starts: &[u64]) {
        assert_eq!(index.line_count(), Some(starts.len() as u64));
        for line in 0..starts.len() as u64 {
            let expected = reference_span(bytes, starts, line).unwrap();
            let actual = index.line_span(line).unwrap().unwrap();
            assert_eq!(actual, expected, "span mismatch for line {line}");
            let content = &bytes[expected.start as usize..expected.content_end as usize];
            let text = std::str::from_utf8(content).unwrap();
            assert_eq!(
                index.line_text(line, 4096).unwrap().unwrap(),
                text.to_owned(),
                "content mismatch for line {line}"
            );
        }
        assert!(index.line_span(starts.len() as u64).unwrap().is_none());
        for offset in 0..=bytes.len() as u64 {
            assert_eq!(
                index.offset_to_line(offset).unwrap(),
                Some(reference_position(starts, offset)),
                "position mismatch at offset {offset}"
            );
        }
    }

    #[test]
    fn t087_sparse_index_random_lookups_match_reference_and_report_progress() {
        let scratch = Scratch::new("random");
        let path = scratch.path("mixed.txt");
        let text = mixed_text();
        let bytes = text.as_bytes();
        fs::write(&path, bytes).unwrap();
        let starts = reference_line_starts(bytes);
        let config = LineIndexConfig::default()
            .with_line_stride(3)
            .with_byte_stride(11)
            .with_read_bytes(7)
            .with_max_anchors(12)
            .with_progress_step_bytes(13);
        let mut index = LineIndex::open_config(&path, config).unwrap();
        let mut events = Vec::new();
        let final_progress = index
            .index_to_eof_with_progress(|| false, |progress| events.push(progress))
            .unwrap();
        assert!(final_progress.complete);
        assert_eq!(final_progress.bytes_scanned, bytes.len() as u64);
        assert_eq!(final_progress.total_bytes, bytes.len() as u64);
        assert_eq!(index.progress(), final_progress);
        assert!(events.len() >= 2, "expected incremental progress events");
        assert_eq!(events.last().copied(), Some(final_progress));
        for pair in events.windows(2) {
            assert!(pair[0].bytes_scanned <= pair[1].bytes_scanned);
            assert!(pair[1].anchors <= config.max_anchors);
        }
        assert!(index.anchors().len() <= config.max_anchors);
        assert!(index.anchors().len() < starts.len());

        assert_lookups_match(&index, bytes, &starts);

        // Deterministic pseudo-random line and offset probes.
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..200 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let line = state % starts.len() as u64;
            assert_eq!(
                index.line_span(line).unwrap().unwrap(),
                reference_span(bytes, &starts, line).unwrap()
            );
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let offset = state % (bytes.len() as u64 + 1);
            assert_eq!(
                index.offset_to_line(offset).unwrap(),
                Some(reference_position(&starts, offset))
            );
        }

        // A bounded visible window returns exact spans and stops at EOF.
        let first = starts.len() as u64 - 3;
        let window = index.line_spans(first, 10).unwrap();
        assert_eq!(window.len(), 3);
        for (offset, span) in window.iter().enumerate() {
            assert_eq!(
                *span,
                reference_span(bytes, &starts, first + offset as u64).unwrap()
            );
        }

        // Offset at the gap between windows can be indexed incrementally.
        let mut prefix_index = LineIndex::open_config(&path, config).unwrap();
        let prefix = bytes.len() as u64 / 2;
        let partial = prefix_index.index_through_offset(prefix).unwrap();
        assert!(!partial.complete || prefix as usize == bytes.len());
        assert!(partial.bytes_scanned >= prefix);
        assert!(partial.bytes_scanned < bytes.len() as u64);
        let rest = prefix_index.index_to_eof().unwrap();
        assert!(rest.complete);
        assert_eq!(rest.bytes_scanned, bytes.len() as u64);

        eprintln!(
            "t087 progress: {} bytes in {} events, {} anchors, peak estimate {} bytes, peak RSS {:?} bytes",
            final_progress.bytes_scanned,
            events.len(),
            final_progress.anchors,
            final_progress.peak_memory_bytes,
            peak_rss_bytes()
        );
    }

    #[test]
    fn t087_chunk_splits_handle_multibyte_crlf_and_missing_final_newline() {
        let scratch = Scratch::new("chunks");
        let path = scratch.path("chunks.txt");
        // Includes CRLF, lone CR, lone LF, empty lines, multibyte scalars and
        // no final newline.
        let text = "é🦀\r\nİ\rtail\n\r\n\r\nlast-文";
        let bytes = text.as_bytes();
        fs::write(&path, bytes).unwrap();
        let starts = reference_line_starts(bytes);

        for read_bytes in 1usize..=7 {
            let config = LineIndexConfig::default()
                .with_line_stride(2)
                .with_byte_stride(3)
                .with_read_bytes(read_bytes)
                .with_max_anchors(4)
                .with_progress_step_bytes(2);
            let mut index = LineIndex::open_config(&path, config).unwrap();
            let progress = index.index_to_eof().unwrap();
            assert!(progress.complete, "read_bytes={read_bytes}");
            assert_eq!(progress.bytes_scanned, bytes.len() as u64);
            assert!(index.anchors().len() <= config.max_anchors);
            assert_lookups_match(&index, bytes, &starts);
        }

        // A trailing newline starts a final empty line whose start is EOF.
        let trailing = scratch.path("trailing.txt");
        fs::write(&trailing, b"one\r\ntwo\n").unwrap();
        let mut index =
            LineIndex::open_config(&trailing, LineIndexConfig::default().with_read_bytes(1))
                .unwrap();
        assert!(!index.is_complete());
        index.index_to_eof().unwrap();
        assert_eq!(index.line_count(), Some(3));
        let last = index.line_span(2).unwrap().unwrap();
        assert_eq!(last.start, 9);
        assert_eq!(last.content_end, 9);
        assert_eq!(last.end, 9);
        assert_eq!(
            index.offset_to_line(9).unwrap().unwrap(),
            LinePosition {
                offset: 9,
                line: 2,
                line_start: 9,
                column: 0,
            }
        );
        assert!(index.is_char_boundary(0).unwrap());
        assert!(index.is_char_boundary(9).unwrap());

        // An empty file is already a complete one-line index at offset zero.
        let empty = scratch.path("empty.txt");
        fs::write(&empty, b"").unwrap();
        let mut index = LineIndex::open_config(&empty, LineIndexConfig::default()).unwrap();
        assert!(index.is_complete());
        assert_eq!(index.line_count(), Some(1));
        assert_eq!(
            index.line_span(0).unwrap().unwrap(),
            LineSpan {
                line: 0,
                start: 0,
                content_end: 0,
                end: 0,
            }
        );
        assert_eq!(index.line_text(0, 16).unwrap().unwrap(), String::new());
        let mut events = Vec::new();
        index
            .index_to_eof_with_progress(|| false, |event| events.push(event))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].complete);
        assert_eq!(events[0].fraction(), 1.0);
    }

    #[test]
    fn t087_very_long_line_is_bounded_sparse_and_cancellable() {
        let scratch = Scratch::new("longline");
        let path = scratch.path("long.txt");
        // A 4 MiB single line made of multibyte scalars, followed by CRLF and
        // a short unterminated second line.
        let unit = "abé🦀";
        let unit_bytes = unit.len() as u64;
        let long_len = 4 * 1024 * 1024u64;
        assert!(long_len.is_multiple_of(unit_bytes));
        let repeats = long_len / unit_bytes;
        let chunk_repeats = 8192u64;
        let mut chunk = String::with_capacity(unit.len() * chunk_repeats as usize);
        for _ in 0..chunk_repeats {
            chunk.push_str(unit);
        }
        {
            let mut file = fs::File::create(&path).unwrap();
            let mut written = 0u64;
            while written < repeats {
                let take = chunk_repeats.min(repeats - written);
                let bytes = &chunk.as_bytes()[..(take * unit_bytes) as usize];
                file.write_all(bytes).unwrap();
                written += take;
            }
            file.write_all(b"\r\ntail").unwrap();
            file.sync_all().unwrap();
        }
        let tail_len = 4u64;
        let total = long_len + 2 + tail_len;
        assert_eq!(fs::metadata(&path).unwrap().len(), total);

        let config = LineIndexConfig::default()
            .with_line_stride(2)
            .with_byte_stride(64 * 1024)
            .with_read_bytes(4096)
            .with_max_anchors(96)
            .with_progress_step_bytes(32 * 1024);

        // Cancellation in the middle of scanning preserves progress and can be
        // resumed without rereading stale state.
        let mut cancelled_index = LineIndex::open_config(&path, config).unwrap();
        let calls = Cell::new(0u32);
        let error = cancelled_index
            .index_to_eof_cancellable(|| {
                let next = calls.get() + 1;
                calls.set(next);
                next >= 4
            })
            .expect_err("cancellation must interrupt indexing");
        assert!(error.is_cancelled(), "unexpected error: {error}");
        let partial = cancelled_index.progress();
        assert!(!partial.complete);
        assert!(partial.bytes_scanned > 0);
        assert!(partial.bytes_scanned < total);
        assert!(partial.lines_seen >= 1);
        let resumed = cancelled_index.index_to_eof().unwrap();
        assert!(resumed.complete);
        assert_eq!(resumed.bytes_scanned, total);

        // A full cancellable run with progress reporting stays sparse and
        // reports a small bounded peak memory for a multi-megabyte line.
        let mut index = LineIndex::open_config(&path, config).unwrap();
        let mut events = Vec::new();
        let rss_before = peak_rss_bytes();
        let progress = index
            .index_to_eof_with_progress(|| false, |event| events.push(event))
            .unwrap();
        let rss_after = peak_rss_bytes();
        assert!(progress.complete);
        assert_eq!(progress.bytes_scanned, total);
        assert!(progress.anchors <= config.max_anchors);
        assert!(
            progress.peak_memory_bytes <= 256 * 1024,
            "index peak estimate grew to {} bytes",
            progress.peak_memory_bytes
        );
        assert!(events.len() >= 4, "expected progress through the long line");
        assert_eq!(index.line_count(), Some(2));

        let first = index.line_span(0).unwrap().unwrap();
        assert_eq!(
            first,
            LineSpan {
                line: 0,
                start: 0,
                content_end: long_len,
                end: long_len + 2,
            }
        );
        let second = index.line_span(1).unwrap().unwrap();
        assert_eq!(
            second,
            LineSpan {
                line: 1,
                start: long_len + 2,
                content_end: total,
                end: total,
            }
        );
        assert!(index.line_span(2).unwrap().is_none());

        // Offsets anywhere inside the long line resolve via the nearest byte
        // anchor, always report line start 0, and keep multibyte boundaries.
        let mut state = 0xD1B5_4A32_D192_ED03u64;
        for _ in 0..32 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let offset = state % long_len;
            let position = index.offset_to_line(offset).unwrap().unwrap();
            assert_eq!(position.line, 0);
            assert_eq!(position.line_start, 0);
            assert_eq!(position.offset, offset);
        }
        assert!(matches!(
            index.line_text(0, 64),
            Err(LineIndexError::BudgetExceeded {
                requested,
                max: 64,
            }) if requested == long_len
        ));

        // Bounded copy succeeds for a small range across a chunk boundary.
        let small = index.read_bytes(long_len - 8, long_len + 2, 64).unwrap();
        assert_eq!(&small[..8], unit.as_bytes());
        assert_eq!(&small[8..], b"\r\n");
        assert!(index.is_char_boundary(long_len).unwrap());
        assert!(index.is_char_boundary(long_len + 2).unwrap());
        // Byte 2 starts 'é'; byte 3 is its continuation byte.
        assert!(index.is_char_boundary(2).unwrap());
        assert!(!index.is_char_boundary(3).unwrap());
        assert!(matches!(
            index.read_bytes(0, long_len + 1, 32),
            Err(LineIndexError::BudgetExceeded {
                requested,
                max: 32,
            }) if requested == long_len + 1
        ));

        eprintln!(
            "t087 long line: {} bytes in {} progress events, {} anchors, peak estimate {} bytes, RSS before/after {:?}/{:?}",
            progress.bytes_scanned,
            events.len(),
            progress.anchors,
            progress.peak_memory_bytes,
            rss_before,
            rss_after
        );
    }

    #[test]
    fn t087_anchor_budget_thins_and_keeps_random_lookups_correct() {
        let scratch = Scratch::new("budget");
        let path = scratch.path("many-lines.txt");
        let mut text = String::new();
        for index in 0..3000usize {
            text.push_str(&format!("line {index:04} café {}\r\n", index % 97));
        }
        text.push_str("last-ü🦀");
        let bytes = text.as_bytes();
        fs::write(&path, bytes).unwrap();
        let starts = reference_line_starts(bytes);
        let config = LineIndexConfig::default()
            .with_line_stride(1)
            .with_byte_stride(8)
            .with_read_bytes(64)
            .with_max_anchors(6)
            .with_progress_step_bytes(31);
        let mut index = LineIndex::open_config(&path, config).unwrap();
        index.index_to_eof().unwrap();
        assert_eq!(index.line_count(), Some(starts.len() as u64));
        assert!(index.anchors().len() <= config.max_anchors);
        assert!(index.anchors().len() >= 2);
        for line in (0..starts.len() as u64).step_by(97) {
            assert_eq!(
                index.line_span(line).unwrap().unwrap(),
                reference_span(bytes, &starts, line).unwrap()
            );
        }

        let mut state = 0x1234_5678_9ABC_DEF0u64;
        for _ in 0..300 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let line = state % starts.len() as u64;
            assert_eq!(
                index.line_span(line).unwrap().unwrap(),
                reference_span(bytes, &starts, line).unwrap()
            );
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let offset = state % (bytes.len() as u64 + 1);
            assert_eq!(
                index.offset_to_line(offset).unwrap(),
                Some(reference_position(&starts, offset))
            );
        }
    }

    #[test]
    fn t087_live_changes_reject_stale_lookups_and_reopen_retries() {
        let scratch = Scratch::new("stale");
        let path = scratch.path("live.txt");
        let original = "one\r\ntwo\nthree\rfour";
        fs::write(&path, original).unwrap();
        let config = LineIndexConfig::default()
            .with_line_stride(2)
            .with_byte_stride(5)
            .with_read_bytes(8)
            .with_progress_step_bytes(5);
        let mut index = LineIndex::open_config(&path, config).unwrap();
        index.advance(8).unwrap();
        assert!(!index.is_complete());

        // Truncate between windows: the next incremental step rejects stale
        // bytes instead of continuing with the old descriptor layout.
        let truncated = b"one\n";
        {
            let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_len(truncated.len() as u64).unwrap();
            file.write_all(truncated).unwrap();
            file.sync_all().unwrap();
        }
        let error = index.advance(8).unwrap_err();
        assert!(error.is_stale(), "unexpected error: {error}");
        assert!(!index.is_complete());

        // Reopen adopts the truncated version and resets progress; retry works.
        index.reopen().unwrap();
        assert_eq!(index.progress().bytes_scanned, 0);
        index.index_to_eof().unwrap();
        let truncated_starts = reference_line_starts(truncated);
        assert_lookups_match(&index, truncated, &truncated_starts);

        // Atomic replacement invalidates cached results even when only anchors
        // would have been needed to answer the lookup.
        let replacement = scratch.path("live.new");
        let fresh = b"fresh\r\nfile\r\nwith-no-final";
        fs::write(&replacement, fresh).unwrap();
        fs::rename(&replacement, &path).unwrap();
        let error = index.line_span(0).unwrap_err();
        assert!(error.is_stale(), "stale line lookup must fail: {error}");
        let error = index.offset_to_line(2).unwrap_err();
        assert!(error.is_stale(), "stale offset lookup must fail: {error}");

        index.reopen().unwrap();
        index.index_to_eof().unwrap();
        let fresh_starts = reference_line_starts(fresh);
        assert_lookups_match(&index, fresh, &fresh_starts);

        // Removal rejects results, and a failed reopen leaves the old handle
        // intact for the caller to report or retry later.
        let baseline_len = index.file_len();
        fs::remove_file(&path).unwrap();
        assert!(index.verify_unchanged().unwrap_err().is_stale());
        assert!(index.reopen().is_err());
        assert_eq!(index.file_len(), baseline_len);
        assert!(index.line_span(0).unwrap_err().is_stale());
    }

    #[test]
    fn t087_cancellable_lookup_and_line_copy_budget() {
        let scratch = Scratch::new("cancel-lookup");
        let path = scratch.path("lookup.txt");
        let text = "zero\r\né🦀\r\nno-final";
        fs::write(&path, text).unwrap();
        let mut index =
            LineIndex::open_config(&path, LineIndexConfig::default().with_read_bytes(2)).unwrap();
        index.index_to_eof().unwrap();

        let flag = CancelFlag::new();
        let cancel = flag.as_closure();
        assert_eq!(
            index
                .line_span_cancellable(1, cancel)
                .unwrap()
                .unwrap()
                .content_range(),
            6..12
        );
        assert!(matches!(
            index.line_span_cancellable(1, || true),
            Err(LineIndexError::Cancelled)
        ));
        assert!(matches!(
            index.offset_to_line_cancellable(7, || true),
            Err(LineIndexError::Cancelled)
        ));
        flag.cancel();
        assert!(flag.is_cancelled());
        flag.reset();
        assert!(!flag.is_cancelled());

        assert_eq!(index.line_text(0, 4).unwrap().unwrap(), "zero".to_owned());
        assert!(matches!(
            index.line_text(1, 3),
            Err(LineIndexError::BudgetExceeded {
                requested: 6,
                max: 3,
            })
        ));
        assert_eq!(index.line_text(1, 64).unwrap().unwrap(), "é🦀".to_owned());
        assert!(index.line_text(3, 64).unwrap().is_none());
        let file_len = text.len() as u64;
        assert!(matches!(
            index.read_bytes(0, file_len + 1, 64),
            Err(LineIndexError::OutOfOffset {
                offset,
                file_len: actual_len,
            }) if offset == file_len + 1 && actual_len == file_len
        ));
    }

    #[test]
    fn t087_path_helper_is_visible_for_reference_fixture() {
        // Keep a small direct check on the raw-helper path for fixtures.
        let starts = reference_line_starts(b"a\r\nb\rc\n");
        assert_eq!(starts, vec![0, 3, 5, 7]);
        assert_eq!(
            reference_span(b"a\r\nb\rc\n", &starts, 1).unwrap(),
            LineSpan {
                line: 1,
                start: 3,
                content_end: 4,
                end: 5,
            }
        );
    }
}
