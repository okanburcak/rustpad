//! Log filtering and match highlighting (T072).
//!
//! This module is GTK-independent and works only on immutable UTF-8 text
//! snapshots. Applying a filter never edits the source: a [`FilteredLog`]
//! keeps the complete original snapshot, and every visible row remembers its
//! one-based source line number, exact source byte ranges, content and line
//! ending.
//!
//! Rules:
//!
//! * Include patterns are OR-ed: a line is visible when it matches at least
//!   one include pattern (or when there are no include patterns at all).
//! * Exclude patterns hide a line when any exclude pattern matches. Empty
//!   patterns are ignored, so clearing one text field does not hide every line.
//! * Each pattern is either a literal substring or a PCRE2 regular expression,
//!   case-sensitive by default with an opt-in Unicode-aware case-insensitive
//!   mode. Regex matching reuses [`rustpad_search::regex::CompiledRegex`] and
//!   therefore inherits its PCRE2 match/depth/heap limits and cancellation.
//! * Matching is performed per logical source line (without `\r\n`/`\n`), so
//!   `^` and `$` naturally anchor a log line without needing `(?m)`.
//! * Visible lines that match an include filter carry `highlighted = true` and
//!   merged, sorted, non-overlapping UTF-8 byte ranges relative to the line
//!   content. Absolute source ranges and offsets into the filtered/numbered
//!   rendered text are also available.
//! * A source line is terminated by `\n`; a preceding `\r` belongs to the line
//!   ending, matching the editor/follow logical line numbering. A trailing
//!   newline does not create an extra empty row; an empty source has no rows.
//!
//! [`LogFilterState`] is the temporary-filter controller used while following a
//! log. It applies a filter transactionally: an invalid regex, cancellation, or
//! PCRE2 work limit leaves the previous source, active filter and result
//! untouched. Append, replace/reset (rotation or retention trim) and clear
//! operations all recompute or restore from the preserved source snapshot.

use std::fmt::Write as _;
use std::ops::Range;

use rustpad_search::literal;
use rustpad_search::regex::{CompiledRegex, RegexLimits};
use rustpad_search::{Cancellation, SearchError, SearchQuery};

/// Name recommended for the GTK text tag highlighting matched log ranges.
pub const FILTER_HIGHLIGHT_TAG: &str = "rustpad-log-filter-match";
/// Name recommended for the GTK text tag marking matching log rows.
pub const FILTER_ROW_TAG: &str = "rustpad-log-filter-row";

/// Error type returned by filter compilation and matching.
pub type FilterError = SearchError;

/// How a [`FilterPattern`] is interpreted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PatternMode {
    Literal,
    Regex,
}

/// Alias matching the tool-facing name of [`PatternMode`].
pub type FilterMode = PatternMode;

/// One include or exclude log filter pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterPattern {
    pub text: String,
    pub mode: PatternMode,
    pub case_sensitive: bool,
}

impl FilterPattern {
    /// A case-sensitive literal substring pattern.
    pub fn literal(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            mode: PatternMode::Literal,
            case_sensitive: true,
        }
    }

    /// A case-sensitive PCRE2 regular expression.
    pub fn regex(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            mode: PatternMode::Regex,
            case_sensitive: true,
        }
    }

    /// Use Unicode-aware case-insensitive matching.
    pub fn case_insensitive(mut self) -> Self {
        self.case_sensitive = false;
        self
    }

    /// Set case sensitivity explicitly.
    pub fn with_case_sensitive(mut self, case_sensitive: bool) -> Self {
        self.case_sensitive = case_sensitive;
        self
    }

    /// Empty patterns are ignored by a filter specification.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

/// Alias for callers referring to filter rules rather than patterns.
pub type FilterRule = FilterPattern;

/// A complete set of literal/regex include and exclude patterns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogFilterSpec {
    pub include: Vec<FilterPattern>,
    pub exclude: Vec<FilterPattern>,
}

impl LogFilterSpec {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an include pattern (builder form).
    pub fn with_include(mut self, pattern: FilterPattern) -> Self {
        self.include.push(pattern);
        self
    }

    /// Add an exclude pattern (builder form).
    pub fn with_exclude(mut self, pattern: FilterPattern) -> Self {
        self.exclude.push(pattern);
        self
    }

    /// Add an include pattern in place.
    pub fn push_include(&mut self, pattern: FilterPattern) {
        self.include.push(pattern);
    }

    /// Add an exclude pattern in place.
    pub fn push_exclude(&mut self, pattern: FilterPattern) {
        self.exclude.push(pattern);
    }

    /// Builder shorthand for `with_include(FilterPattern::literal(...))`.
    pub fn include_literal(self, text: impl Into<String>) -> Self {
        self.with_include(FilterPattern::literal(text))
    }

    /// Builder shorthand for `with_include(FilterPattern::regex(...))`.
    pub fn include_regex(self, text: impl Into<String>) -> Self {
        self.with_include(FilterPattern::regex(text))
    }

    /// Builder shorthand for `with_exclude(FilterPattern::literal(...))`.
    pub fn exclude_literal(self, text: impl Into<String>) -> Self {
        self.with_exclude(FilterPattern::literal(text))
    }

    /// Builder shorthand for `with_exclude(FilterPattern::regex(...))`.
    pub fn exclude_regex(self, text: impl Into<String>) -> Self {
        self.with_exclude(FilterPattern::regex(text))
    }

    /// True when every pattern is empty (there is nothing to filter).
    pub fn is_empty(&self) -> bool {
        self.include.iter().all(FilterPattern::is_empty)
            && self.exclude.iter().all(FilterPattern::is_empty)
    }

    /// Compile the patterns with default PCRE2 work limits.
    pub fn compile(&self) -> Result<LogFilter, SearchError> {
        self.compile_with_limits(RegexLimits::default())
    }

