//! Cancellable, bounded-memory search over large UTF-8 files (T090).
//!
//! Files are opened through [`rustpad_storage::windows::WindowedFile`] with the
//! live access policy. No complete file copy is ever created: bytes are read in
//! bounded windows, decoded incrementally (including UTF-8 sequences split
//! across a window edge) and kept only in a rolling decoded buffer large enough
//! for the longest supported match, a preview context and one window. Every
//! match offset, line and preview refers to the **original file byte offset**;
//! even a multi-megabyte line is never loaded as one allocation.
//!
//! # Query model and documented limits
//!
//! Literal queries (`regex == false`) are fully supported, including
//! case-insensitive and whole-word matching. Empty literal queries match
//! nothing. A literal query is bounded by [`LargeSearchOptions::max_query_bytes`]
//! and its upper-bound match width (four bytes per scalar for case-insensitive
//! matching) must fit [`LargeSearchOptions::max_match_bytes`].
//!
//! Regular-expression queries (`regex == true`) use the same PCRE2 backend and
//! query flags as normal RustPad search, but only a streaming-safe subset is
//! accepted:
//!
//! * literals, `.`, character classes (including POSIX classes), groups
//!   (capturing, non-capturing, named) and alternation;
//! * zero-width anchors and boundaries that need only one adjacent character or
//!   file edge (`^`, `$`, `\A`, `\z`, `\Z`, `\b`, `\B`), with optional
//!   `(?i)`, `(?m)` and `(?s)` inline flags;
//! * classes and escapes (`\d`, `\w`, `\s`, Unicode properties, hex/octal)
//!   with an upper bound of one Unicode scalar (at most four bytes);
//! * bounded quantifiers `?`, `{m}` and `{m,n}`.
//!
//! Patterns that are rejected with [`LargeSearchError::UnsupportedQuery`]
//! (always with a human-readable reason, never silently simplified) are:
//!
//! * unbounded quantifiers (`*`, `+`, `{m,}`), because a match could span an
//!   arbitrary amount of a large file;
//! * lookaround (`(?=...)`, `(?!...)`, `(?<=...)`, `(?<!...)`), atomic groups,
//!   branch reset, conditionals, recursion, backtracking verbs, `\K`, `\G`,
//!   `\R`, `\N`, `\X`, backreferences and unsupported inline flags such as `x`;
//! * patterns that can match empty text (minimum width zero);
//! * patterns whose worst-case width exceeds
//!   [`LargeSearchOptions::max_match_bytes`], or whose source exceeds
//!   [`LargeSearchOptions::max_query_bytes`].
//!
//! Invalid PCRE2 syntax is reported as [`LargeSearchError::InvalidQuery`] with
//! the normal positioned diagnostic. Unsupported-query checks and compilation
//! happen before any file content is searched.
//!
//! # Progress, cancellation and staleness
//!
//! [`search_file`] streams [`LargeSearchEvent::Progress`] and bounded
//! [`LargeSearchEvent::Batch`] events. Cancellation is checked before and after
//! every read, event delivery and match batch, and inside literal/PCRE2
//! matching, so cancelling from another thread or from a callback stops the
//! search with [`LargeSearchError::Cancelled`]. A source change (truncation,
//! growth, replacement, removal or in-place rewrite) between windows is
//! rejected with [`LargeSearchError::FileChanged`]; the final result is also
//! verified against the opened version so stale hits are never reported as
//! complete. [`LargeSearchSummary::version`] and
//! [`LargeSearchResults::is_current`] let callers reject retained results after
//! the open file revision changes.
//!
//! `jump_to_match` navigation is available on the bounded
//! [`LargeSearchResults`] helper. Its retained hits are explicitly budgeted by
//! `max_retained_hits` and `max_retained_bytes`; when the budget is exceeded
//! `truncated` is set while streaming still reports the true total match count.

use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};

use rustpad_storage::windows::{
    FileChange, SourceVersion, WindowConfig, WindowError, WindowedFile,
    MAX_WINDOW_BYTES as STORAGE_MAX_WINDOW_BYTES,
};
use rustpad_storage::Encoding;

use crate::regex::CompiledRegex;
use crate::{literal, Cancellation, SearchError, SearchQuery};

#[cfg(test)]
mod tests;

/// Default bytes requested from the file per bounded window.
pub const DEFAULT_WINDOW_BYTES: usize = 64 * 1024;
/// Hard upper bound for one window read, matching the storage layer.
pub const MAX_WINDOW_BYTES: usize = STORAGE_MAX_WINDOW_BYTES;
/// Default number of hits delivered in one batch.
pub const DEFAULT_BATCH_SIZE: usize = 128;
/// Maximum number of hits accepted in one streamed batch.
pub const MAX_BATCH_SIZE: usize = 512;
/// Default maximum source size of a literal query or regular expression.
pub const DEFAULT_MAX_QUERY_BYTES: usize = 64 * 1024;
/// Default maximum worst-case byte width of one match.
pub const DEFAULT_MAX_MATCH_BYTES: u64 = 64 * 1024;
/// Default number of hits retained by [`LargeSearchResults`] for jumping.
pub const DEFAULT_MAX_RETAINED_HITS: usize = 10_000;
/// Default retained-hit memory budget for [`LargeSearchResults`].
pub const DEFAULT_MAX_RETAINED_BYTES: usize = 4 * 1024 * 1024;
/// Maximum scalars in one hit preview (including ellipses).
pub const PREVIEW_CHARS: usize = 160;

/// Context bytes kept on either side of the search frontier for boundary
/// rules and bounded previews. Four bytes per scalar covers any UTF-8 scalar.
const EDGE_CONTEXT_BYTES: usize = PREVIEW_CHARS * 4 + 8;

/// Visible limits and memory budgets for a large-file search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LargeSearchOptions {
    /// Maximum bytes read in one window (`1..=MAX_WINDOW_BYTES`).
    pub window_bytes: usize,
    /// Requested hits per batch (`1..=MAX_BATCH_SIZE` after clamping).
    pub batch_size: usize,
    /// Maximum byte length of the query text/pattern.
    pub max_query_bytes: usize,
    /// Maximum worst-case byte width of one match.
    pub max_match_bytes: u64,
    /// Maximum hits retained by [`LargeSearchResults`] for jumping.
    pub max_retained_hits: usize,
    /// Maximum estimated bytes of retained hits in [`LargeSearchResults`].
    pub max_retained_bytes: usize,
}

impl Default for LargeSearchOptions {
    fn default() -> Self {
        Self {
            window_bytes: DEFAULT_WINDOW_BYTES,
            batch_size: DEFAULT_BATCH_SIZE,
            max_query_bytes: DEFAULT_MAX_QUERY_BYTES,
            max_match_bytes: DEFAULT_MAX_MATCH_BYTES,
            max_retained_hits: DEFAULT_MAX_RETAINED_HITS,
            max_retained_bytes: DEFAULT_MAX_RETAINED_BYTES,
        }
    }
}

