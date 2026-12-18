//! Virtualized, read-only viewer for large files (T089).
//!
//! Large files must never be copied into a `GtkTextBuffer` or into the
//! recovery journal. This module keeps the editable [`crate::SourceEngine`]
//! path unchanged for ordinary files and exposes a separate read-only path:
//!
//! * [`LargeFileDocument`] is the GTK-independent model. It wraps the verified
//!   [`rustpad_storage::line_index::LineIndex`] and its bounded
//!   [`rustpad_storage::windows::WindowedFile`], keeps only a small rendered
//!   viewport (visible lines plus a configurable margin), performs bounded
//!   windowed reads, supports line jumps and scrolling, and stores selections
//!   as original file byte offsets so copying across a read-window boundary is
//!   exact. Every cached viewport is reused only after the source version has
//!   been verified unchanged; a truncation, append, rewrite or replacement
//!   rejects stale line, viewport and selection results.
//! * [`LargeFileViewer`] is the GTK 4 read-only widget. It owns two
//!   `GtkTextView`s (line numbers and the visible text) whose buffers hold only
//!   the current visible lines, a virtual vertical scrollbar, and a status
//!   label that always states the read-only mode and the visible resource
//!   budgets. GTK objects are created and updated on the main thread only.
//!   Incremental indexing is bounded per main-loop tick by
//!   [`LargeViewConfig::index_step_bytes`] and per viewport render by
//!   [`LargeViewConfig::render_index_budget_bytes`].
//!
//! Memory is bounded by bytes as well as by line count:
//!
//! * indexing anchors and bounded working reads are capped by the storage
//!   index configuration ([`LargeViewBudget::max_anchors`], read/window sizes);
//! * each rendered line is capped at
//!   [`LargeViewConfig::max_render_line_bytes`]; a multi-megabyte line is shown
//!   as a truncated prefix with a `truncated` flag instead of allocating the
//!   entire line;
//! * a copy is refused before reading when its byte range exceeds
//!   [`LargeViewConfig::max_copy_bytes`].
//!
//! The viewer is strictly read-only: it has no editing or undo surface and
//! [`LargeFileDocument::journal_text`] always returns `None`, so a large file
//! can never be persisted as a full journal draft.
//!
//! ## Supported user actions
//!
//! * Scroll by lines or pages ([`LargeFileDocument::scroll_lines`],
//!   [`LargeFileDocument::scroll_pages`], [`LargeFileDocument::scroll_to_line`]).
//! * Jump directly to a zero-based line number
//!   ([`LargeFileDocument::jump_to_line`]); the index is built with bounded
//!   reads and cooperative cancellation when necessary.
//! * Select an arbitrary UTF-8 byte range in original file offsets
//!   ([`LargeFileDocument::select`]) and copy it exactly
//!   ([`LargeFileDocument::copy_selection`]). CRLF, lone CR, UTF-8 scalars
//!   crossing a read-window boundary and a missing final newline are read from
//!   the original bytes, never from a normalized display string.
//! * Cancel indexing or a jump with a
//!   [`CancelFlag`](rustpad_storage::line_index::CancelFlag) or any
//!   `FnMut() -> bool` closure.
//!
//! Regular small files continue to use [`crate::SourceEngine`]; switching a
//! tab back to a small file must simply drop the viewer and its index.

mod gtk_view;

pub use gtk_view::{IndexingEvent, LargeFileViewer};

use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};

use rustpad_storage::line_index::{
    IndexProgress, LineIndex, LineIndexConfig, LineIndexError, LineSpan, DEFAULT_READ_BYTES,
};
use rustpad_storage::windows::{SourceVersion, WindowConfig, MAX_WINDOW_BYTES};

/// Default number of lines treated as the visible viewport.
pub const DEFAULT_VIEWPORT_LINES: usize = 40;
/// Default number of extra lines retained above and below the viewport.
pub const DEFAULT_OVERSCAN_LINES: usize = 8;
/// Default bound for the rendered prefix of one line (32 KiB).
pub const DEFAULT_MAX_RENDER_LINE_BYTES: usize = 32 * 1024;
/// Default bound for one exact copy operation (8 MiB).
pub const DEFAULT_MAX_COPY_BYTES: usize = 8 * 1024 * 1024;
/// Default incremental indexing work per `index_step` (256 KiB).
pub const DEFAULT_INDEX_STEP_BYTES: u64 = 256 * 1024;
/// Default indexing work one viewport render may perform (1 MiB).
pub const DEFAULT_RENDER_INDEX_BUDGET_BYTES: u64 = 1024 * 1024;
/// Hard bound on configured viewport line count.
pub const MAX_VIEWPORT_LINES: usize = 10_000;
/// Hard bound on configured margin line count.
pub const MAX_OVERSCAN_LINES: usize = 1024;

/// Configuration and visible resource budgets for a large-file viewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LargeViewConfig {
    /// Bounded read window used by the live windowed file handle.
    pub window_bytes: usize,
    /// Number of lines displayed in one viewport.
    pub viewport_lines: usize,
    /// Number of extra lines retained above and below the viewport.
    pub overscan_lines: usize,
    /// Maximum bytes of one line that are decoded and rendered (32 KiB default).
    pub max_render_line_bytes: usize,
    /// Maximum bytes one copy operation may allocate (8 MiB default).
    pub max_copy_bytes: usize,
    /// Bounded work per incremental indexing call when no explicit budget is given.
    pub index_step_bytes: u64,
    /// Bounded indexing work one viewport render may spend before reporting
    /// [`LargeViewError::IndexIncomplete`].
    pub render_index_budget_bytes: u64,
    /// Sparse index strides, maximum anchor count and read window budget.
    pub index: LineIndexConfig,
}