    /// Compile the patterns with explicit PCRE2 work limits.
    pub fn compile_with_limits(&self, limits: RegexLimits) -> Result<LogFilter, SearchError> {
        let mut include = Vec::new();
        for pattern in &self.include {
            if !pattern.is_empty() {
                include.push(CompiledPattern::compile(pattern, limits)?);
            }
        }
        let mut exclude = Vec::new();
        for pattern in &self.exclude {
            if !pattern.is_empty() {
                exclude.push(CompiledPattern::compile(pattern, limits)?);
            }
        }
        Ok(LogFilter {
            spec: self.clone(),
            include,
            exclude,
        })
    }
}

/// Alias for a filter specification used as a query object.
pub type LogFilterQuery = LogFilterSpec;

#[derive(Debug)]
enum CompiledPattern {
    Literal(SearchQuery),
    Regex(CompiledRegex),
}

impl CompiledPattern {
    fn compile(pattern: &FilterPattern, limits: RegexLimits) -> Result<Self, SearchError> {
        let query = SearchQuery {
            text: pattern.text.clone(),
            case_sensitive: pattern.case_sensitive,
            whole_word: false,
            regex: matches!(pattern.mode, PatternMode::Regex),
            multiline: false,
        };
        match pattern.mode {
            PatternMode::Literal => Ok(Self::Literal(query)),
            PatternMode::Regex => Ok(Self::Regex(
                CompiledRegex::compile(&query)?.with_limits(limits),
            )),
        }
    }

    fn matches(&self, line: &str, cancel: &Cancellation) -> Result<Vec<Range<usize>>, SearchError> {
        let scope = 0..line.len();
        match self {
            Self::Literal(query) => literal::find_all(line, query, scope, cancel),
            Self::Regex(regex) => Ok(regex
                .find_all(line, scope, cancel)?
                .into_iter()
                .map(|found| found.range)
                .collect()),
        }
    }
}

/// Result of evaluating one source line against a compiled filter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineMatch {
    pub included: bool,
    pub highlighted: bool,
    /// Sorted, merged, non-overlapping ranges relative to the line content.
    pub highlights: Vec<Range<usize>>,
}

/// Colours/labels a log line without touching the source snapshot.
#[derive(Debug)]
pub struct LogFilter {
    spec: LogFilterSpec,
    include: Vec<CompiledPattern>,
    exclude: Vec<CompiledPattern>,
}

impl LogFilter {
    /// The original specification, including ignored empty patterns.
    pub fn spec(&self) -> &LogFilterSpec {
        &self.spec
    }

    /// True when no non-empty include or exclude pattern was compiled.
    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    /// Evaluate one line of content (without its line ending).
    pub fn evaluate_line(
        &self,
        line: &str,
        cancel: &Cancellation,
    ) -> Result<LineMatch, SearchError> {
        cancel.check()?;
        let mut highlights = Vec::new();
        let mut included = self.include.is_empty();
        for pattern in &self.include {
            let ranges = pattern.matches(line, cancel)?;
            if !ranges.is_empty() {
                included = true;
                highlights.extend(ranges);
            }
        }
        if !included {
            return Ok(LineMatch {
                included: false,
                highlighted: false,
                highlights: Vec::new(),
            });
        }
        for pattern in &self.exclude {
            if !pattern.matches(line, cancel)?.is_empty() {
                return Ok(LineMatch {
                    included: false,
                    highlighted: false,
                    highlights: Vec::new(),
                });
            }
        }
        let has_include = !self.include.is_empty();
        let highlights = if has_include {
            merge_ranges(highlights)
        } else {
            Vec::new()
        };
        Ok(LineMatch {
            included: true,
            highlighted: has_include,
            highlights,
        })
    }

    /// Alias for [`LogFilter::evaluate_line`].
    pub fn matches_line(
        &self,
        line: &str,
        cancel: &Cancellation,
    ) -> Result<LineMatch, SearchError> {
        self.evaluate_line(line, cancel)
    }

    /// Filter `source` using a default (uncancelled) token.
    pub fn apply(&self, source: &str) -> Result<FilteredLog, SearchError> {
        self.apply_with_cancel(source, &Cancellation::default())
    }

    /// Alias for [`LogFilter::apply`].
    pub fn filter(&self, source: &str) -> Result<FilteredLog, SearchError> {
        self.apply(source)
    }

    /// Filter `source`, checking cancellation before each line and inside the
    /// existing search engines. Any error leaves the input untouched.
    pub fn apply_with_cancel(
        &self,
        source: &str,
        cancel: &Cancellation,
    ) -> Result<FilteredLog, SearchError> {
        build_filtered(source, Some(self), cancel)
    }
}

fn merge_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_by_key(|range| (range.start, range.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if let Some(last) = merged.last_mut() {
            if range.start <= last.end {
                if range.end > last.end {
                    last.end = range.end;
                }
                continue;
            }
        }
        merged.push(range);
    }
    merged
}

/// One logical source line in an immutable snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceLine<'a> {
    /// One-based source line number.
    pub line_number: usize,
    /// Full byte range including the line ending when present.
    pub range: Range<usize>,
    /// Byte range of the content excluding the line ending.
    pub content_range: Range<usize>,
    /// Line content without `\r\n` or `\n`.
    pub text: &'a str,
    /// `"\r\n"`, `"\n"`, or `""` for the final unterminated line.
    pub line_ending: &'static str,
}

/// Split `text` into logical log lines while preserving exact byte ranges and
/// source line numbers. Only `\n` ends a line; `\r\n` is one line ending.
pub fn parse_lines(text: &str) -> Vec<SourceLine<'_>> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut number = 1usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\n' {
            let end = index + 1;
            let content_end = if index > start && bytes[index - 1] == b'\r' {
                index - 1
            } else {
                index
            };
            let line_ending = if content_end < index { "\r\n" } else { "\n" };
            lines.push(SourceLine {
                line_number: number,
                range: start..end,
                content_range: start..content_end,
                text: &text[start..content_end],
                line_ending,
            });
            start = end;
            number += 1;
        }
        index += 1;
    }
    if start < text.len() {
        lines.push(SourceLine {
            line_number: number,
            range: start..text.len(),
            content_range: start..text.len(),
            text: &text[start..],
            line_ending: "",
        });
    }
    lines
}