impl LargeSearchOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_window_bytes(mut self, window_bytes: usize) -> Self {
        self.window_bytes = window_bytes;
        self
    }

    pub fn with_batch_size(mut self, batch_size: usize) -> Self {
        self.batch_size = batch_size;
        self
    }

    pub fn with_max_query_bytes(mut self, max_query_bytes: usize) -> Self {
        self.max_query_bytes = max_query_bytes;
        self
    }

    pub fn with_max_match_bytes(mut self, max_match_bytes: u64) -> Self {
        self.max_match_bytes = max_match_bytes;
        self
    }

    pub fn with_max_retained_hits(mut self, max_retained_hits: usize) -> Self {
        self.max_retained_hits = max_retained_hits;
        self
    }

    pub fn with_max_retained_bytes(mut self, max_retained_bytes: usize) -> Self {
        self.max_retained_bytes = max_retained_bytes;
        self
    }

    pub fn effective_batch_size(&self) -> usize {
        self.batch_size.clamp(1, MAX_BATCH_SIZE)
    }

    /// Validate and normalize the option budgets.
    pub fn normalized(&self) -> Result<Self, LargeSearchError> {
        if self.window_bytes == 0 || self.window_bytes > MAX_WINDOW_BYTES {
            return Err(LargeSearchError::InvalidOptions(format!(
                "window size {} is outside the supported range 1..={MAX_WINDOW_BYTES}",
                self.window_bytes
            )));
        }
        if self.max_query_bytes == 0 {
            return Err(LargeSearchError::InvalidOptions(
                "max_query_bytes must be at least 1".into(),
            ));
        }
        if self.max_match_bytes == 0 {
            return Err(LargeSearchError::InvalidOptions(
                "max_match_bytes must be at least 1".into(),
            ));
        }
        Ok(Self {
            window_bytes: self.window_bytes,
            batch_size: self.effective_batch_size(),
            max_query_bytes: self.max_query_bytes,
            max_match_bytes: self.max_match_bytes,
            max_retained_hits: self.max_retained_hits,
            max_retained_bytes: self.max_retained_bytes,
        })
    }
}

/// One large-file search request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LargeSearchRequest {
    pub path: PathBuf,
    pub query: SearchQuery,
    pub options: LargeSearchOptions,
}

impl LargeSearchRequest {
    pub fn new(path: impl Into<PathBuf>, query: SearchQuery) -> Self {
        Self {
            path: path.into(),
            query,
            options: LargeSearchOptions::default(),
        }
    }

    pub fn with_options(mut self, options: LargeSearchOptions) -> Self {
        self.options = options;
        self
    }

    pub fn with_query(mut self, query: SearchQuery) -> Self {
        self.query = query;
        self
    }
}

/// One match in the original file. All offsets are half-open original file
/// byte offsets; `line` and `column` are one-based (columns count Unicode
/// scalars and CRLF counts as one line break, matching normal search hits).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LargeSearchHit {
    pub path: PathBuf,
    pub range: Range<u64>,
    pub line: u64,
    pub column: u64,
    /// Bounded single-line preview (at most [`PREVIEW_CHARS`] scalars).
    pub preview: String,
}

impl LargeSearchHit {
    pub fn start(&self) -> u64 {
        self.range.start
    }

    pub fn end(&self) -> u64 {
        self.range.end
    }

    pub fn contains_offset(&self, offset: u64) -> bool {
        self.range.start <= offset && offset < self.range.end
    }

    /// Zero-based line number, matching [`rustpad_storage::line_index::LineIndex`].
    pub fn line_index(&self) -> u64 {
        self.line.saturating_sub(1)
    }
}

/// Snapshot of streaming progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LargeSearchProgress {
    /// Content bytes read so far (after an optional UTF-8 BOM).
    pub bytes_scanned: u64,
    /// Total content bytes in the opened file version (after the BOM).
    pub total_bytes: u64,
    /// Bounded windows read so far.
    pub windows_read: usize,
    /// Matches found so far.
    pub matches: usize,
    /// Decoded buffer bytes currently retained.
    pub buffer_bytes: usize,
    /// Batches emitted so far.
    pub batches_emitted: usize,
}

impl LargeSearchProgress {
    pub fn fraction(&self) -> f64 {
        if self.total_bytes == 0 {
            1.0
        } else {
            (self.bytes_scanned as f64 / self.total_bytes as f64).clamp(0.0, 1.0)
        }
    }

    pub fn percent(&self) -> f64 {
        self.fraction() * 100.0
    }
}

/// Events delivered by a streaming search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LargeSearchEvent {
    Progress(LargeSearchProgress),
    /// A bounded batch of hits (`hits.len() <= MAX_BATCH_SIZE`).
    Batch {
        hits: Vec<LargeSearchHit>,
    },
}

/// Resource accounting and version of a completed search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LargeSearchSummary {
    pub path: PathBuf,
    /// Full file length in original bytes.
    pub file_len: u64,
    /// Byte offset where decoded content begins (3 for a UTF-8 BOM, else 0).
    pub content_start: u64,
    /// Detected encoding (only UTF-8 and UTF-8 BOM are supported).
    pub encoding: Encoding,
    /// Opened source version; compare before reusing hits or the viewer index.
    pub version: SourceVersion,
    /// Content bytes scanned (equals `file_len - content_start` on success).
    pub bytes_scanned: u64,
    /// Number of bounded windows read.
    pub windows_read: usize,
    /// Total matches found (even if retained results were truncated).
    pub matches: usize,
    /// Number of hit batches emitted.
    pub batches_emitted: usize,
    /// Largest decoded buffer retained at once.
    pub peak_buffer_bytes: usize,
    /// Largest batch emitted.
    pub peak_batch_hits: usize,
}

/// Bounded retained results with jump-to-match navigation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LargeSearchResults {
    pub summary: LargeSearchSummary,
    pub hits: Vec<LargeSearchHit>,
    /// True when matches existed beyond the configured retention budget.
    pub truncated: bool,
}

impl LargeSearchResults {
    /// Run a search and retain hits within the request's retention budgets.
    pub fn search(
        request: &LargeSearchRequest,
        cancel: &Cancellation,
    ) -> Result<Self, LargeSearchError> {
        let options = request.options.normalized()?;
        let mut hits = Vec::new();
        let mut retained_bytes = 0usize;
        let mut truncated = false;
        let summary = run_search_normalized(request, &options, cancel, &mut |event| {
            if let LargeSearchEvent::Batch { hits: batch } = event {
                for hit in batch {
                    let cost = retained_hit_cost(&hit);
                    let fits_count = hits.len() < options.max_retained_hits;
                    let fits_bytes = retained_bytes
                        .checked_add(cost)
                        .is_some_and(|next| next <= options.max_retained_bytes);
                    if !truncated && fits_count && fits_bytes {
                        retained_bytes += cost;
                        hits.push(hit);
                    } else {
                        truncated = true;
                    }
                }
            }
        })?;
        Ok(Self {
            summary,
            hits,
            truncated,
        })
    }