impl Default for LargeViewConfig {
    fn default() -> Self {
        Self {
            window_bytes: rustpad_storage::windows::DEFAULT_WINDOW_BYTES,
            viewport_lines: DEFAULT_VIEWPORT_LINES,
            overscan_lines: DEFAULT_OVERSCAN_LINES,
            max_render_line_bytes: DEFAULT_MAX_RENDER_LINE_BYTES,
            max_copy_bytes: DEFAULT_MAX_COPY_BYTES,
            index_step_bytes: DEFAULT_INDEX_STEP_BYTES,
            render_index_budget_bytes: DEFAULT_RENDER_INDEX_BUDGET_BYTES,
            index: LineIndexConfig::default(),
        }
    }
}

impl LargeViewConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_window_bytes(mut self, window_bytes: usize) -> Self {
        self.window_bytes = window_bytes;
        self
    }

    pub fn with_viewport_lines(mut self, viewport_lines: usize) -> Self {
        self.viewport_lines = viewport_lines;
        self
    }

    pub fn with_overscan_lines(mut self, overscan_lines: usize) -> Self {
        self.overscan_lines = overscan_lines;
        self
    }

    pub fn with_max_render_line_bytes(mut self, max_render_line_bytes: usize) -> Self {
        self.max_render_line_bytes = max_render_line_bytes;
        self
    }

    pub fn with_max_copy_bytes(mut self, max_copy_bytes: usize) -> Self {
        self.max_copy_bytes = max_copy_bytes;
        self
    }

    pub fn with_index_step_bytes(mut self, index_step_bytes: u64) -> Self {
        self.index_step_bytes = index_step_bytes;
        self
    }

    pub fn with_render_index_budget_bytes(mut self, budget_bytes: u64) -> Self {
        self.render_index_budget_bytes = budget_bytes;
        self
    }

    pub fn with_index_config(mut self, index: LineIndexConfig) -> Self {
        self.index = index;
        self
    }

    /// Clamp line/viewport counts and the read window to hard maximums, make
    /// every byte budget positive, and clamp the index read size to the visible
    /// window budget, matching `LineIndex`.
    pub fn normalized(mut self) -> Self {
        self.window_bytes = self.window_bytes.clamp(1, MAX_WINDOW_BYTES);
        self.viewport_lines = self.viewport_lines.clamp(1, MAX_VIEWPORT_LINES);
        self.overscan_lines = self.overscan_lines.min(MAX_OVERSCAN_LINES);
        self.max_render_line_bytes = self.max_render_line_bytes.max(1);
        self.max_copy_bytes = self.max_copy_bytes.max(1);
        self.index_step_bytes = self.index_step_bytes.max(1);
        self.render_index_budget_bytes = self.render_index_budget_bytes.max(1);
        self.index.line_stride = self.index.line_stride.max(1);
        self.index.byte_stride = self.index.byte_stride.max(1);
        self.index.max_anchors = self.index.max_anchors.max(2);
        let read_bytes = if self.index.read_bytes == 0 {
            DEFAULT_READ_BYTES
        } else {
            self.index.read_bytes
        };
        self.index.read_bytes = read_bytes.min(self.window_bytes).max(1);
        if self.index.progress_step_bytes == 0 {
            self.index.progress_step_bytes = self.index.read_bytes as u64;
        }
        self
    }
}

/// Effective, visible resource budgets for one viewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LargeViewBudget {
    pub window_bytes: usize,
    pub viewport_lines: usize,
    pub overscan_lines: usize,
    /// Maximum number of rendered lines retained (visible plus both margins).
    pub retained_line_limit: usize,
    /// Upper bound on retained rendered bytes (line cap plus one separator).
    pub retained_byte_limit: usize,
    pub max_render_line_bytes: usize,
    pub max_copy_bytes: usize,
    pub index_step_bytes: u64,
    pub render_index_budget_bytes: u64,
    pub index_read_bytes: usize,
    pub max_anchors: usize,
    pub line_stride: u64,
    pub byte_stride: u64,
}

impl LargeViewBudget {
    /// Compact human-readable budget summary used in status labels.
    pub fn summary(&self) -> String {
        format!(
            "window {} · viewport {} + {}×2 lines · retained ≤ {} lines / {} · render line ≤ {} · copy ≤ {} · index step {} / render {} · anchors ≤ {}",
            format_bytes(self.window_bytes as u64),
            self.viewport_lines,
            self.overscan_lines,
            self.retained_line_limit,
            format_bytes(self.retained_byte_limit as u64),
            format_bytes(self.max_render_line_bytes as u64),
            format_bytes(self.max_copy_bytes as u64),
            format_bytes(self.index_step_bytes),
            format_bytes(self.render_index_budget_bytes),
            self.max_anchors,
        )
    }
}

/// Errors opening, indexing, navigating, selecting or copying in a large view.
#[derive(Debug)]
pub enum LargeViewError {
    /// Underlying bounded-window/index error (including stale source files).
    Index(LineIndexError),
    /// A render spent its per-call indexing budget before the requested lines
    /// were available. Caller should keep calling `index_step` (the GTK viewer
    /// continues on its next main-loop tick) and render again.
    IndexIncomplete {
        needed_line: u64,
        progress: IndexProgress,
        budget_bytes: u64,
    },
    /// Requested line does not exist in the file. `total_lines` is `0` only
    /// when a target beyond the maximum possible line count was rejected from
    /// the known file size before the exact line count was indexed.
    LineOutOfRange { line: u64, total_lines: u64 },
    /// Byte range is reversed or extends past the end of the file.
    InvalidSelectionRange { start: u64, end: u64, file_len: u64 },
    /// Selection boundary falls inside a multibyte UTF-8 scalar.
    InvalidSelectionBoundary { offset: u64 },
    /// Exact copy would exceed the configured byte budget.
    CopyBudgetExceeded { requested: u64, max: usize },
    /// Selected bytes are not valid UTF-8.
    InvalidUtf8 { offset: u64 },
    /// A bounded window returned fewer bytes than the indexed span declared.
    ShortRead {
        offset: u64,
        expected: u64,
        actual: usize,
    },
    /// The desktop clipboard did not accept the selected bytes.
    ClipboardUnavailable,
}