/// Alias for [`parse_lines`].
pub fn source_lines(text: &str) -> Vec<SourceLine<'_>> {
    parse_lines(text)
}

/// One filtered (visible) row with its original source identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilteredLine {
    /// One-based line number in the complete source snapshot.
    pub line_number: usize,
    /// Full source byte range including the line ending.
    pub source_range: Range<usize>,
    /// Source byte range of the content excluding the line ending.
    pub content_range: Range<usize>,
    /// Exact source line content (without line ending).
    pub text: String,
    /// Exact source line ending, including `""` for an unterminated last line.
    pub line_ending: &'static str,
    /// True when an active include pattern matched this row.
    pub highlighted: bool,
    /// Sorted, merged, non-overlapping match ranges relative to `text`.
    pub highlights: Vec<Range<usize>>,
}

impl FilteredLine {
    /// Reconstruct the exact source line including its line ending.
    pub fn full_text(&self) -> String {
        let mut out = String::with_capacity(self.text.len() + self.line_ending.len());
        out.push_str(&self.text);
        out.push_str(self.line_ending);
        out
    }

    /// Highlight ranges translated to offsets in the complete source snapshot.
    pub fn absolute_highlights(&self) -> Vec<Range<usize>> {
        let offset = self.content_range.start;
        self.highlights
            .iter()
            .map(|range| offset + range.start..offset + range.end)
            .collect()
    }
}

/// An immutable filtered view over a complete source snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilteredLog {
    source: String,
    active_filter: Option<LogFilterSpec>,
    lines: Vec<FilteredLine>,
    text: String,
    total_source_lines: usize,
}

impl FilteredLog {
    /// An unfiltered view containing every source line.
    pub fn unfiltered(source: &str) -> Self {
        let parsed = parse_lines(source);
        let total_source_lines = parsed.len();
        let lines = parsed
            .into_iter()
            .map(|line| FilteredLine {
                line_number: line.line_number,
                source_range: line.range.clone(),
                content_range: line.content_range.clone(),
                text: line.text.to_owned(),
                line_ending: line.line_ending,
                highlighted: false,
                highlights: Vec::new(),
            })
            .collect();
        Self {
            source: source.to_owned(),
            active_filter: None,
            lines,
            text: source.to_owned(),
            total_source_lines,
        }
    }

    /// Complete, unmodified source snapshot.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Active filter, or `None` when unfiltered/cleared.
    pub fn filter(&self) -> Option<&LogFilterSpec> {
        self.active_filter.as_ref()
    }

    /// Alias for [`FilteredLog::filter`].
    pub fn active_filter(&self) -> Option<&LogFilterSpec> {
        self.active_filter.as_ref()
    }

    /// True when a non-empty filter produced this view.
    pub fn is_filtered(&self) -> bool {
        self.active_filter.is_some()
    }

    /// Visible lines in ascending source line-number order.
    pub fn lines(&self) -> &[FilteredLine] {
        &self.lines
    }

    /// Original one-based line numbers of the visible rows.
    pub fn line_numbers(&self) -> Vec<usize> {
        self.lines.iter().map(|line| line.line_number).collect()
    }

    /// Find a visible row by its one-based source line number.
    pub fn line(&self, source_line_number: usize) -> Option<&FilteredLine> {
        self.lines
            .binary_search_by_key(&source_line_number, |line| line.line_number)
            .ok()
            .map(|index| &self.lines[index])
    }

    /// Concatenated visible source lines with their exact original endings.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Alias for [`FilteredLog::text`].
    pub fn filtered_text(&self) -> &str {
        &self.text
    }

    /// Total number of lines in the source snapshot, visible or hidden.
    pub fn total_source_lines(&self) -> usize {
        self.total_source_lines
    }

    /// Number of visible rows.
    pub fn visible_line_count(&self) -> usize {
        self.lines.len()
    }

    /// Number of source rows hidden by the active filter.
    pub fn hidden_line_count(&self) -> usize {
        self.total_source_lines.saturating_sub(self.lines.len())
    }

    /// Highlight ranges in original source byte offsets.
    pub fn source_highlights(&self) -> Vec<Range<usize>> {
        self.lines
            .iter()
            .flat_map(FilteredLine::absolute_highlights)
            .collect()
    }

    /// Highlight ranges in [`FilteredLog::text`] byte offsets.
    pub fn display_highlights(&self) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        let mut offset = 0usize;
        for line in &self.lines {
            for range in &line.highlights {
                out.push(offset + range.start..offset + range.end);
            }
            offset += line.text.len() + line.line_ending.len();
        }
        out
    }

    /// Render visible rows with their original source line numbers prepended.
    /// The line endings are the source's own endings.
    pub fn numbered_text(&self) -> String {
        let width = self.number_width();
        let mut out = String::new();
        for line in &self.lines {
            let _ = write!(
                out,
                "{:>width$}: {}{}",
                line.line_number,
                line.text,
                line.line_ending,
                width = width
            );
        }
        out
    }

    /// Highlight ranges in [`FilteredLog::numbered_text`] byte offsets.
    pub fn numbered_highlights(&self) -> Vec<Range<usize>> {
        let prefix = self.number_width() + 2; // digits + ": "
        let mut out = Vec::new();
        let mut offset = 0usize;
        for line in &self.lines {
            for range in &line.highlights {
                out.push(offset + prefix + range.start..offset + prefix + range.end);
            }
            offset += prefix + line.text.len() + line.line_ending.len();
        }
        out
    }

    fn number_width(&self) -> usize {
        let mut value = self.total_source_lines.max(1);
        let mut width = 1usize;
        while value >= 10 {
            value /= 10;
            width += 1;
        }
        width
    }
}