    pub fn len(&self) -> usize {
        self.hits.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hits.is_empty()
    }

    /// Jump directly to the retained match at `index`.
    pub fn jump_to_match(&self, index: usize) -> Option<&LargeSearchHit> {
        self.hits.get(index)
    }

    /// First retained match starting at or after `offset`.
    pub fn jump_to_offset(&self, offset: u64) -> Option<&LargeSearchHit> {
        self.hits.iter().find(|hit| hit.range.start >= offset)
    }

    /// Next retained match at or after `from`, optionally wrapping to the first.
    pub fn next_match(&self, from: u64, wrap: bool) -> Option<&LargeSearchHit> {
        match self.hits.iter().find(|hit| hit.range.start >= from) {
            Some(hit) => Some(hit),
            None if wrap => self.hits.first(),
            None => None,
        }
    }

    /// Previous retained match ending at or before `from`, optionally wrapping.
    pub fn previous_match(&self, from: u64, wrap: bool) -> Option<&LargeSearchHit> {
        match self.hits.iter().rev().find(|hit| hit.range.end <= from) {
            Some(hit) => Some(hit),
            None if wrap => self.hits.last(),
            None => None,
        }
    }

    /// True while the opened file revision still matches the search results.
    pub fn is_current(&self, current: &SourceVersion) -> bool {
        self.summary.version == *current
    }
}

/// Bytes charged against `max_retained_bytes` for one retained hit. Shared
/// with the application's incremental viewer search so both accounting paths
/// stay identical.
pub fn retained_hit_cost(hit: &LargeSearchHit) -> usize {
    std::mem::size_of::<LargeSearchHit>()
        .saturating_add(hit.preview.len())
        .saturating_add(hit.path.as_os_str().len())
}

/// Public description of the supported query model for one query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryModelInfo {
    pub regex: bool,
    pub pattern_bytes: usize,
    pub min_match_bytes: u64,
    pub max_match_bytes: u64,
}

impl QueryModelInfo {
    pub fn summary(&self) -> &'static str {
        if self.regex {
            "bounded regular expression (no unbounded quantifiers, lookaround, backreferences, verbs or empty matches)"
        } else {
            "literal text"
        }
    }
}

/// Validate a query against the documented large-file search model without
/// reading a file. Unsupported patterns return a reason.
pub fn check_query(
    query: &SearchQuery,
    options: &LargeSearchOptions,
) -> Result<QueryModelInfo, LargeSearchError> {
    let options = options.normalized()?;
    let plan = build_query_plan(query, &options)?;
    Ok(plan.info(query))
}

/// Errors from opening, querying or streaming a large-file search.
#[derive(Debug)]
pub enum LargeSearchError {
    /// Underlying bounded-window error.
    Window(WindowError),
    /// The source changed between windows; stale results must be discarded.
    FileChanged(FileChange),
    /// File bytes are not valid UTF-8 at the reported original byte offset.
    InvalidUtf8 {
        offset: u64,
    },
    /// UTF-16 and other non-UTF-8 encodings are not supported for large files.
    UnsupportedEncoding {
        encoding: Encoding,
        reason: String,
    },
    /// Invalid PCRE2 syntax (normal positioned diagnostic).
    InvalidQuery(String),
    /// Valid syntax outside the documented streaming query model/limits.
    UnsupportedQuery(String),
    /// Invalid search option value.
    InvalidOptions(String),
    /// Regular-expression work limit was exceeded.
    MatchLimit,
    Cancelled,
}

impl LargeSearchError {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    pub fn is_file_changed(&self) -> bool {
        matches!(
            self,
            Self::FileChanged(_) | Self::Window(WindowError::FileChanged(_))
        )
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::UnsupportedQuery(reason)
            | Self::InvalidQuery(reason)
            | Self::InvalidOptions(reason) => Some(reason.as_str()),
            Self::UnsupportedEncoding { reason, .. } => Some(reason.as_str()),
            _ => None,
        }
    }
}

impl fmt::Display for LargeSearchError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Window(error) => fmt::Display::fmt(error, out),
            Self::FileChanged(change) => write!(out, "Source file changed: {change}"),
            Self::InvalidUtf8 { offset } => write!(out, "Invalid UTF-8 at byte {offset}"),
            Self::UnsupportedEncoding { reason, .. } => out.write_str(reason),
            Self::InvalidQuery(message) => out.write_str(message),
            Self::UnsupportedQuery(reason) => {
                write!(out, "Unsupported search query: {reason}")
            }
            Self::InvalidOptions(reason) => write!(out, "Invalid search options: {reason}"),
            Self::MatchLimit => out.write_str("Regular expression exceeded its work limit"),
            Self::Cancelled => out.write_str("Search cancelled"),
        }
    }
}

impl std::error::Error for LargeSearchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Window(error) => Some(error),
            Self::FileChanged(_) => None,
            _ => None,
        }
    }
}

/// Stream a search over `request`, invoking `on_event` on the caller's thread.
pub fn run_search<F>(
    request: &LargeSearchRequest,
    cancel: &Cancellation,
    mut on_event: F,
) -> Result<LargeSearchSummary, LargeSearchError>
where
    F: FnMut(LargeSearchEvent),
{
    let options = request.options.normalized()?;
    run_search_normalized(request, &options, cancel, &mut on_event)
}

/// Convenience entry point with a path, query, options and event callback.
pub fn search_file<F>(
    path: impl AsRef<Path>,
    query: SearchQuery,
    options: LargeSearchOptions,
    cancel: &Cancellation,
    on_event: F,
) -> Result<LargeSearchSummary, LargeSearchError>
where
    F: FnMut(LargeSearchEvent),
{
    let request = LargeSearchRequest::new(path.as_ref(), query).with_options(options);
    run_search(&request, cancel, on_event)
}

/// Alias for [`search_file`].
pub fn search_large_file<F>(
    path: impl AsRef<Path>,
    query: SearchQuery,
    options: LargeSearchOptions,
    cancel: &Cancellation,
    on_event: F,
) -> Result<LargeSearchSummary, LargeSearchError>
where
    F: FnMut(LargeSearchEvent),
{
    search_file(path, query, options, cancel, on_event)
}

/// Convenience wrapper that returns bounded retained results (no callback).
pub fn search_results(
    request: &LargeSearchRequest,
    cancel: &Cancellation,
) -> Result<LargeSearchResults, LargeSearchError> {
    LargeSearchResults::search(request, cancel)
}

enum QueryPlan {
    Empty {
        regex: bool,
    },
    Literal {
        query: SearchQuery,
        max_match_bytes: u64,
    },
    Regex {
        compiled: CompiledRegex,
        max_match_bytes: u64,
        min_match_bytes: u64,
    },
}

impl QueryPlan {
    fn max_match_bytes(&self) -> u64 {
        match self {
            Self::Empty { .. } => 0,
            Self::Literal {
                max_match_bytes, ..
            }
            | Self::Regex {
                max_match_bytes, ..
            } => *max_match_bytes,
        }
    }