impl LargeViewError {
    /// True when the file changed underneath the viewer and a reload is needed.
    pub fn is_stale(&self) -> bool {
        matches!(self, LargeViewError::Index(error) if error.is_stale())
    }

    /// True when cooperative cancellation interrupted the operation.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, LargeViewError::Index(error) if error.is_cancelled())
    }

    /// True when more bounded indexing work is required before rendering.
    pub fn is_index_incomplete(&self) -> bool {
        matches!(self, LargeViewError::IndexIncomplete { .. })
    }
}

impl fmt::Display for LargeViewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LargeViewError::Index(error) => write!(f, "{error}"),
            LargeViewError::IndexIncomplete {
                needed_line,
                progress,
                budget_bytes,
            } => write!(
                f,
                "indexing has not reached line {} yet (scanned {}/{} bytes, budget {})",
                needed_line.saturating_add(1),
                progress.bytes_scanned,
                progress.total_bytes,
                format_bytes(*budget_bytes),
            ),
            LargeViewError::LineOutOfRange { line, total_lines } => {
                if *total_lines == 0 {
                    write!(f, "line {} is outside the file", line.saturating_add(1))
                } else {
                    write!(
                        f,
                        "line {} is outside the file ({} lines)",
                        line.saturating_add(1),
                        total_lines
                    )
                }
            }
            LargeViewError::InvalidSelectionRange {
                start,
                end,
                file_len,
            } => write!(
                f,
                "selection bytes {start}..{end} are invalid for a {file_len}-byte file"
            ),
            LargeViewError::InvalidSelectionBoundary { offset } => {
                write!(
                    f,
                    "selection offset {offset} is not a UTF-8 character boundary"
                )
            }
            LargeViewError::CopyBudgetExceeded { requested, max } => write!(
                f,
                "copying {requested} bytes would exceed the viewer copy budget of {max} bytes"
            ),
            LargeViewError::InvalidUtf8 { offset } => {
                write!(f, "selected bytes are not valid UTF-8 at byte {offset}")
            }
            LargeViewError::ShortRead {
                offset,
                expected,
                actual,
            } => write!(
                f,
                "short read at byte {offset}: expected {expected} bytes, got {actual}"
            ),
            LargeViewError::ClipboardUnavailable => {
                f.write_str("the desktop clipboard could not accept the selection")
            }
        }
    }
}

impl std::error::Error for LargeViewError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LargeViewError::Index(error) => Some(error),
            _ => None,
        }
    }
}

impl From<LineIndexError> for LargeViewError {
    fn from(error: LineIndexError) -> Self {
        Self::Index(error)
    }
}

impl From<rustpad_storage::windows::WindowError> for LargeViewError {
    fn from(error: rustpad_storage::windows::WindowError) -> Self {
        Self::Index(LineIndexError::Window(error))
    }
}

/// One line rendered for the retained viewport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedLine {
    /// Zero-based line number in the original file.
    pub line: u64,
    /// Original file byte offset of the line start.
    pub start: u64,
    /// Original file byte offset where line content ends (excluding terminator).
    pub content_end: u64,
    /// Original file byte offset of the line end including its terminator.
    pub end: u64,
    /// Exact UTF-8 prefix of the line content (bounded by the render budget).
    pub text: String,
    /// True when `text` is only a prefix of the original line content.
    pub truncated: bool,
}

impl RenderedLine {
    /// One-based line number for display.
    pub fn number(&self) -> u64 {
        self.line.saturating_add(1)
    }

    /// Original line content length in bytes (before truncation).
    pub fn content_len(&self) -> u64 {
        self.content_end.saturating_sub(self.start)
    }

    /// Original terminator length in bytes (`0`, `1` or `2`).
    pub fn terminator_len(&self) -> u64 {
        self.end.saturating_sub(self.content_end)
    }
}

/// Snapshot of one rendered viewport and its source version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewportSnapshot {
    pub path: PathBuf,
    /// Revision of the source file this snapshot was read from.
    pub source_version: SourceVersion,
    pub file_len: u64,
    /// Total line count once indexing reaches EOF, otherwise `None`.
    pub total_lines: Option<u64>,
    /// Top visible zero-based line.
    pub first_line: u64,
    /// Number of visible lines actually present in `lines` (without margins).
    pub visible_line_count: usize,
    /// Line range retained in `lines` (visible lines plus margins).
    pub render_range: Range<u64>,
    /// Rendered lines in original line order, bounded by the viewport budget.
    pub lines: Vec<RenderedLine>,
    pub index: IndexProgress,
    pub budget: LargeViewBudget,
}

impl ViewportSnapshot {
    /// Retained line numbers rendered in this snapshot (includes margins).
    pub fn rendered_end_line(&self) -> u64 {
        self.render_range.end
    }

    /// Exclusive end of the visible viewport.
    pub fn visible_end_line(&self) -> u64 {
        self.first_line
            .saturating_add(self.visible_line_count as u64)
    }

    /// Slice of `lines` containing only the visible viewport lines (no margins).
    pub fn visible_lines(&self) -> &[RenderedLine] {
        let offset = self.first_line.saturating_sub(self.render_range.start);
        let offset = usize::try_from(offset)
            .unwrap_or(self.lines.len())
            .min(self.lines.len());
        let count = self
            .visible_line_count
            .min(self.lines.len().saturating_sub(offset));
        &self.lines[offset..offset + count]
    }