/// Alias for a filtered result.
pub type FilterResult = FilteredLog;

fn build_filtered(
    source: &str,
    filter: Option<&LogFilter>,
    cancel: &Cancellation,
) -> Result<FilteredLog, SearchError> {
    cancel.check()?;
    let parsed = parse_lines(source);
    let total_source_lines = parsed.len();
    let mut lines = Vec::with_capacity(total_source_lines);
    let mut text = String::with_capacity(source.len());
    for line in &parsed {
        cancel.check()?;
        let evaluation = match filter {
            Some(filter) => filter.evaluate_line(line.text, cancel)?,
            None => LineMatch {
                included: true,
                highlighted: false,
                highlights: Vec::new(),
            },
        };
        if !evaluation.included {
            continue;
        }
        text.push_str(line.text);
        text.push_str(line.line_ending);
        lines.push(FilteredLine {
            line_number: line.line_number,
            source_range: line.range.clone(),
            content_range: line.content_range.clone(),
            text: line.text.to_owned(),
            line_ending: line.line_ending,
            highlighted: evaluation.highlighted,
            highlights: evaluation.highlights,
        });
    }
    cancel.check()?;
    Ok(FilteredLog {
        source: source.to_owned(),
        active_filter: filter
            .filter(|compiled| !compiled.is_empty())
            .map(|compiled| compiled.spec.clone()),
        lines,
        text,
        total_source_lines,
    })
}

/// Compile `spec` with default limits and filter `source`.
pub fn filter_text(source: &str, spec: &LogFilterSpec) -> Result<FilteredLog, SearchError> {
    filter_text_with_limits(source, spec, RegexLimits::default())
}

/// Alias for [`filter_text`].
pub fn apply_filter(source: &str, spec: &LogFilterSpec) -> Result<FilteredLog, SearchError> {
    filter_text(source, spec)
}

/// Alias for [`filter_text`].
pub fn filter(source: &str, spec: &LogFilterSpec) -> Result<FilteredLog, SearchError> {
    filter_text(source, spec)
}

/// Compile `spec` with default limits and filter `source` with cancellation.
pub fn filter_text_with_cancel(
    source: &str,
    spec: &LogFilterSpec,
    cancel: &Cancellation,
) -> Result<FilteredLog, SearchError> {
    spec.compile()?.apply_with_cancel(source, cancel)
}

/// Compile `spec` with explicit PCRE2 limits and filter `source`.
pub fn filter_text_with_limits(
    source: &str,
    spec: &LogFilterSpec,
    limits: RegexLimits,
) -> Result<FilteredLog, SearchError> {
    spec.compile_with_limits(limits)?.apply(source)
}

/// Compile `spec` with explicit PCRE2 limits and cancellation.
pub fn filter_text_with_limits_and_cancel(
    source: &str,
    spec: &LogFilterSpec,
    limits: RegexLimits,
    cancel: &Cancellation,
) -> Result<FilteredLog, SearchError> {
    spec.compile_with_limits(limits)?
        .apply_with_cancel(source, cancel)
}

/// Temporary filter state for one source snapshot being followed/appended.
///
/// The complete source is always retained. Failed filter applications,
/// cancellations and work-limit errors never replace the previous result.
#[derive(Debug)]
pub struct LogFilterState {
    source: String,
    compiled: Option<LogFilter>,
    result: FilteredLog,
}

impl LogFilterState {
    /// Start with an unfiltered source snapshot.
    pub fn new(source: impl Into<String>) -> Self {
        let source = source.into();
        let result = FilteredLog::unfiltered(&source);
        Self {
            source,
            compiled: None,
            result,
        }
    }

    /// Start with a filter already applied.
    pub fn with_filter(
        source: impl Into<String>,
        spec: &LogFilterSpec,
    ) -> Result<Self, SearchError> {
        let mut state = Self::new(source);
        state.apply(spec)?;
        Ok(state)
    }

    /// Complete unmodified source snapshot.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Current filtered (or clear) result.
    pub fn result(&self) -> &FilteredLog {
        &self.result
    }

    /// Alias for [`LogFilterState::result`].
    pub fn filtered(&self) -> &FilteredLog {
        &self.result
    }

    /// Active filter specification, or `None` when cleared.
    pub fn filter(&self) -> Option<&LogFilterSpec> {
        self.compiled.as_ref().map(LogFilter::spec)
    }

    /// Alias for [`LogFilterState::filter`].
    pub fn filter_spec(&self) -> Option<&LogFilterSpec> {
        self.filter()
    }

    /// True while a non-empty filter is active.
    pub fn is_filtered(&self) -> bool {
        self.compiled.is_some()
    }

    /// Apply `spec` with default cancellation and PCRE2 limits.
    ///
    /// Compilation and evaluation both complete before anything is committed:
    /// an invalid regex or matching error leaves the previous filter and
    /// result untouched. An empty specification clears the filter.
    pub fn apply(&mut self, spec: &LogFilterSpec) -> Result<(), SearchError> {
        self.apply_with_options(spec, RegexLimits::default(), &Cancellation::default())
    }

    /// Apply `spec` with cancellation (default PCRE2 limits).
    pub fn apply_with_cancel(
        &mut self,
        spec: &LogFilterSpec,
        cancel: &Cancellation,
    ) -> Result<(), SearchError> {
        self.apply_with_options(spec, RegexLimits::default(), cancel)
    }

    /// Apply `spec` with explicit PCRE2 work limits.
    pub fn apply_with_limits(
        &mut self,
        spec: &LogFilterSpec,
        limits: RegexLimits,
    ) -> Result<(), SearchError> {
        self.apply_with_options(spec, limits, &Cancellation::default())
    }