    fn info(&self, query: &SearchQuery) -> QueryModelInfo {
        match self {
            Self::Empty { regex } => QueryModelInfo {
                regex: *regex,
                pattern_bytes: query.text.len(),
                min_match_bytes: 0,
                max_match_bytes: 0,
            },
            Self::Literal {
                max_match_bytes, ..
            } => QueryModelInfo {
                regex: false,
                pattern_bytes: query.text.len(),
                min_match_bytes: query.text.len() as u64,
                max_match_bytes: *max_match_bytes,
            },
            Self::Regex {
                min_match_bytes,
                max_match_bytes,
                ..
            } => QueryModelInfo {
                regex: true,
                pattern_bytes: query.text.len(),
                min_match_bytes: *min_match_bytes,
                max_match_bytes: *max_match_bytes,
            },
        }
    }
}

fn build_query_plan(
    query: &SearchQuery,
    options: &LargeSearchOptions,
) -> Result<QueryPlan, LargeSearchError> {
    if query.text.is_empty() {
        return Ok(QueryPlan::Empty { regex: query.regex });
    }
    if query.text.len() > options.max_query_bytes {
        return Err(LargeSearchError::UnsupportedQuery(format!(
            "query is {} bytes, exceeding the supported limit of {} bytes",
            query.text.len(),
            options.max_query_bytes
        )));
    }
    if !query.regex {
        let max_match_bytes = if query.case_sensitive {
            query.text.len() as u64
        } else {
            (query.text.chars().count() as u64).saturating_mul(4)
        };
        if max_match_bytes > options.max_match_bytes {
            return Err(LargeSearchError::UnsupportedQuery(format!(
                "literal query can match up to {max_match_bytes} bytes, exceeding the supported match width of {} bytes",
                options.max_match_bytes
            )));
        }
        return Ok(QueryPlan::Literal {
            query: query.clone(),
            max_match_bytes,
        });
    }

    let compiled = CompiledRegex::compile(query).map_err(map_search_error)?;
    let width = analyze_regex(&query.text, !query.case_sensitive)?;
    if width.min == 0 {
        return Err(LargeSearchError::UnsupportedQuery(
            "regular expressions that can match empty text are not supported in streaming large-file search".into(),
        ));
    }
    if width.max > options.max_match_bytes {
        return Err(LargeSearchError::UnsupportedQuery(format!(
            "regular expression can match up to {} bytes, exceeding the supported match width of {} bytes",
            width.max, options.max_match_bytes
        )));
    }
    Ok(QueryPlan::Regex {
        compiled,
        max_match_bytes: width.max,
        min_match_bytes: width.min,
    })
}

fn check_cancel(cancel: &Cancellation) -> Result<(), LargeSearchError> {
    if cancel.is_cancelled() {
        Err(LargeSearchError::Cancelled)
    } else {
        Ok(())
    }
}

fn map_search_error(error: SearchError) -> LargeSearchError {
    match error {
        SearchError::Cancelled => LargeSearchError::Cancelled,
        SearchError::InvalidQuery(message) => LargeSearchError::InvalidQuery(message),
        SearchError::MatchLimit => LargeSearchError::MatchLimit,
        SearchError::InvalidScope => LargeSearchError::InvalidQuery("Invalid search scope".into()),
        SearchError::InvalidReplacement(message) => LargeSearchError::InvalidOptions(message),
    }
}

fn map_window_error(error: WindowError) -> LargeSearchError {
    match error {
        WindowError::FileChanged(change) => LargeSearchError::FileChanged(change),
        other => LargeSearchError::Window(other),
    }
}