    /// All retained lines including margins.
    pub fn rendered_lines(&self) -> &[RenderedLine] {
        &self.lines
    }
}

/// Visible status for the read-only large-file viewer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LargeViewStatus {
    pub path: PathBuf,
    pub read_only: bool,
    pub read_only_reason: String,
    pub file_len: u64,
    pub total_lines: Option<u64>,
    pub first_line: u64,
    /// Exclusive end of the visible viewport.
    pub visible_end_line: u64,
    pub render_range: Range<u64>,
    pub rendered_lines: usize,
    pub index: IndexProgress,
    pub budget: LargeViewBudget,
    pub selection: Option<Range<u64>>,
}

impl LargeViewStatus {
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Clearly labelled read-only status line for UI or tests.
    pub fn read_only_status(&self) -> String {
        format!("Read-only large-file viewer: {}", self.read_only_reason)
    }

    /// Complete one-line status including navigation position, indexing
    /// progress and visible resource budgets.
    pub fn status_text(&self) -> String {
        let lines = match self.total_lines {
            Some(total) => {
                let first = self.first_line.saturating_add(1).min(total.max(1));
                let end = self
                    .visible_end_line
                    .max(self.first_line)
                    .min(total.max(1))
                    .max(first);
                format!("lines {first}-{end} of {total}")
            }
            None => format!(
                "lines {}-{} (indexing)",
                self.first_line.saturating_add(1),
                self.visible_end_line.max(self.first_line.saturating_add(1))
            ),
        };
        let selection = match &self.selection {
            Some(range) => format!(" · selection {} B", range.end.saturating_sub(range.start)),
            None => String::new(),
        };
        format!(
            "Read-only large-file viewer · {} · {} · index {:.0}% ({}/{}) · render {} lines{selection} · {}",
            format_bytes(self.file_len),
            lines,
            self.index.percent(),
            self.index.bytes_scanned,
            self.index.total_bytes,
            self.rendered_lines,
            self.budget.summary(),
        )
    }

    pub fn budget_text(&self) -> String {
        self.budget.summary()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ViewportKey {
    first_line: u64,
    viewport_lines: usize,
    overscan_lines: usize,
    max_render_line_bytes: usize,
}

#[derive(Clone)]
struct CachedViewport {
    key: ViewportKey,
    source_version: SourceVersion,
    snapshot: ViewportSnapshot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingScroll {
    /// Previously committed top line, restored if this navigation fails.
    origin: u64,
    /// Go to Line style request: a past-EOF target is an error, not a clamp.
    exact: bool,
}

/// Virtualized read-only model for one large file.
///
/// All line and selection coordinates are original file byte offsets. The
/// model never retains a complete file copy: only one viewport of rendered
/// lines is kept, and all reads go through the bounded
/// [`rustpad_storage::windows::WindowedFile`] owned by the
/// [`LineIndex`].
pub struct LargeFileDocument {
    path: PathBuf,
    config: LargeViewConfig,
    index: LineIndex,
    first_line: u64,
    selection: Option<Range<u64>>,
    cache: Option<CachedViewport>,
    pending_scroll: Option<PendingScroll>,
}

impl fmt::Debug for LargeFileDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LargeFileDocument")
            .field("path", &self.path)
            .field("config", &self.config)
            .field("first_line", &self.first_line)
            .field("selection", &self.selection)
            .field("index", &self.index.progress())
            .finish()
    }
}

impl LargeFileDocument {
    /// Open `path` in the live, read-only large-file model. No full index is
    /// built yet: rendering uses bounded indexing work and `index_step` /
    /// `index_to_eof_cancellable` advance it explicitly.
    pub fn open(path: impl AsRef<Path>, config: LargeViewConfig) -> Result<Self, LargeViewError> {
        let config = config.normalized();
        let path_buf = path.as_ref().to_path_buf();
        let window = WindowConfig::live().with_window_bytes(config.window_bytes);
        let index = LineIndex::open_with_window_config(&path_buf, window, config.index)?;
        Ok(Self {
            path: path_buf,
            config,
            index,
            first_line: 0,
            selection: None,
            cache: None,
            pending_scroll: None,
        })
    }

    /// Open with [`LargeViewConfig::default`].
    pub fn open_default(path: impl AsRef<Path>) -> Result<Self, LargeViewError> {
        Self::open(path, LargeViewConfig::default())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn config(&self) -> &LargeViewConfig {
        &self.config
    }

    /// Effective, normalized budgets for display and tests.
    pub fn budget(&self) -> LargeViewBudget {
        let index = self.index.config();
        let retained_line_limit = self
            .config
            .viewport_lines
            .saturating_add(self.config.overscan_lines.saturating_mul(2));
        LargeViewBudget {
            window_bytes: self.config.window_bytes,
            viewport_lines: self.config.viewport_lines,
            overscan_lines: self.config.overscan_lines,
            retained_line_limit,
            retained_byte_limit: retained_line_limit
                .saturating_mul(self.config.max_render_line_bytes.saturating_add(1)),
            max_render_line_bytes: self.config.max_render_line_bytes,
            max_copy_bytes: self.config.max_copy_bytes,
            index_step_bytes: self.config.index_step_bytes,
            render_index_budget_bytes: self.config.render_index_budget_bytes,
            index_read_bytes: index.read_bytes,
            max_anchors: index.max_anchors,
            line_stride: index.line_stride,
            byte_stride: index.byte_stride,
        }
    }

    pub fn file_len(&self) -> u64 {
        self.index.file_len()
    }

    /// Source version the open descriptor and index belong to.
    pub fn source_version(&self) -> &SourceVersion {
        self.index.version()
    }

    pub fn is_read_only(&self) -> bool {
        true
    }

    /// The large-file viewer has no editing or undo surface.
    pub fn is_editable(&self) -> bool {
        false
    }

    pub fn read_only_reason(&self) -> &'static str {
        "large file (virtualized read-only viewer; editing and journal drafts are disabled)"
    }