    /// Apply `spec` with explicit limits and cancellation.
    pub fn apply_with_options(
        &mut self,
        spec: &LogFilterSpec,
        limits: RegexLimits,
        cancel: &Cancellation,
    ) -> Result<(), SearchError> {
        let compiled = spec.compile_with_limits(limits)?;
        let is_empty = compiled.is_empty();
        let result = if is_empty {
            FilteredLog::unfiltered(&self.source)
        } else {
            compiled.apply_with_cancel(&self.source, cancel)?
        };
        self.compiled = if is_empty { None } else { Some(compiled) };
        self.result = result;
        Ok(())
    }

    /// Remove the active filter and show the complete intact source again.
    /// Returns true when a filter was active.
    pub fn clear(&mut self) -> bool {
        let had_filter = self.compiled.take().is_some();
        self.result = FilteredLog::unfiltered(&self.source);
        had_filter
    }

    /// Alias for [`LogFilterState::clear`].
    pub fn clear_filter(&mut self) -> bool {
        self.clear()
    }

    /// Replace the complete source snapshot (for example a follow poll's
    /// retained snapshot or a rotation/truncation reset) and reapply the
    /// active filter. On error the previous source and result stay in place.
    pub fn replace_source(&mut self, source: &str) -> Result<(), SearchError> {
        self.replace_source_with_cancel(source, &Cancellation::default())
    }

    /// [`LogFilterState::replace_source`] with cancellation.
    pub fn replace_source_with_cancel(
        &mut self,
        source: &str,
        cancel: &Cancellation,
    ) -> Result<(), SearchError> {
        let result = match &self.compiled {
            Some(compiled) => compiled.apply_with_cancel(source, cancel)?,
            None => {
                cancel.check()?;
                FilteredLog::unfiltered(source)
            }
        };
        self.source = source.to_owned();
        self.result = result;
        Ok(())
    }

    /// Alias for [`LogFilterState::replace_source`], suitable for a follow
    /// append that supplies the full retained snapshot.
    pub fn update_source(&mut self, source: &str) -> Result<(), SearchError> {
        self.replace_source(source)
    }

    /// Append a newly arrived log chunk to the source and reapply the active
    /// filter. Line numbers and partial final lines are recomputed accurately.
    pub fn append(&mut self, appended: &str) -> Result<(), SearchError> {
        self.append_with_cancel(appended, &Cancellation::default())
    }

    /// [`LogFilterState::append`] with cancellation.
    pub fn append_with_cancel(
        &mut self,
        appended: &str,
        cancel: &Cancellation,
    ) -> Result<(), SearchError> {
        let mut combined = String::with_capacity(self.source.len() + appended.len());
        combined.push_str(&self.source);
        combined.push_str(appended);
        self.replace_source_with_cancel(&combined, cancel)
    }

    /// Rotation/truncation reset: replace the source with the new file's
    /// snapshot and reapply the active temporary filter. Line numbers restart
    /// at 1 relative to the new source snapshot.
    pub fn rotate(&mut self, rotated_source: &str) -> Result<(), SearchError> {
        self.replace_source(rotated_source)
    }

    /// Alias for [`LogFilterState::rotate`].
    pub fn reset(&mut self, new_source: &str) -> Result<(), SearchError> {
        self.replace_source(new_source)
    }
}

/// Alias for the stateful temporary-filter controller.
pub type LogFilterView = LogFilterState;

/// Alias for the stateful temporary-filter controller.
pub type LogFilterModel = LogFilterState;

#[cfg(test)]
mod tests {
    use super::*;

    fn spec_include_regex(pattern: &str) -> LogFilterSpec {
        LogFilterSpec::new().include_regex(pattern)
    }

    #[test]
    fn t072_literal_include_and_exclude_preserve_source_and_line_numbers() {
        let source = "10:00 INFO starting\r\n\
                      10:01 WARN disk low\n\
                      10:02 ERROR café failed\r\n\
                      10:03 DEBUG ignored\n\
                      10:04 ERROR 🦀 panic\n";
        let spec = LogFilterSpec::new()
            .include_literal("ERROR")
            .exclude_literal("café");
        let result = filter_text(source, &spec).unwrap();

        assert_eq!(result.source(), source);
        assert_eq!(result.total_source_lines(), 5);
        assert_eq!(result.visible_line_count(), 1);
        assert_eq!(result.hidden_line_count(), 4);
        assert_eq!(result.line_numbers(), vec![5]);
        assert_eq!(
            result.text(),
            "10:04 ERROR 🦀 panic\n",
            "line endings and content are preserved"
        );

        let line = &result.lines()[0];
        assert_eq!(line.line_number, 5);
        assert_eq!(line.text, "10:04 ERROR 🦀 panic");
        assert_eq!(line.line_ending, "\n");
        assert_eq!(line.full_text(), "10:04 ERROR 🦀 panic\n");
        assert!(line.highlighted);
        assert_eq!(line.highlights, vec![6..11]);
        assert_eq!(&line.text[6..11], "ERROR");
        assert_eq!(
            line.absolute_highlights(),
            vec![line.content_range.start + 6..line.content_range.start + 11]
        );
        let source_start = source.find("10:04 ERROR").unwrap();
        assert_eq!(
            line.content_range,
            source_start..source_start + "10:04 ERROR 🦀 panic".len()
        );
        assert_eq!(
            line.source_range,
            source_start..source_start + "10:04 ERROR 🦀 panic\n".len()
        );

        // Multiple includes are OR-ed and excludes remove matches from the union.
        let multi = LogFilterSpec::new()
            .include_literal("WARN")
            .include_literal("ERROR")
            .exclude_literal("café")
            .exclude_literal("panic");
        let multi_result = filter_text(source, &multi).unwrap();
        assert_eq!(multi_result.line_numbers(), vec![2]);
        assert_eq!(multi_result.text(), "10:01 WARN disk low\n");
        assert_eq!(multi_result.filter(), Some(&multi));

        // Clearing returns the complete intact source.
        let mut state = LogFilterState::with_filter(source, &spec).unwrap();
        assert!(state.is_filtered());
        assert!(state.clear_filter());
        assert!(!state.is_filtered());
        assert!(state.filter().is_none());
        assert_eq!(state.source(), source);
        assert_eq!(state.result().source(), source);
        assert_eq!(state.result().text(), source);
        assert_eq!(state.result().line_numbers(), vec![1, 2, 3, 4, 5]);
        assert!(!state.result().is_filtered());
    }