fn run_search_normalized<F>(
    request: &LargeSearchRequest,
    options: &LargeSearchOptions,
    cancel: &Cancellation,
    on_event: &mut F,
) -> Result<LargeSearchSummary, LargeSearchError>
where
    F: FnMut(LargeSearchEvent),
{
    check_cancel(cancel)?;
    let plan = build_query_plan(&request.query, options)?;
    check_cancel(cancel)?;

    let config = WindowConfig::live().with_window_bytes(options.window_bytes);
    let windowed = WindowedFile::open_with(&request.path, config).map_err(map_window_error)?;
    let file_len = windowed.len();
    check_cancel(cancel)?;
    let (encoding, content_start) = detect_encoding(&windowed, cancel)?;
    let total_bytes = file_len.saturating_sub(content_start);

    let mut summary = LargeSearchSummary {
        path: request.path.clone(),
        file_len,
        content_start,
        encoding,
        version: windowed.version().clone(),
        bytes_scanned: 0,
        windows_read: 0,
        matches: 0,
        batches_emitted: 0,
        peak_buffer_bytes: 0,
        peak_batch_hits: 0,
    };
    let mut progress = LargeSearchProgress {
        bytes_scanned: 0,
        total_bytes,
        windows_read: 0,
        matches: 0,
        buffer_bytes: 0,
        batches_emitted: 0,
    };
    deliver(cancel, on_event, LargeSearchEvent::Progress(progress))?;

    if matches!(plan, QueryPlan::Empty { .. }) {
        windowed.verify_unchanged().map_err(map_window_error)?;
        check_cancel(cancel)?;
        summary.bytes_scanned = total_bytes;
        progress.bytes_scanned = total_bytes;
        deliver(cancel, on_event, LargeSearchEvent::Progress(progress))?;
        return Ok(summary);
    }

    let max_match_bytes = plan.max_match_bytes();
    let batch_size = options.batch_size;
    let mut batch: Vec<LargeSearchHit> = Vec::with_capacity(batch_size);

    let mut buffer = String::new();
    let mut base = content_start;
    let mut decoded_end = content_start;
    let mut pending: Vec<u8> = Vec::new();
    let mut raw_offset = content_start;
    let mut eof = false;
    let mut next_search_start = content_start;
    let mut tracker = PositionTracker::new(content_start);

    let mut matches = 0usize;
    let mut windows_read = 0usize;
    let mut batches_emitted = 0usize;
    let mut peak_buffer_bytes = 0usize;
    let mut peak_batch_hits = 0usize;

    loop {
        check_cancel(cancel)?;
        if !eof {
            let remaining = file_len.saturating_sub(raw_offset);
            let want = remaining.min(options.window_bytes as u64) as usize;
            if want == 0 {
                eof = true;
            } else {
                let window = windowed
                    .read_window(raw_offset, want)
                    .map_err(map_window_error)?;
                windows_read += 1;
                if window.is_empty() {
                    eof = true;
                } else {
                    raw_offset += window.len() as u64;
                    pending.extend_from_slice(window.as_bytes());
                    let at_end = raw_offset >= file_len;
                    decode_pending(&mut pending, &mut buffer, &mut decoded_end, at_end)?;
                    if at_end {
                        eof = true;
                    }
                    debug_assert_eq!(base + buffer.len() as u64, decoded_end);
                    peak_buffer_bytes = peak_buffer_bytes.max(buffer.len() + pending.len());
                    summary.windows_read = windows_read;
                    summary.peak_buffer_bytes = peak_buffer_bytes;
                    progress.bytes_scanned = raw_offset.saturating_sub(content_start);
                    progress.windows_read = windows_read;
                    progress.matches = matches;
                    progress.buffer_bytes = buffer.len();
                    progress.batches_emitted = batches_emitted;
                    deliver(cancel, on_event, LargeSearchEvent::Progress(progress))?;
                }
            }
        }

        let buffer_end = base + buffer.len() as u64;
        let safe_end = if eof {
            buffer_end
        } else {
            let suffix_need = max_match_bytes.saturating_add(EDGE_CONTEXT_BYTES as u64);
            let raw = buffer_end.saturating_sub(suffix_need);
            let mut rel = raw.saturating_sub(base) as usize;
            if rel > buffer.len() {
                rel = buffer.len();
            }
            while rel > 0 && !buffer.is_char_boundary(rel) {
                rel -= 1;
            }
            base + rel as u64
        };

        if !eof && safe_end <= next_search_start {
            compact_buffer(&mut buffer, &mut base, next_search_start, content_start);
            peak_buffer_bytes = peak_buffer_bytes.max(buffer.len() + pending.len());
            continue;
        }
        if safe_end <= next_search_start {
            break;
        }

        let scope_start = (next_search_start - base) as usize;
        let safe_rel = (safe_end - base) as usize;
        debug_assert!(scope_start <= buffer.len());
        debug_assert!(safe_rel <= buffer.len());
        debug_assert!(buffer.is_char_boundary(scope_start));
        debug_assert!(buffer.is_char_boundary(safe_rel));

        let ranges: Vec<Range<usize>> = match &plan {
            QueryPlan::Empty { .. } => Vec::new(),
            QueryPlan::Literal { query, .. } => {
                literal::find_all(&buffer, query, scope_start..buffer.len(), cancel)
                    .map_err(map_search_error)?
            }
            QueryPlan::Regex { compiled, .. } => compiled
                .find_all(&buffer, scope_start..buffer.len(), cancel)
                .map_err(map_search_error)?
                .into_iter()
                .map(|matched| matched.range)
                .collect(),
        };

        let mut last_end_abs: Option<u64> = None;
        for range in ranges {
            if range.start >= safe_rel {
                break;
            }
            check_cancel(cancel)?;
            if range.start < scope_start || range.end > buffer.len() {
                continue;
            }
            let abs_start = base + range.start as u64;
            let abs_end = base + range.end as u64;
            tracker.advance_to(abs_start, &buffer, base)?;
            let line = tracker.line;
            let column = tracker.column;
            let preview = make_preview(
                &buffer,
                range.start,
                range.end,
                base == content_start,
                eof && buffer_end == file_len,
            );
            let hit = LargeSearchHit {
                path: request.path.clone(),
                range: abs_start..abs_end,
                line,
                column,
                preview,
            };
            matches += 1;
            last_end_abs = Some(abs_end);
            batch.push(hit);
            if batch.len() >= batch_size {
                peak_batch_hits = peak_batch_hits.max(batch.len());
                batches_emitted += 1;
                let hits = std::mem::replace(&mut batch, Vec::with_capacity(batch_size));
                summary.matches = matches;
                summary.peak_batch_hits = peak_batch_hits;
                summary.batches_emitted = batches_emitted;
                progress.matches = matches;
                progress.batches_emitted = batches_emitted;
                deliver(cancel, on_event, LargeSearchEvent::Batch { hits })?;
            }
        }

        let next = last_end_abs.unwrap_or(next_search_start).max(safe_end);
        debug_assert!(next <= buffer_end);
        debug_assert!(buffer.is_char_boundary((next - base) as usize));
        tracker.advance_to(next, &buffer, base)?;
        next_search_start = next;

        compact_buffer(&mut buffer, &mut base, next_search_start, content_start);
        peak_buffer_bytes = peak_buffer_bytes.max(buffer.len() + pending.len());

        if eof && next_search_start >= buffer_end {
            break;
        }
    }

    check_cancel(cancel)?;
    windowed.verify_unchanged().map_err(map_window_error)?;
    check_cancel(cancel)?;

    if !batch.is_empty() {
        peak_batch_hits = peak_batch_hits.max(batch.len());
        batches_emitted += 1;
        let hits = batch;
        summary.peak_batch_hits = peak_batch_hits;
        summary.batches_emitted = batches_emitted;
        progress.batches_emitted = batches_emitted;
        deliver(cancel, on_event, LargeSearchEvent::Batch { hits })?;
    }

    summary.bytes_scanned = total_bytes;
    summary.windows_read = windows_read;
    summary.matches = matches;
    summary.batches_emitted = batches_emitted;
    summary.peak_buffer_bytes = peak_buffer_bytes.max(buffer.len() + pending.len());
    summary.peak_batch_hits = peak_batch_hits;
    progress.bytes_scanned = total_bytes;
    progress.windows_read = windows_read;
    progress.matches = matches;
    progress.buffer_bytes = buffer.len();
    progress.batches_emitted = batches_emitted;
    deliver(cancel, on_event, LargeSearchEvent::Progress(progress))?;
    Ok(summary)
}

fn deliver<F>(
    cancel: &Cancellation,
    on_event: &mut F,
    event: LargeSearchEvent,
) -> Result<(), LargeSearchError>
where
    F: FnMut(LargeSearchEvent),
{
    check_cancel(cancel)?;
    on_event(event);
    check_cancel(cancel)
}

fn compact_buffer(buffer: &mut String, base: &mut u64, next_search_start: u64, content_start: u64) {
    let keep_floor = next_search_start
        .saturating_sub(EDGE_CONTEXT_BYTES as u64)
        .max(content_start);
    let mut keep_rel = keep_floor.saturating_sub(*base) as usize;
    if keep_rel > buffer.len() {
        keep_rel = buffer.len();
    }
    while keep_rel > 0 && !buffer.is_char_boundary(keep_rel) {
        keep_rel -= 1;
    }
    keep_rel = keep_rel.min((next_search_start.saturating_sub(*base)) as usize);
    if keep_rel > 0 {
        buffer.drain(..keep_rel);
        *base += keep_rel as u64;
    }
}

fn detect_encoding(
    windowed: &WindowedFile,
    cancel: &Cancellation,
) -> Result<(Encoding, u64), LargeSearchError> {
    let len = windowed.len();
    let wanted = len.min(4) as usize;
    let mut prefix = Vec::with_capacity(wanted);
    while prefix.len() < wanted {
        check_cancel(cancel)?;
        let remaining = wanted - prefix.len();
        let read_len = remaining.min(windowed.window_bytes());
        let window = windowed
            .read_window(prefix.len() as u64, read_len)
            .map_err(map_window_error)?;
        if window.is_empty() {
            break;
        }
        prefix.extend_from_slice(window.as_bytes());
        if window.len() < read_len {
            break;
        }
    }
    let encoding = Encoding::detect(&prefix);
    match encoding {
        Encoding::Utf8 => Ok((encoding, 0)),
        Encoding::Utf8Bom => Ok((encoding, 3)),
        Encoding::Utf16LeBom | Encoding::Utf16BeBom => Err(LargeSearchError::UnsupportedEncoding {
            encoding,
            reason: format!(
                "large-file search supports UTF-8 only; {encoding:?} files are not supported"
            ),
        }),
    }
}