    pub fn read_only_status(&self) -> String {
        format!("Read-only large-file viewer: {}", self.read_only_reason())
    }

    /// Large views are never persisted as a full journal draft.
    pub fn journal_text(&self) -> Option<String> {
        None
    }

    pub fn first_line(&self) -> u64 {
        self.first_line
    }

    pub fn total_lines(&self) -> Option<u64> {
        self.index.line_count()
    }

    pub fn index_progress(&self) -> IndexProgress {
        self.index.progress()
    }

    pub fn index_memory_bytes(&self) -> usize {
        self.index.memory_bytes()
    }

    pub fn peak_index_memory_bytes(&self) -> usize {
        self.index.peak_memory_bytes()
    }

    pub fn verify_unchanged(&self) -> Result<(), LargeViewError> {
        Ok(self.index.verify_unchanged()?)
    }

    /// Advance the sparse index by at most `max_bytes` (or the configured
    /// `index_step_bytes` when `None`). Progress is kept; stale file versions
    /// are rejected by `LineIndex`.
    pub fn index_step(&mut self, max_bytes: Option<u64>) -> Result<IndexProgress, LargeViewError> {
        let mut cancelled = || false;
        self.index_step_cancellable(max_bytes, &mut cancelled)
    }

    /// Cancellable bounded indexing step.
    pub fn index_step_cancellable<F>(
        &mut self,
        max_bytes: Option<u64>,
        cancelled: F,
    ) -> Result<IndexProgress, LargeViewError>
    where
        F: FnMut() -> bool,
    {
        let budget = max_bytes.unwrap_or(self.config.index_step_bytes).max(1);
        let result = self.index.advance_cancellable(budget, cancelled);
        self.cache = None;
        result.map_err(Into::into)
    }

    /// Build the full sparse index to EOF with bounded reads.
    pub fn index_to_eof(&mut self) -> Result<IndexProgress, LargeViewError> {
        let mut cancelled = || false;
        self.index_to_eof_cancellable(&mut cancelled)
    }

    /// Build the full sparse index to EOF with cooperative cancellation.
    pub fn index_to_eof_cancellable<F>(
        &mut self,
        cancelled: F,
    ) -> Result<IndexProgress, LargeViewError>
    where
        F: FnMut() -> bool,
    {
        let result = self.index.advance_cancellable(u64::MAX, cancelled);
        self.cache = None;
        result.map_err(Into::into)
    }

    /// Build the full sparse index with both cancellation and progress events.
    pub fn index_to_eof_with_progress<F, P>(
        &mut self,
        cancelled: F,
        on_progress: P,
    ) -> Result<IndexProgress, LargeViewError>
    where
        F: FnMut() -> bool,
        P: FnMut(IndexProgress),
    {
        let result = self
            .index
            .advance_with_progress(u64::MAX, cancelled, on_progress);
        self.cache = None;
        result.map_err(Into::into)
    }

    /// Incrementally index through an original file byte offset.
    pub fn index_through_offset_cancellable<F>(
        &mut self,
        end_offset: u64,
        cancelled: F,
    ) -> Result<IndexProgress, LargeViewError>
    where
        F: FnMut() -> bool,
    {
        let result = self
            .index
            .index_through_offset_cancellable(end_offset, cancelled);
        self.cache = None;
        result.map_err(Into::into)
    }

    /// Reopen the current path after an accepted reload. Selections are
    /// dropped because their original byte offsets may no longer exist.
    pub fn reopen(&mut self) -> Result<IndexProgress, LargeViewError> {
        let progress = self.index.reopen()?;
        self.cache = None;
        self.selection = None;
        self.pending_scroll = None;
        Ok(progress)
    }

    /// Line span lookup in original file byte offsets.
    pub fn line_span(&self, line: u64) -> Result<Option<LineSpan>, LargeViewError> {
        Ok(self.index.line_span(line)?)
    }

    /// Render the current viewport plus its bounded margins.
    pub fn render_viewport(&mut self) -> Result<ViewportSnapshot, LargeViewError> {
        let mut cancelled = || false;
        self.render_viewport_cancellable(&mut cancelled)
    }

    /// Cancellable render of the current viewport plus margins. The cached
    /// snapshot is reused only while `LineIndex` confirms the source version is
    /// unchanged; a changed/truncated/replaced file returns a stale error
    /// instead of old lines.
    pub fn render_viewport_cancellable<F>(
        &mut self,
        mut cancelled: F,
    ) -> Result<ViewportSnapshot, LargeViewError>
    where
        F: FnMut() -> bool,
    {
        let result = self.render_viewport_cancellable_inner(&mut cancelled);
        match result {
            Ok(snapshot) => {
                self.pending_scroll = None;
                Ok(snapshot)
            }
            Err(error) => {
                if !error.is_index_incomplete() {
                    self.restore_pending_scroll();
                }
                Err(error)
            }
        }
    }