    #[test]
    fn t072_regex_include_and_exclude_filters_highlight_matches() {
        let source = "2026-12-15 INFO start\n\
                      2026-12-15 ERROR code=42\n\
                      2026-12-15 ERROR code=7\n\
                      2026-12-15 WARN code=42\n";
        let spec = LogFilterSpec::new()
            .include_regex(r"ERROR\s+code=\d+")
            .exclude_regex(r"code=7$");
        let result = filter_text(source, &spec).unwrap();
        assert_eq!(result.line_numbers(), vec![2]);
        assert_eq!(result.text(), "2026-12-15 ERROR code=42\n");
        let line = &result.lines()[0];
        assert_eq!(line.highlights.len(), 1);
        assert_eq!(&line.text[line.highlights[0].clone()], "ERROR code=42");
        assert_eq!(result.source_highlights(), line.absolute_highlights());
        assert_eq!(
            &result.text()[result.display_highlights()[0].clone()],
            "ERROR code=42"
        );

        // Per-line anchors work on CRLF content without exposing the \r.
        let crlf = "OK\r\nBAD\r\nOK\r\n";
        let anchored = filter_text(crlf, &spec_include_regex("^OK$")).unwrap();
        assert_eq!(anchored.line_numbers(), vec![1, 3]);
        assert_eq!(anchored.text(), "OK\r\nOK\r\n");
        assert_eq!(anchored.lines()[0].highlights, vec![0..2]);
        assert_eq!(anchored.lines()[1].line_number, 3);

        // Exclude-only filters keep every non-matching line and highlight none.
        let exclude_only = LogFilterSpec::new().exclude_regex(r"DEBUG|INFO");
        let kept = filter_text("INFO a\nWARN b\nDEBUG c\nERROR d\n", &exclude_only).unwrap();
        assert_eq!(kept.line_numbers(), vec![2, 4]);
        assert!(kept
            .lines()
            .iter()
            .all(|line| !line.highlighted && line.highlights.is_empty()));
    }

    #[test]
    fn t072_case_insensitive_literal_and_regex_matching_use_unicode() {
        let source = "x café y\nCAFÉ z\nλ ERROR\n";
        let literal_spec =
            LogFilterSpec::new().with_include(FilterPattern::literal("café").case_insensitive());
        let literal_result = filter_text(source, &literal_spec).unwrap();
        assert_eq!(literal_result.line_numbers(), vec![1, 2]);
        assert_eq!(literal_result.lines()[0].highlights, vec![2..7]);
        assert_eq!(literal_result.lines()[1].highlights, vec![0..5]);
        assert_eq!(&literal_result.lines()[0].text[2..7], "café");
        assert_eq!(&literal_result.lines()[1].text[0..5], "CAFÉ");

        let regex_spec =
            LogFilterSpec::new().with_include(FilterPattern::regex(r"error").case_insensitive());
        let regex_result = filter_text(source, &regex_spec).unwrap();
        assert_eq!(regex_result.line_numbers(), vec![3]);
        let line = &regex_result.lines()[0];
        assert_eq!(&line.text[line.highlights[0].clone()], "ERROR");
        assert_eq!(line.highlights[0].start, "λ ".len());
    }

    #[test]
    fn t072_overlapping_patterns_merge_highlight_ranges() {
        let source = "ABC123DEF\nxx aa-bb-aa yy\n";
        let spec = LogFilterSpec::new()
            .include_literal("BC1")
            .include_regex("[A-C]+")
            .include_literal("123")
            .include_regex("aa");
        let result = filter_text(source, &spec).unwrap();
        assert_eq!(result.line_numbers(), vec![1, 2]);
        assert_eq!(result.lines()[0].highlights, vec![0..6]);
        assert_eq!(result.lines()[1].highlights, vec![3..5, 9..11]);
        assert_eq!(&result.lines()[0].text[0..6], "ABC123");
        assert!(result.lines().iter().all(|line| line.highlighted));
    }

    #[test]
    fn t072_merge_keeps_gaps_joins_touching_and_ignores_missing_includes() {
        // Raw match ranges per pattern on "ABC123DEF":
        //   [A-C]+ -> 0..3, BC1 -> 1..4, "3D" -> 5..7, "1DE" -> none.
        let source = "ABC123DEF\n";
        let spec = LogFilterSpec::new()
            .include_regex("[A-C]+")
            .include_literal("BC1")
            .include_literal("1DE")
            .include_literal("3D");
        let result = filter_text(source, &spec).unwrap();
        let line = &result.lines()[0];
        // Overlap merges, the 4..5 gap is preserved, and an include pattern
        // that never matches contributes no highlight.
        assert_eq!(line.highlights, vec![0..4, 5..7]);
        assert_eq!(&line.text[0..4], "ABC1");
        assert_eq!(&line.text[5..7], "3D");

        // Touching ranges (end == next start) merge into one highlight.
        let touching = LogFilterSpec::new()
            .include_literal("ABC")
            .include_literal("123");
        let joined = filter_text(source, &touching).unwrap();
        assert_eq!(joined.lines()[0].highlights, vec![0..6]);

        // Only a non-matching include: the line is hidden entirely.
        let none = LogFilterSpec::new().include_literal("1DE");
        assert!(filter_text(source, &none).unwrap().lines().is_empty());
    }