fn decode_pending(
    pending: &mut Vec<u8>,
    buffer: &mut String,
    decoded_end: &mut u64,
    at_end: bool,
) -> Result<(), LargeSearchError> {
    let error = match std::str::from_utf8(pending) {
        Ok(text) => {
            buffer.push_str(text);
            *decoded_end += text.len() as u64;
            pending.clear();
            return Ok(());
        }
        Err(error) => error,
    };
    let valid = error.valid_up_to();
    if valid > 0 {
        let text =
            std::str::from_utf8(&pending[..valid]).expect("valid_up_to prefix is valid UTF-8");
        buffer.push_str(text);
        *decoded_end += valid as u64;
        pending.drain(..valid);
    }
    if at_end || error.error_len().is_some() {
        return Err(LargeSearchError::InvalidUtf8 {
            offset: *decoded_end,
        });
    }
    Ok(())
}

struct PositionTracker {
    offset: u64,
    line: u64,
    column: u64,
    after_cr: bool,
}

impl PositionTracker {
    fn new(offset: u64) -> Self {
        Self {
            offset,
            line: 1,
            column: 1,
            after_cr: false,
        }
    }

    fn advance_to(&mut self, target: u64, text: &str, base: u64) -> Result<(), LargeSearchError> {
        if target < self.offset {
            return Err(LargeSearchError::InvalidQuery(
                "internal search position moved backwards".into(),
            ));
        }
        if target == self.offset {
            return Ok(());
        }
        if target < base {
            return Err(LargeSearchError::InvalidQuery(
                "internal search position fell outside the retained buffer".into(),
            ));
        }
        let start = (self.offset - base) as usize;
        let end = (target - base) as usize;
        if end > text.len() || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            return Err(LargeSearchError::InvalidQuery(
                "internal search position is not on a character boundary".into(),
            ));
        }
        for ch in text[start..end].chars() {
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
        self.offset = target;
        Ok(())
    }
}

fn make_preview(
    text: &str,
    match_start: usize,
    match_end: usize,
    buffer_at_content_start: bool,
    buffer_at_eof: bool,
) -> String {
    let radius = PREVIEW_CHARS * 4 + 4;
    let mut back_floor = match_start.saturating_sub(radius);
    while back_floor < match_start && !text.is_char_boundary(back_floor) {
        back_floor += 1;
    }
    let prefix = &text[back_floor..match_start];
    let mut line_start = back_floor;
    let mut truncated_start = false;
    if let Some(index) = prefix.rfind(['\r', '\n']) {
        line_start = back_floor + index + 1;
    } else if back_floor > 0 || !buffer_at_content_start {
        truncated_start = true;
    }

    let mut forward_end = text.len().min(match_start.saturating_add(radius));
    while forward_end > match_start && !text.is_char_boundary(forward_end) {
        forward_end -= 1;
    }
    let forward = &text[match_start..forward_end];
    let (line_end, truncated_end) = match forward.find(['\r', '\n']) {
        Some(index) => (match_start + index, false),
        None => (forward_end, !(forward_end == text.len() && buffer_at_eof)),
    };
    let line = &text[line_start..line_end];
    let rel_start = match_start.saturating_sub(line_start).min(line.len());
    let rel_end = match_end
        .min(line_end)
        .max(match_start)
        .saturating_sub(line_start)
        .min(line.len());
    preview_window(line, rel_start, rel_end, truncated_start, truncated_end)
}

fn preview_window(
    line: &str,
    match_start: usize,
    match_end: usize,
    truncated_start_in: bool,
    truncated_end_in: bool,
) -> String {
    let total = line.chars().count();
    if total <= PREVIEW_CHARS && !truncated_start_in && !truncated_end_in {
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
    let mut start_char = prefix_chars.saturating_sub(context);
    let end_char = (start_char + budget).min(total);
    if end_char == total && end_char.saturating_sub(start_char) < budget {
        start_char = total.saturating_sub(budget);
    }
    let start_byte = byte_at_char(line, start_char);
    let end_byte = byte_at_char(line, end_char);
    let mut preview = String::new();
    if start_char > 0 || truncated_start_in {
        preview.push('…');
    }
    preview.push_str(&line[start_byte..end_byte]);
    if end_char < total || truncated_end_in {
        preview.push('…');
    }
    preview
}

fn byte_at_char(text: &str, index: usize) -> usize {
    text.char_indices()
        .nth(index)
        .map_or(text.len(), |(byte, _)| byte)
}

// ── Streaming regex query model ───────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct QueryWidth {
    min: u64,
    max: u64,
}

impl QueryWidth {
    fn exact(bytes: u64) -> Self {
        Self {
            min: bytes,
            max: bytes,
        }
    }

    fn concat(self, other: Self) -> Self {
        Self {
            min: self.min.saturating_add(other.min),
            max: self.max.saturating_add(other.max),
        }
    }

    fn alternate(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    fn repeat(self, min_count: u64, max_count: u64) -> Self {
        Self {
            min: self.min.saturating_mul(min_count),
            max: self.max.saturating_mul(max_count),
        }
    }
}

fn analyze_regex(pattern: &str, case_insensitive: bool) -> Result<QueryWidth, LargeSearchError> {
    let mut parser = RegexModelParser {
        pattern,
        pos: 0,
        depth: 0,
        case_insensitive,
    };
    let width = parser
        .parse_alternation(false)
        .map_err(LargeSearchError::UnsupportedQuery)?;
    if parser.pos != pattern.len() {
        return Err(LargeSearchError::UnsupportedQuery(
            "regular expression has trailing or unmatched group syntax".into(),
        ));
    }
    Ok(width)
}

struct RegexModelParser<'a> {
    pattern: &'a str,
    pos: usize,
    depth: usize,
    /// Whether literal atoms currently match caselessly (`SearchQuery::
    /// case_sensitive == false`, or an inline `(?i)` flag). A caseless Unicode
    /// literal can match a different scalar than its own encoding (for example
    /// `k` matches U+212A KELVIN SIGN, three bytes), so its worst-case width is
    /// one Unicode scalar (up to four bytes) rather than its own byte length.
    case_insensitive: bool,
}

impl<'a> RegexModelParser<'a> {
    fn literal_width(&self, ch: char) -> QueryWidth {
        if self.case_insensitive {
            QueryWidth { min: 1, max: 4 }
        } else {
            QueryWidth::exact(ch.len_utf8() as u64)
        }
    }