    fn render_viewport_cancellable_inner<F>(
        &mut self,
        cancelled: &mut F,
    ) -> Result<ViewportSnapshot, LargeViewError>
    where
        F: FnMut() -> bool,
    {
        if cancelled() {
            return Err(LineIndexError::Cancelled.into());
        }
        self.index.verify_unchanged()?;
        let key = ViewportKey {
            first_line: self.first_line,
            viewport_lines: self.config.viewport_lines,
            overscan_lines: self.config.overscan_lines,
            max_render_line_bytes: self.config.max_render_line_bytes,
        };
        if let Some(cache) = &self.cache {
            if cache.key == key {
                match self.index.verify_unchanged() {
                    Ok(()) if *self.index.version() == cache.source_version => {
                        return Ok(cache.snapshot.clone());
                    }
                    Ok(()) => {
                        self.cache = None;
                    }
                    Err(error) => {
                        self.cache = None;
                        return Err(error.into());
                    }
                }
            }
        }
        let snapshot = self.build_viewport(cancelled)?;
        self.first_line = snapshot.first_line;
        self.cache = Some(CachedViewport {
            key: ViewportKey {
                first_line: snapshot.first_line,
                viewport_lines: self.config.viewport_lines,
                overscan_lines: self.config.overscan_lines,
                max_render_line_bytes: self.config.max_render_line_bytes,
            },
            source_version: snapshot.source_version.clone(),
            snapshot: snapshot.clone(),
        });
        Ok(snapshot)
    }

    fn restore_pending_scroll(&mut self) {
        if let Some(pending) = self.pending_scroll.take() {
            self.first_line = pending.origin;
        }
    }

    /// Resolve the requested top line against the line count when known.
    /// An exact navigation (Go to Line) past EOF is an error and restores the
    /// prior location; scrolling keeps its historical clamp behaviour.
    fn resolve_first_line(&mut self, requested: u64) -> Result<u64, LargeViewError> {
        if let Some(total) = self.index.line_count() {
            if requested >= total {
                if self.pending_scroll.is_some_and(|pending| pending.exact) {
                    self.restore_pending_scroll();
                    self.cache = None;
                    return Err(LargeViewError::LineOutOfRange {
                        line: requested,
                        total_lines: total,
                    });
                }
                return Ok(clamp_line(requested, total));
            }
            return Ok(requested);
        }
        if requested > self.index.file_len()
            && self.pending_scroll.is_some_and(|pending| pending.exact)
        {
            self.restore_pending_scroll();
            self.cache = None;
            return Err(LargeViewError::LineOutOfRange {
                line: requested,
                total_lines: 0,
            });
        }
        Ok(requested)
    }

    fn build_viewport<F>(&mut self, cancelled: &mut F) -> Result<ViewportSnapshot, LargeViewError>
    where
        F: FnMut() -> bool,
    {
        self.index.verify_unchanged()?;
        let requested = self.first_line;
        let mut first = self.resolve_first_line(requested)?;
        let viewport = self.config.viewport_lines as u64;
        let overscan = self.config.overscan_lines as u64;
        let mut preliminary_end = first.saturating_add(viewport).saturating_add(overscan);
        if let Some(total) = self.index.line_count() {
            preliminary_end = preliminary_end.min(total);
        }
        let needed_last = preliminary_end.saturating_sub(1);
        self.ensure_lines_ready(needed_last, cancelled)?;
        first = self.resolve_first_line(requested)?;
        let render_start = first.saturating_sub(overscan);
        let mut render_end = first.saturating_add(viewport).saturating_add(overscan);
        if let Some(total) = self.index.line_count() {
            render_end = render_end.min(total);
        }
        if render_end <= render_start {
            render_end = render_start.saturating_add(1);
        }
        let count = usize::try_from(render_end.saturating_sub(render_start)).map_err(|_| {
            LargeViewError::LineOutOfRange {
                line: render_end,
                total_lines: render_start,
            }
        })?;
        let spans = self
            .index
            .line_spans_cancellable(render_start, count, &mut *cancelled)?;
        let mut lines = Vec::with_capacity(spans.len());
        for span in spans {
            if cancelled() {
                return Err(LineIndexError::Cancelled.into());
            }
            lines.push(self.render_line(span, cancelled)?);
        }
        self.index.verify_unchanged()?;
        let total_lines = self.index.line_count();
        let visible_end = first.saturating_add(viewport);
        let visible_end = total_lines.map_or(visible_end, |total| visible_end.min(total));
        let mut visible_line_count =
            usize::try_from(visible_end.saturating_sub(first)).unwrap_or(0);
        let line_offset = usize::try_from(first.saturating_sub(render_start)).unwrap_or(0);
        visible_line_count = visible_line_count.min(lines.len().saturating_sub(line_offset));
        Ok(ViewportSnapshot {
            path: self.path.clone(),
            source_version: self.index.version().clone(),
            file_len: self.index.file_len(),
            total_lines,
            first_line: first,
            visible_line_count,
            render_range: render_start..render_end,
            lines,
            index: self.index.progress(),
            budget: self.budget(),
        })
    }

    fn render_line<F>(
        &self,
        span: LineSpan,
        cancelled: &mut F,
    ) -> Result<RenderedLine, LargeViewError>
    where
        F: FnMut() -> bool,
    {
        if cancelled() {
            return Err(LineIndexError::Cancelled.into());
        }
        let cap = self.config.max_render_line_bytes;
        let content_len = span.content_len();
        let take = content_len.min(cap as u64);
        let bytes = self.index.read_bytes(span.start, span.start + take, cap)?;
        if bytes.len() as u64 != take {
            return Err(LargeViewError::ShortRead {
                offset: span.start,
                expected: take,
                actual: bytes.len(),
            });
        }
        let truncated = content_len > take;
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text.to_owned(),
            Err(error) if truncated && error.error_len().is_none() => {
                let valid = error.valid_up_to();
                std::str::from_utf8(&bytes[..valid])
                    .map(str::to_owned)
                    .map_err(|_| LargeViewError::InvalidUtf8 {
                        offset: span.start + valid as u64,
                    })?
            }
            Err(error) => {
                return Err(LineIndexError::InvalidUtf8 {
                    offset: span.start + error.valid_up_to() as u64,
                }
                .into());
            }
        };
        Ok(RenderedLine {
            line: span.line,
            start: span.start,
            content_end: span.content_end,
            end: span.end,
            text,
            truncated,
        })
    }