    #[test]
    fn t072_invalid_regex_keeps_previous_result_and_source() {
        let source = "INFO one\nERROR two\nWARN three\n";
        let mut state = LogFilterState::new(source);
        let good = LogFilterSpec::new().include_regex("ERROR");
        state.apply(&good).unwrap();
        let previous = state.result().clone();
        assert_eq!(previous.line_numbers(), vec![2]);

        let bad = LogFilterSpec::new().include_regex("ERROR(");
        let error = state.apply(&bad).unwrap_err();
        match error {
            SearchError::InvalidQuery(message) => {
                assert!(
                    message.starts_with("Invalid regular expression"),
                    "{message}"
                );
            }
            other => panic!("expected invalid regex, got {other:?}"),
        }
        assert_eq!(
            state.result(),
            &previous,
            "invalid regex must not clear the result"
        );
        assert_eq!(state.filter(), Some(&good));
        assert_eq!(state.source(), source);

        // An invalid exclude regex fails the same way and keeps the old view.
        let bad_exclude = LogFilterSpec::new()
            .include_literal("INFO")
            .exclude_regex("[z-a]");
        assert!(matches!(
            state.apply(&bad_exclude),
            Err(SearchError::InvalidQuery(_))
        ));
        assert_eq!(state.result(), &previous);
        assert_eq!(state.filter(), Some(&good));

        // Standalone filtering rejects invalid regex without producing a view.
        assert!(matches!(
            filter_text(source, &bad),
            Err(SearchError::InvalidQuery(_))
        ));
    }

    #[test]
    fn t072_temporary_filter_survives_append_and_rotation_and_clears() {
        let source = "line1 INFO\nline2 ERROR\nline3 DEBUG\n";
        let mut state = LogFilterState::new(source);
        let spec = LogFilterSpec::new()
            .include_literal("ERROR")
            .exclude_literal("DEBUG");
        state.apply(&spec).unwrap();
        assert_eq!(state.result().text(), "line2 ERROR\n");
        assert_eq!(state.result().line_numbers(), vec![2]);

        // Append: source grows, original numbers stay accurate, filter persists.
        state.append("line4 ERROR\nline5 INFO\n").unwrap();
        assert_eq!(
            state.source(),
            "line1 INFO\nline2 ERROR\nline3 DEBUG\nline4 ERROR\nline5 INFO\n"
        );
        assert_eq!(state.result().source(), state.source());
        assert_eq!(state.result().text(), "line2 ERROR\nline4 ERROR\n");
        assert_eq!(state.result().line_numbers(), vec![2, 4]);
        assert_eq!(state.result().total_source_lines(), 5);

        // Rotation/reset: active temporary filter re-applies to the new file,
        // with line numbers relative to the new source starting at 1.
        state
            .rotate("rot1 INFO\nrot2 ERROR\nrot3 ERROR more\n")
            .unwrap();
        assert_eq!(state.filter(), Some(&spec));
        assert_eq!(state.result().text(), "rot2 ERROR\nrot3 ERROR more\n");
        assert_eq!(state.result().line_numbers(), vec![2, 3]);
        assert_eq!(
            state.result().source(),
            "rot1 INFO\nrot2 ERROR\nrot3 ERROR more\n"
        );

        // Clearing after rotation restores the full rotated source intact.
        assert!(state.clear());
        assert!(!state.is_filtered());
        assert_eq!(state.source(), "rot1 INFO\nrot2 ERROR\nrot3 ERROR more\n");
        assert_eq!(state.result().text(), state.source());
        assert_eq!(state.result().line_numbers(), vec![1, 2, 3]);
        assert!(!state.clear(), "clearing when unfiltered is a no-op");

        // A follow update can also replace the retained snapshot directly
        // (for example after bounded retention drops older lines).
        state.apply(&spec).unwrap();
        state.update_source("trim1 ERROR\n").unwrap();
        assert_eq!(state.result().text(), "trim1 ERROR\n");
        assert_eq!(state.result().line_numbers(), vec![1]);
        assert_eq!(state.source(), "trim1 ERROR\n");
    }

    #[test]
    fn t072_partial_append_line_is_recomputed_without_losing_filter() {
        let mut state =
            LogFilterState::with_filter("start\n", &spec_include_regex("^ERROR")).unwrap();
        state.append("ERR").unwrap();
        assert_eq!(state.result().text(), "");
        assert_eq!(state.result().line_numbers(), Vec::<usize>::new());
        state.append("OR next\n").unwrap();
        assert_eq!(state.source(), "start\nERROR next\n");
        assert_eq!(state.result().text(), "ERROR next\n");
        assert_eq!(state.result().line_numbers(), vec![2]);
        assert_eq!(state.result().lines()[0].highlights, vec![0..5]);
    }