    fn peek_char(&self) -> Option<char> {
        self.pattern[self.pos..].chars().next()
    }

    fn bump_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn starts_with(&self, text: &str) -> bool {
        self.pattern[self.pos..].starts_with(text)
    }

    fn parse_alternation(&mut self, in_group: bool) -> Result<QueryWidth, String> {
        self.depth += 1;
        if self.depth > 256 {
            return Err("regular expression nesting exceeds the supported depth of 256".into());
        }
        let mut total: Option<QueryWidth> = None;
        loop {
            let sequence = self.parse_sequence()?;
            total = Some(match total {
                Some(existing) => existing.alternate(sequence),
                None => sequence,
            });
            if self.peek_char() == Some('|') {
                self.bump_char();
                continue;
            }
            break;
        }
        if in_group && self.bump_char() != Some(')') {
            return Err("unclosed group in regular expression".into());
        }
        self.depth -= 1;
        Ok(total.unwrap_or(QueryWidth::exact(0)))
    }

    fn parse_sequence(&mut self) -> Result<QueryWidth, String> {
        let mut width = QueryWidth::exact(0);
        loop {
            match self.peek_char() {
                None | Some('|') | Some(')') => break,
                _ => {}
            }
            let atom = self.parse_atom()?;
            let quantified = self.apply_quantifier(atom)?;
            width = width.concat(quantified);
        }
        Ok(width)
    }

    fn parse_atom(&mut self) -> Result<QueryWidth, String> {
        let ch = self
            .peek_char()
            .ok_or_else(|| "unexpected end of regular expression".to_owned())?;
        match ch {
            '(' => self.parse_group(),
            '[' => self.parse_class(),
            '.' => {
                self.bump_char();
                Ok(QueryWidth { min: 1, max: 4 })
            }
            '^' | '$' => {
                self.bump_char();
                Ok(QueryWidth::exact(0))
            }
            '\\' => self.parse_escape(),
            '*' | '+' | '?' => Err(format!("dangling quantifier '{ch}' in regular expression")),
            _ => {
                let ch = self.bump_char().unwrap();
                Ok(self.literal_width(ch))
            }
        }
    }

    fn parse_group(&mut self) -> Result<QueryWidth, String> {
        self.bump_char(); // (
        if self.peek_char() == Some('*') {
            return Err(
                "backtracking verbs such as (*SKIP) are not supported in streaming large-file search"
                    .into(),
            );
        }
        if self.peek_char() != Some('?') {
            return self.parse_scoped_alternation();
        }
        self.bump_char(); // ?
        match self.peek_char() {
            Some(':') => {
                self.bump_char();
                self.parse_scoped_alternation()
            }
            Some('<') => {
                self.bump_char();
                match self.peek_char() {
                    Some('=') | Some('!') => Err(
                        "lookbehind lookaround assertions are not supported in streaming large-file search"
                            .into(),
                    ),
                    _ => {
                        self.skip_until('>', "named capture group")?;
                        self.parse_scoped_alternation()
                    }
                }
            }
            Some('P') => {
                self.bump_char();
                match self.peek_char() {
                    Some('<') => {
                        self.bump_char();
                        self.skip_until('>', "named capture group")?;
                        self.parse_scoped_alternation()
                    }
                    Some('=') => Err(
                        "backreferences are not supported in streaming large-file search".into(),
                    ),
                    _ => Err("unsupported '(?P' group syntax in streaming large-file search"
                        .into()),
                }
            }
            Some('=') | Some('!') => Err(
                "lookahead lookaround assertions are not supported in streaming large-file search"
                    .into(),
            ),
            Some('>') => Err(
                "atomic groups are not supported in streaming large-file search".into(),
            ),
            Some('|') => Err(
                "branch-reset groups are not supported in streaming large-file search".into(),
            ),
            Some('(') => Err(
                "conditional groups are not supported in streaming large-file search".into(),
            ),
            Some('#') => Err(
                "regex comments (?#...) are not supported in streaming large-file search".into(),
            ),
            Some('R') | Some('&') => {
                Err("regex recursion is not supported in streaming large-file search".into())
            }
            Some(c) if c.is_ascii_digit() => Err(
                "regex subpattern recursion/references are not supported in streaming large-file search"
                    .into(),
            ),
            Some('i') | Some('m') | Some('s') | Some('-') => {
                let start = self.pos;
                let mut case_insensitive = self.case_insensitive;
                let mut negate = false;
                while let Some(c) = self.peek_char() {
                    if c == ')' || c == ':' {
                        break;
                    }
                    match c {
                        '-' => {
                            if negate {
                                return Err(
                                    "unsupported inline regex flag syntax in streaming large-file search"
                                        .into(),
                                );
                            }
                            negate = true;
                        }
                        'i' => case_insensitive = !negate,
                        'm' | 's' => {}
                        _ => {
                            return Err(format!(
                                "inline regex flag '{c}' is not supported in streaming large-file search (supported flags: i, m, s)"
                            ));
                        }
                    }
                    self.bump_char();
                }
                if self.pos == start {
                    return Err("unsupported inline regex flag syntax".into());
                }
                match self.bump_char() {
                    // `(?i)` changes the enclosing scope for the rest of the
                    // pattern/group; its state must survive this zero-width atom.
                    Some(')') => {
                        self.case_insensitive = case_insensitive;
                        Ok(QueryWidth::exact(0))
                    }
                    // `(?i:...)` scopes its flag to the group just opened.
                    Some(':') => {
                        let outer = self.case_insensitive;
                        self.case_insensitive = case_insensitive;
                        let width = self.parse_alternation(true);
                        self.case_insensitive = outer;
                        width
                    }
                    _ => Err("malformed inline flag group in regular expression".into()),
                }
            }
            Some(c) => Err(format!(
                "unsupported '(?{c}' group construct in streaming large-file search"
            )),
            None => Err("unexpected end of group in regular expression".into()),
        }
    }

    /// Parse a parenthesized group body, then restore the enclosing
    /// case-insensitivity because inline flags inside a real group (`(...)`,
    /// `(?:...)`, `(?<name>...)`) do not leak past its closing `)`.
    fn parse_scoped_alternation(&mut self) -> Result<QueryWidth, String> {
        let outer = self.case_insensitive;
        let width = self.parse_alternation(true);
        self.case_insensitive = outer;
        width
    }

    fn skip_until(&mut self, end: char, what: &str) -> Result<(), String> {
        while let Some(c) = self.bump_char() {
            if c == end {
                return Ok(());
            }
        }
        Err(format!("unterminated {what} in regular expression"))
    }