    /// Ensure the index has scanned through the terminator of `last_line` (or
    /// reached EOF), spending at most `render_index_budget_bytes` in bounded
    /// steps. Cancellation preserves progress.
    fn ensure_lines_ready<F>(
        &mut self,
        last_line: u64,
        cancelled: &mut F,
    ) -> Result<(), LargeViewError>
    where
        F: FnMut() -> bool,
    {
        let budget = self.config.render_index_budget_bytes.max(1);
        let mut spent = 0u64;
        loop {
            if cancelled() {
                return Err(LineIndexError::Cancelled.into());
            }
            let progress = self.index.progress();
            if progress.complete {
                return Ok(());
            }
            // `lines_seen` includes the still-open current line; one more is
            // needed so `last_line` is complete and its span is anchored.
            let completed_lines = progress.lines_seen.saturating_sub(1);
            if completed_lines > last_line {
                return Ok(());
            }
            if spent >= budget {
                return Err(LargeViewError::IndexIncomplete {
                    needed_line: last_line,
                    progress,
                    budget_bytes: budget,
                });
            }
            let remaining = budget - spent;
            let step = remaining.min(self.config.index_step_bytes.max(1)).max(1);
            let before = progress.bytes_scanned;
            let after = self.index.advance_cancellable(step, &mut *cancelled)?;
            self.cache = None;
            spent = spent.saturating_add(after.bytes_scanned.saturating_sub(before));
            if after.bytes_scanned == before && !after.complete {
                return Err(LargeViewError::IndexIncomplete {
                    needed_line: last_line,
                    progress: after,
                    budget_bytes: budget,
                });
            }
        }
    }

    /// Scroll the viewport by a signed number of lines. Scrolling clamps at
    /// line zero and at the last line once the line count is known; past EOF
    /// while indexing, bounded indexing reveals the actual line count.
    pub fn scroll_lines(&mut self, delta: i64) -> Result<ViewportSnapshot, LargeViewError> {
        let mut target = if delta >= 0 {
            self.first_line.saturating_add(delta as u64)
        } else {
            self.first_line.saturating_sub(delta.unsigned_abs())
        };
        if let Some(total) = self.index.line_count() {
            target = target.min(total.saturating_sub(1));
        }
        self.navigate_to_line(target, false)
    }

    /// Scroll by whole viewport pages (negative scrolls up).
    pub fn scroll_pages(&mut self, pages: i64) -> Result<ViewportSnapshot, LargeViewError> {
        let delta = pages.saturating_mul(self.config.viewport_lines as i64);
        self.scroll_lines(delta)
    }

    fn validate_line_target(&self, line: u64) -> Result<(), LargeViewError> {
        if let Some(total) = self.index.line_count() {
            if line >= total {
                return Err(LargeViewError::LineOutOfRange {
                    line,
                    total_lines: total,
                });
            }
        } else if line > self.index.file_len() {
            return Err(LargeViewError::LineOutOfRange {
                line,
                total_lines: 0,
            });
        }
        Ok(())
    }

    fn navigate_to_line(
        &mut self,
        line: u64,
        exact: bool,
    ) -> Result<ViewportSnapshot, LargeViewError> {
        self.index.verify_unchanged()?;
        let mut target = line;
        if exact {
            self.validate_line_target(target)?;
        } else {
            // A zero-based line can never exceed the file length (the worst
            // case is a file made only of line breaks).
            let file_len = self.index.file_len();
            if target > file_len {
                target = file_len;
            }
            if let Some(total) = self.index.line_count() {
                target = clamp_line(target, total);
            }
        }
        let origin = self
            .pending_scroll
            .map_or(self.first_line, |pending| pending.origin);
        self.pending_scroll = Some(PendingScroll { origin, exact });
        self.first_line = target;
        self.render_viewport()
    }

    /// Move the viewport to an existing line using at most the configured
    /// render indexing budget. If the index has not reached that line yet,
    /// returns [`LargeViewError::IndexIncomplete`] and keeps the requested line
    /// as the viewport top for the next render after more indexing. A line past
    /// EOF is reported as an error (including when it is only discovered at
    /// EOF while indexing) and leaves the previous location intact.
    pub fn scroll_to_line(&mut self, line: u64) -> Result<ViewportSnapshot, LargeViewError> {
        self.navigate_to_line(line, true)
    }

    /// Jump to a zero-based line anywhere in the file. The sparse index is
    /// completed with bounded reads first when the line count/anchors are not
    /// known yet, so a jump near the end of a large file is exact. Use
    /// [`Self::jump_to_line_cancellable`] to cancel the indexing work.
    pub fn jump_to_line(&mut self, line: u64) -> Result<ViewportSnapshot, LargeViewError> {
        let mut cancelled = || false;
        self.jump_to_line_cancellable(line, &mut cancelled)
    }

    /// Cancellable line jump. Cancellation preserves partial index progress and
    /// leaves the previous viewport top (unless the jump already resolved).
    pub fn jump_to_line_cancellable<F>(
        &mut self,
        line: u64,
        mut cancelled: F,
    ) -> Result<ViewportSnapshot, LargeViewError>
    where
        F: FnMut() -> bool,
    {
        self.index.verify_unchanged()?;
        self.validate_line_target(line)?;
        if !self.index.is_complete() {
            let result = self.index.advance_cancellable(u64::MAX, &mut cancelled);
            self.cache = None;
            result?;
        }
        let total = self.index.line_count().unwrap_or(1);
        if line >= total {
            return Err(LargeViewError::LineOutOfRange {
                line,
                total_lines: total,
            });
        }
        let origin = self
            .pending_scroll
            .map_or(self.first_line, |pending| pending.origin);
        self.pending_scroll = None;
        self.first_line = line;
        self.cache = None;
        match self.render_viewport_cancellable(cancelled) {
            Ok(snapshot) => Ok(snapshot),
            Err(error) => {
                self.first_line = origin;
                self.cache = None;
                Err(error)
            }
        }
    }