    #[test]
    fn t072_cancellation_and_match_limit_preserve_previous_result() {
        let source = "INFO ok\nERROR one\n";
        let mut state = LogFilterState::new(source);
        let good = LogFilterSpec::new().include_literal("ERROR");
        state.apply(&good).unwrap();
        let previous = state.result().clone();

        // Cancellation before/during application is transactional.
        let cancel = Cancellation::default();
        cancel.cancel();
        let regex = LogFilterSpec::new().include_regex("ERROR");
        assert_eq!(
            state.apply_with_cancel(&regex, &cancel),
            Err(SearchError::Cancelled)
        );
        assert_eq!(state.result(), &previous);
        assert_eq!(state.filter(), Some(&good));

        // PCRE2 work limits propagate as errors and also keep the old view.
        let pathological = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa!";
        let mut limited = LogFilterState::new(pathological);
        let keep = LogFilterSpec::new().include_literal("a");
        limited.apply(&keep).unwrap();
        let before = limited.result().clone();
        let tight = RegexLimits {
            match_limit: 10_000,
            depth_limit: 10_000,
            heap_limit_kib: 1024,
        };
        let risky = LogFilterSpec::new().include_regex(r"^(\w+\s?)*$");
        assert_eq!(
            limited.apply_with_options(&risky, tight, &Cancellation::default()),
            Err(SearchError::MatchLimit)
        );
        assert_eq!(limited.result(), &before);
        assert_eq!(limited.filter(), Some(&keep));
        assert_eq!(limited.source(), pathological);

        // A failed append retains both the old source and previous result.
        // The active filter must be the bounded regex for the appended line to
        // hit the PCRE2 work limit; literal filters have no work limit.
        let mut following = LogFilterState::new("ok\n");
        following.apply_with_limits(&risky, tight).unwrap();
        assert_eq!(following.result().line_numbers(), vec![1]);
        let before_source = following.source().to_owned();
        let before_result = following.result().clone();
        assert_eq!(following.append(pathological), Err(SearchError::MatchLimit));
        assert_eq!(following.source(), before_source);
        assert_eq!(following.result(), &before_result);
        assert_eq!(following.filter(), Some(&risky));
        // The same failure through a full-snapshot replacement (rotation).
        assert_eq!(following.rotate(pathological), Err(SearchError::MatchLimit));
        assert_eq!(following.source(), before_source);
        assert_eq!(following.result(), &before_result);

        // A literal filter has no PCRE2 work limit, so the same append
        // succeeds and keeps the earlier source as a prefix.
        limited.append(pathological).unwrap();
        assert_eq!(limited.source(), format!("{pathological}{pathological}"));
        assert_eq!(limited.filter(), Some(&keep));
    }

    #[test]
    fn t072_filtered_rendering_helpers_keep_source_endings_and_numbering() {
        let source = "01 INFO\n02 ERROR first\r\n03 INFO\n04 INFO\n05 ERROR second\n";
        let spec = LogFilterSpec::new().include_literal("ERROR");
        let result = filter_text(source, &spec).unwrap();
        assert_eq!(result.line_numbers(), vec![2, 5]);
        assert_eq!(result.text(), "02 ERROR first\r\n05 ERROR second\n");
        assert_eq!(
            result.numbered_text(),
            "2: 02 ERROR first\r\n5: 05 ERROR second\n"
        );
        // Highlights map both to filtered text and to numbered text offsets.
        let display = result.display_highlights();
        assert_eq!(&result.text()[display[0].clone()], "ERROR");
        assert_eq!(&result.text()[display[1].clone()], "ERROR");
        let numbered = result.numbered_text();
        let numbered_highlights = result.numbered_highlights();
        assert_eq!(&numbered[numbered_highlights[0].clone()], "ERROR");
        assert_eq!(&numbered[numbered_highlights[1].clone()], "ERROR");
        assert_eq!(result.line(2).unwrap().line_number, 2);
        assert!(result.line(3).is_none());

        // Two-digit numbering is padded consistently for every visible row.
        let twelve = (1..=12)
            .map(|number| {
                if number == 2 || number == 11 {
                    format!("{number} ERROR\n")
                } else {
                    format!("{number} INFO\n")
                }
            })
            .collect::<String>();
        let filtered = filter_text(&twelve, &spec).unwrap();
        assert_eq!(filtered.numbered_text(), " 2: 2 ERROR\n11: 11 ERROR\n");
        let highlights = filtered.numbered_highlights();
        assert_eq!(&filtered.numbered_text()[highlights[0].clone()], "ERROR");
    }

    #[test]
    fn t072_parse_lines_handles_empty_crlf_and_no_final_newline() {
        assert!(parse_lines("").is_empty());
        let one = parse_lines("a");
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].line_number, 1);
        assert_eq!(one[0].text, "a");
        assert_eq!(one[0].line_ending, "");
        assert_eq!(one[0].range, 0..1);
        assert_eq!(one[0].content_range, 0..1);

        let lf = parse_lines("a\n");
        assert_eq!(lf.len(), 1, "trailing newline does not add a phantom row");
        assert_eq!(lf[0].line_ending, "\n");
        assert_eq!(lf[0].range, 0..2);

        let crlf = parse_lines("a\r\nb");
        assert_eq!(crlf.len(), 2);
        assert_eq!(crlf[0].text, "a");
        assert_eq!(crlf[0].line_ending, "\r\n");
        assert_eq!(crlf[0].range, 0..3);
        assert_eq!(crlf[0].content_range, 0..1);
        assert_eq!(crlf[1].line_number, 2);
        assert_eq!(crlf[1].text, "b");
        assert_eq!(crlf[1].line_ending, "");
        assert_eq!(crlf[1].range, 3..4);

        let blank = parse_lines("a\n\nb\n");
        assert_eq!(blank.len(), 3);
        assert_eq!(blank[1].line_number, 2);
        assert_eq!(blank[1].text, "");
        assert_eq!(blank[1].range, 2..3);
        assert_eq!(blank[2].line_number, 3);
        assert_eq!(blank[2].text, "b");

        let unfiltered = FilteredLog::unfiltered("a\r\nb");
        assert_eq!(unfiltered.text(), "a\r\nb");
        assert_eq!(unfiltered.line_numbers(), vec![1, 2]);
        assert!(!unfiltered.is_filtered());
    }

    #[test]
    fn t072_empty_patterns_are_ignored_and_empty_spec_clears() {
        let source = "one\ntwo\n";
        let empties = LogFilterSpec::new()
            .include_literal("")
            .include_regex("")
            .exclude_literal("")
            .exclude_regex("");
        assert!(empties.is_empty());
        let result = filter_text(source, &empties).unwrap();
        assert_eq!(result.text(), source);
        assert_eq!(result.line_numbers(), vec![1, 2]);
        assert!(result.filter().is_none());

        let mut state = LogFilterState::with_filter(source, &spec_include_regex("one")).unwrap();
        assert_eq!(state.result().line_numbers(), vec![1]);
        state.apply(&empties).unwrap();
        assert!(!state.is_filtered());
        assert_eq!(state.result().text(), source);
        assert_eq!(state.result().line_numbers(), vec![1, 2]);
    }
}