    fn parse_class(&mut self) -> Result<QueryWidth, String> {
        self.bump_char(); // [
        if self.peek_char() == Some('^') {
            self.bump_char();
        }
        if self.peek_char() == Some(']') {
            self.bump_char();
        }
        loop {
            let ch = self
                .bump_char()
                .ok_or_else(|| "unterminated character class in regular expression".to_owned())?;
            if ch == ']' {
                return Ok(QueryWidth { min: 1, max: 4 });
            }
            if ch == '\\' {
                let escape = self
                    .bump_char()
                    .ok_or_else(|| "dangling backslash in character class".to_owned())?;
                match escape {
                    'R' | 'X' | 'Q' | 'E' => {
                        return Err(format!(
                            "escape '\\{escape}' is not supported inside character classes in streaming large-file search"
                        ));
                    }
                    'x' | 'o' | 'p' | 'P' if self.peek_char() == Some('{') => {
                        self.skip_until('}', "escape")?;
                    }
                    _ => {}
                }
            } else if ch == '[' && matches!(self.peek_char(), Some(':') | Some('.') | Some('=')) {
                let opener = self.bump_char().unwrap();
                loop {
                    match self.bump_char() {
                        Some(c) if c == opener && self.peek_char() == Some(']') => {
                            self.bump_char();
                            break;
                        }
                        Some(_) => {}
                        None => {
                            return Err("unterminated POSIX class in regular expression".into());
                        }
                    }
                }
            }
        }
    }

    fn parse_escape(&mut self) -> Result<QueryWidth, String> {
        self.bump_char(); // \
        let ch = self
            .bump_char()
            .ok_or_else(|| "dangling backslash in regular expression".to_owned())?;
        match ch {
            'n' | 'r' | 't' | 'f' | 'a' | 'e' => Ok(QueryWidth::exact(1)),
            'd' | 'D' | 'w' | 'W' | 's' | 'S' | 'h' | 'H' | 'v' | 'V' => {
                Ok(QueryWidth { min: 1, max: 4 })
            }
            'b' | 'B' | 'A' | 'z' | 'Z' => Ok(QueryWidth::exact(0)),
            'R' => Err(
                "escape '\\R' can span multiple line-break characters and is not supported in streaming large-file search"
                    .into(),
            ),
            'N' => Err(
                "escape '\\N' is not supported in streaming large-file search".into(),
            ),
            'X' => Err(
                "escape '\\X' (grapheme cluster) can span multiple scalars and is not supported in streaming large-file search"
                    .into(),
            ),
            'C' => Err(
                "escape '\\C' (single byte) is not supported in UTF-8 streaming large-file search"
                    .into(),
            ),
            'K' | 'G' => Err(format!(
                "escape '\\{ch}' is not supported in streaming large-file search"
            )),
            'g' | 'k' => Err(
                "backreferences are not supported in streaming large-file search".into(),
            ),
            '0'..='9' => Err(
                "backreferences and octal escapes are not supported in streaming large-file search"
                    .into(),
            ),
            'x' => {
                if self.peek_char() == Some('{') {
                    self.skip_until('}', "hex escape")?;
                } else {
                    let mut digits = 0;
                    while digits < 2 && self.peek_char().is_some_and(|c| c.is_ascii_hexdigit()) {
                        self.bump_char();
                        digits += 1;
                    }
                }
                Ok(QueryWidth { min: 1, max: 4 })
            }
            'o' => {
                if self.peek_char() != Some('{') {
                    return Err(
                        "octal escape '\\o' must use braces in streaming large-file search"
                            .into(),
                    );
                }
                self.skip_until('}', "octal escape")?;
                Ok(QueryWidth { min: 1, max: 4 })
            }
            'p' | 'P' => {
                if self.peek_char() != Some('{') {
                    return Err(format!(
                        "property escape '\\{ch}' must use braces in streaming large-file search"
                    ));
                }
                self.skip_until('}', "property escape")?;
                Ok(QueryWidth { min: 1, max: 4 })
            }
            'Q' => {
                let mut width = QueryWidth::exact(0);
                loop {
                    if self.starts_with("\\E") {
                        self.pos += 2;
                        break;
                    }
                    match self.bump_char() {
                        Some(literal) => {
                            width = width.concat(self.literal_width(literal));
                        }
                        None => break,
                    }
                }
                Ok(width)
            }
            'E' => Err("unmatched '\\E' in regular expression".into()),
            c if c.is_ascii_alphanumeric() => Err(format!(
                "escape '\\{c}' is not supported in streaming large-file search"
            )),
            c => Ok(self.literal_width(c)),
        }
    }

    fn apply_quantifier(&mut self, atom: QueryWidth) -> Result<QueryWidth, String> {
        let (min_count, max_count) = match self.peek_char() {
            Some('?') => {
                self.bump_char();
                (0, Some(1))
            }
            Some('*') => {
                return Err(
                    "unbounded quantifier '*' is not supported in streaming large-file search; use a bounded quantifier such as {0,1000}"
                        .into(),
                );
            }
            Some('+') => {
                return Err(
                    "unbounded quantifier '+' is not supported in streaming large-file search; use a bounded quantifier such as {1,1000}"
                        .into(),
                );
            }
            Some('{') => match self.try_parse_braced_quantifier()? {
                Some((min, max)) => (min, max),
                None => return Ok(atom),
            },
            _ => return Ok(atom),
        };
        let max_count = match max_count {
            Some(max) => max,
            None => {
                return Err(
                    "unbounded quantifier '{m,}' is not supported in streaming large-file search; give an explicit maximum such as {1,1000}"
                        .into(),
                );
            }
        };
        if min_count > max_count {
            return Err(format!(
                "quantifier minimum {min_count} exceeds maximum {max_count}"
            ));
        }
        if matches!(self.peek_char(), Some('?') | Some('+')) {
            self.bump_char();
        }
        Ok(atom.repeat(min_count, max_count))
    }

    fn try_parse_braced_quantifier(&mut self) -> Result<Option<(u64, Option<u64>)>, String> {
        let start = self.pos;
        let bytes = self.pattern.as_bytes();
        if bytes.get(start) != Some(&b'{') {
            return Ok(None);
        }
        let mut index = start + 1;
        let digits_start = index;
        while bytes.get(index).is_some_and(|byte| byte.is_ascii_digit()) {
            index += 1;
        }
        if index == digits_start {
            return Ok(None);
        }
        let min_text = &self.pattern[digits_start..index];
        let min = min_text
            .parse::<u64>()
            .map_err(|_| format!("quantifier count {min_text} is too large"))?;
        match bytes.get(index) {
            Some(b'}') => {
                self.pos = index + 1;
                Ok(Some((min, Some(min))))
            }
            Some(b',') => {
                index += 1;
                let max_start = index;
                while bytes.get(index).is_some_and(|byte| byte.is_ascii_digit()) {
                    index += 1;
                }
                if bytes.get(index) != Some(&b'}') {
                    return Ok(None);
                }
                if index == max_start {
                    self.pos = index + 1;
                    Ok(Some((min, None)))
                } else {
                    let max_text = &self.pattern[max_start..index];
                    let max = max_text
                        .parse::<u64>()
                        .map_err(|_| format!("quantifier count {max_text} is too large"))?;
                    self.pos = index + 1;
                    Ok(Some((min, Some(max))))
                }
            }
            _ => Ok(None),
        }
    }
}