    /// Select a non-empty UTF-8 byte range in original file offsets. Both
    /// boundaries must fall on UTF-8 scalar boundaries; an empty range clears
    /// the selection. The selection does not load the selected text, so it may
    /// span lines far outside the rendered viewport and read-window boundaries.
    pub fn select(&mut self, range: Range<u64>) -> Result<(), LargeViewError> {
        let mut cancelled = || false;
        self.select_cancellable(range, &mut cancelled)
    }

    /// Cancellable selection update.
    pub fn select_cancellable<F>(
        &mut self,
        range: Range<u64>,
        mut cancelled: F,
    ) -> Result<(), LargeViewError>
    where
        F: FnMut() -> bool,
    {
        if cancelled() {
            return Err(LineIndexError::Cancelled.into());
        }
        self.index.verify_unchanged()?;
        let file_len = self.index.file_len();
        if range.start > range.end || range.end > file_len {
            return Err(LargeViewError::InvalidSelectionRange {
                start: range.start,
                end: range.end,
                file_len,
            });
        }
        if range.start == range.end {
            self.selection = None;
            return Ok(());
        }
        if cancelled() {
            return Err(LineIndexError::Cancelled.into());
        }
        if !self.index.is_char_boundary(range.start)? {
            return Err(LargeViewError::InvalidSelectionBoundary {
                offset: range.start,
            });
        }
        if cancelled() {
            return Err(LineIndexError::Cancelled.into());
        }
        if !self.index.is_char_boundary(range.end)? {
            return Err(LargeViewError::InvalidSelectionBoundary { offset: range.end });
        }
        if cancelled() {
            return Err(LineIndexError::Cancelled.into());
        }
        self.selection = Some(range);
        Ok(())
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    pub fn selection(&self) -> Option<Range<u64>> {
        self.selection.clone()
    }

    /// Exact text of the current selection in original file offsets, including
    /// original CRLF/CR/LF terminators and no invented final newline.
    pub fn selection_text(&self) -> Result<Option<String>, LargeViewError> {
        let Some(range) = self.selection.clone() else {
            return Ok(None);
        };
        self.text_range(range.start, range.end).map(Some)
    }

    /// Alias for [`Self::selection_text`] used by the GTK viewer's copy path.
    pub fn copy_selection(&self) -> Result<Option<String>, LargeViewError> {
        self.selection_text()
    }

    /// Copy an arbitrary original-file byte range with an explicit byte budget.
    /// UTF-8 boundaries are verified before reading, and reads are performed in
    /// bounded windows; a range over the copy budget is rejected before any
    /// allocation or read.
    pub fn text_range(&self, start: u64, end: u64) -> Result<String, LargeViewError> {
        self.index.verify_unchanged()?;
        let file_len = self.index.file_len();
        if start > end || end > file_len {
            return Err(LargeViewError::InvalidSelectionRange {
                start,
                end,
                file_len,
            });
        }
        if start == end {
            return Ok(String::new());
        }
        if !self.index.is_char_boundary(start)? {
            return Err(LargeViewError::InvalidSelectionBoundary { offset: start });
        }
        if !self.index.is_char_boundary(end)? {
            return Err(LargeViewError::InvalidSelectionBoundary { offset: end });
        }
        let requested = end - start;
        if requested > self.config.max_copy_bytes as u64 {
            return Err(LargeViewError::CopyBudgetExceeded {
                requested,
                max: self.config.max_copy_bytes,
            });
        }
        let bytes = self
            .index
            .read_bytes(start, end, self.config.max_copy_bytes)?;
        String::from_utf8(bytes).map_err(|error| {
            let offset = start + error.utf8_error().valid_up_to() as u64;
            LargeViewError::InvalidUtf8 { offset }
        })
    }

    /// Current visible status (read-only reason, position, budgets, index
    /// progress and selection).
    pub fn status(&self) -> LargeViewStatus {
        let progress = self.index.progress();
        let total_lines = self.index.line_count();
        let first_line = self.first_line;
        let (render_range, rendered_lines) = match &self.cache {
            Some(cache) if cache.snapshot.first_line == first_line => (
                cache.snapshot.render_range.clone(),
                cache.snapshot.lines.len(),
            ),
            _ => {
                let overscan = self.config.overscan_lines as u64;
                let viewport = self.config.viewport_lines as u64;
                let start = first_line.saturating_sub(overscan);
                let mut end = first_line.saturating_add(viewport).saturating_add(overscan);
                if let Some(total) = total_lines {
                    end = end.min(total);
                }
                (start..end, 0)
            }
        };
        let visible_end = first_line.saturating_add(self.config.viewport_lines as u64);
        let visible_end = total_lines.map_or(visible_end, |total| visible_end.min(total));
        LargeViewStatus {
            path: self.path.clone(),
            read_only: true,
            read_only_reason: self.read_only_reason().to_owned(),
            file_len: self.index.file_len(),
            total_lines,
            first_line,
            visible_end_line: visible_end,
            render_range,
            rendered_lines,
            index: progress,
            budget: self.budget(),
            selection: self.selection.clone(),
        }
    }

    /// Short status line with read-only label and complete visible budgets.
    pub fn status_text(&self) -> String {
        self.status().status_text()
    }
}

fn clamp_line(line: u64, total_lines: u64) -> u64 {
    if total_lines == 0 {
        0
    } else {
        line.min(total_lines.saturating_sub(1))
    }
}

/// Human-readable byte size used in status and budget labels.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests;
