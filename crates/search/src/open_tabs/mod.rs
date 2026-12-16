//! Search and replace across open tabs (T044).
//!
//! The search runs on immutable [`TabSnapshot`]s captured on the GTK thread:
//! saved tabs, modified tabs and unnamed tabs alike, always using the buffer
//! text (including unsaved changes) rather than the file on disk. The search
//! itself never touches live documents, so it can run on a worker thread.
//!
//! # Identity rules
//!
//! * Every result, hit and planned edit is keyed by the snapshot [`Version`]
//!   (document ID + revision). Paths and labels are carried for display only
//!   and are never used to find a target. Document IDs are never reused, so a
//!   tab closed during a query can never be confused with a tab opened later,
//!   even one with the same title or position.
//! * Duplicate snapshots of the same document are searched once (first wins)
//!   and the skipped IDs are reported.
//! * Before activation ([`resolve_hit`]) or writing ([`apply_approved`]) the
//!   live version is checked through [`TabTransactions`]. A closed tab is
//!   reported as `Closed`; a tab edited after its snapshot is reported as
//!   `Stale`. Neither is redirected or rebased.
//!
//! # Replacement rules
//!
//! * [`preview_replacements`] builds the full plan per tab before any write.
//!   Literal queries insert the replacement verbatim; regex queries expand
//!   `$1`, `${name}`, `$$`... with [`crate::regex::expand_replacement`].
//! * [`apply_approved`] applies, per approved tab, the selected edits as **one**
//!   [`Edit`] spanning the first to the last selected match. Text between the
//!   selected matches is copied from the snapshot, which is identical to the
//!   live text because the revision is checked first. The host applies the
//!   edit as exactly one undo unit, so every tab undoes independently.
//! * A tab whose selected edits would produce identical text is reported as
//!   `Unchanged` and is not written (no undo entry, no revision change).
//!
//! # Positions
//!
//! Ranges are half-open UTF-8 byte offsets into the snapshot. `line` and
//! `column` are one-based; columns count Unicode scalars and CRLF counts as a
//! single line break (the same rules as `rustpad_contracts::Diagnostic::at`).

use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use rustpad_contracts::{CommandError, DocumentId, Edit, Version};

use crate::regex::CompiledRegex;
use crate::{
    literal, regex, Cancellation, CapturedMatch, SearchError, SearchHit, SearchQuery, SearchTarget,
};

#[cfg(test)]
mod tests;

/// Default maximum number of hits per progress batch.
pub const DEFAULT_BATCH_SIZE: usize = 256;
/// Maximum number of scalars in a hit preview (excluding ellipses).
pub const PREVIEW_MAX_CHARS: usize = 160;
/// Scalars of context kept before the match when a long line is shortened.
const PREVIEW_CONTEXT_BEFORE: usize = 40;

/// Immutable copy of one open tab, captured on the GTK thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabSnapshot {
    pub version: Version,
    /// `None` for unnamed (never saved) tabs. Display only.
    pub path: Option<PathBuf>,
    /// Tab title for display. Never used as an identifier.
    pub label: String,
    /// Whether the buffer had unsaved changes when captured.
    pub modified: bool,
    /// Buffer text, including unsaved changes.
    pub text: Arc<str>,
}

impl TabSnapshot {
    pub fn new(
        version: Version,
        path: Option<PathBuf>,
        label: impl Into<String>,
        modified: bool,
        text: impl Into<Arc<str>>,
    ) -> Self {
        Self {
            version,
            path,
            label: label.into(),
            modified,
            text: text.into(),
        }
    }

    pub fn document(&self) -> DocumentId {
        self.version.document
    }

    pub fn is_unnamed(&self) -> bool {
        self.path.is_none()
    }
}

/// Port to the live tabs, implemented by the app over the tab host and the
/// per-tab editor engines. Called on the GTK thread only.
pub trait TabTransactions {
    /// Live version of an open document, or `None` once it is closed.
    fn live_version(&self, document: DocumentId) -> Option<Version>;
    /// Apply `edit` as exactly one undo unit, only if `expected` is current.
    /// Mirrors `EditorEngine::replace`.
    fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError>;
}

/// One match inside one tab snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabMatch {
    pub range: Range<usize>,
    pub line: usize,
    pub column: usize,
    pub preview: String,
    /// Capture groups for regex queries; `None` for literal queries.
    pub captures: Option<CapturedMatch>,
}

/// All matches of one tab, tied to the snapshot they were found in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabResults {
    pub snapshot: TabSnapshot,
    pub matches: Vec<TabMatch>,
}

impl TabResults {
    pub fn version(&self) -> Version {
        self.snapshot.version
    }

    pub fn hits(&self) -> Vec<SearchHit> {
        self.matches
            .iter()
            .map(|found| hit_for(self.snapshot.version, found))
            .collect()
    }
}

/// Completed open-tab search. Only tabs with at least one match are listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenTabsResults {
    pub query: SearchQuery,
    pub tabs: Vec<TabResults>,
    /// Number of distinct tabs searched.
    pub searched_tabs: usize,
    /// Documents that appeared more than once in the input and were skipped.
    pub duplicates_skipped: Vec<DocumentId>,
}

impl OpenTabsResults {
    pub fn total_matches(&self) -> usize {
        self.tabs.iter().map(|tab| tab.matches.len()).sum()
    }

    pub fn tab(&self, document: DocumentId) -> Option<&TabResults> {
        self.tabs
            .iter()
            .find(|tab| tab.snapshot.version.document == document)
    }

    pub fn hits(&self) -> Vec<SearchHit> {
        self.tabs.iter().flat_map(TabResults::hits).collect()
    }
}

/// Progress report delivered while searching. `hits` holds at most the
/// requested batch size; it may be empty when only progress changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenTabsProgress {
    pub searched_tabs: usize,
    pub total_tabs: usize,
    pub hits: Vec<SearchHit>,
}

fn hit_for(version: Version, found: &TabMatch) -> SearchHit {
    SearchHit {
        target: SearchTarget::Document(version),
        range: found.range.clone(),
        line: found.line,
        column: found.column,
        preview: found.preview.clone(),
    }
}

/// Search every snapshot. See [`search_open_tabs_batched`].
pub fn search_open_tabs(
    snapshots: &[TabSnapshot],
    query: &SearchQuery,
    cancel: &Cancellation,
) -> Result<OpenTabsResults, SearchError> {
    search_open_tabs_batched(snapshots, query, cancel, DEFAULT_BATCH_SIZE, &mut |_| {})
}

/// Search every snapshot, reporting hits in batches of at most `batch_size`
/// (minimum 1). Cancellation is checked between tabs, inside the matchers and
/// before every batch; a cancelled search returns `Err(Cancelled)` and emits
/// no further batches, so it cannot leak results into a later panel.
pub fn search_open_tabs_batched(
    snapshots: &[TabSnapshot],
    query: &SearchQuery,
    cancel: &Cancellation,
    batch_size: usize,
    on_progress: &mut dyn FnMut(OpenTabsProgress),
) -> Result<OpenTabsResults, SearchError> {
    cancel.check()?;
    let batch_size = batch_size.max(1);

    let mut seen = HashSet::new();
    let mut duplicates_skipped = Vec::new();
    let mut unique = Vec::with_capacity(snapshots.len());
    for snapshot in snapshots {
        if seen.insert(snapshot.document()) {
            unique.push(snapshot);
        } else {
            duplicates_skipped.push(snapshot.document());
        }
    }
    let total_tabs = unique.len();

    // Compile once so an invalid pattern fails before any tab is reported.
    let compiled = if query.regex && !query.text.is_empty() {
        Some(CompiledRegex::compile(query)?)
    } else {
        None
    };

    let mut tabs = Vec::new();
    for (index, snapshot) in unique.into_iter().enumerate() {
        cancel.check()?;
        let text: &str = &snapshot.text;
        let found: Vec<(Range<usize>, Option<CapturedMatch>)> = if query.text.is_empty() {
            Vec::new()
        } else if let Some(compiled) = &compiled {
            compiled
                .find_all(text, 0..text.len(), cancel)?
                .into_iter()
                .map(|m| (m.range.clone(), Some(m)))
                .collect()
        } else {
            literal::find_all(text, query, 0..text.len(), cancel)?
                .into_iter()
                .map(|range| (range, None))
                .collect()
        };

        let mut locator = Locator::new(text);
        let mut matches = Vec::with_capacity(found.len());
        for (range, captures) in found {
            let (line, column, line_start) = locator.advance(range.start);
            let preview = preview(text, line_start, range.start);
            matches.push(TabMatch {
                range,
                line,
                column,
                preview,
                captures,
            });
        }

        let searched_tabs = index + 1;
        let mut emitted_any = false;
        for chunk in matches.chunks(batch_size) {
            cancel.check()?;
            on_progress(OpenTabsProgress {
                searched_tabs,
                total_tabs,
                hits: chunk
                    .iter()
                    .map(|found| hit_for(snapshot.version, found))
                    .collect(),
            });
            emitted_any = true;
        }
        if !emitted_any {
            cancel.check()?;
            on_progress(OpenTabsProgress {
                searched_tabs,
                total_tabs,
                hits: Vec::new(),
            });
        }
        if !matches.is_empty() {
            tabs.push(TabResults {
                snapshot: snapshot.clone(),
                matches,
            });
        }
    }
    cancel.check()?;
    Ok(OpenTabsResults {
        query: query.clone(),
        tabs,
        searched_tabs: total_tabs,
        duplicates_skipped,
    })
}

/// Incremental line/column tracker for sorted offsets.
struct Locator<'a> {
    text: &'a str,
    pos: usize,
    line: usize,
    column: usize,
    line_start: usize,
    after_cr: bool,
}

impl<'a> Locator<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            pos: 0,
            line: 1,
            column: 1,
            line_start: 0,
            after_cr: false,
        }
    }

    /// Advance to `to` (must be >= previous offsets) and return
    /// `(line, column, byte offset of the line start)`.
    fn advance(&mut self, to: usize) -> (usize, usize, usize) {
        let text = self.text;
        if to > self.pos {
            for ch in text[self.pos..to].chars() {
                let width = ch.len_utf8();
                match ch {
                    '\n' if self.after_cr => self.line_start = self.pos + width,
                    '\r' | '\n' => {
                        self.line += 1;
                        self.column = 1;
                        self.line_start = self.pos + width;
                    }
                    _ => self.column += 1,
                }
                self.after_cr = ch == '\r';
                self.pos += width;
            }
        }
        (self.line, self.column, self.line_start)
    }
}

/// The line containing `at`, shortened around `at` when it is long.
fn preview(text: &str, line_start: usize, at: usize) -> String {
    let rest = &text[line_start..];
    let line_end = line_start + rest.find(['\r', '\n']).unwrap_or(rest.len());
    // A match starting on the LF of a CRLF pair belongs to the next line.
    let line_end = line_end.max(at.min(text.len()));
    let line = &text[line_start..line_end];
    if line.chars().count() <= PREVIEW_MAX_CHARS {
        return line.trim_end().to_owned();
    }
    let before = &text[line_start..at];
    let skip = before
        .chars()
        .count()
        .saturating_sub(PREVIEW_CONTEXT_BEFORE);
    let window_start = line_start
        + before
            .char_indices()
            .nth(skip)
            .map_or(before.len(), |(offset, _)| offset);
    let window = &text[window_start..line_end];
    let mut out = String::new();
    if window_start > line_start {
        out.push('…');
    }
    let mut chars = window.chars();
    out.extend(chars.by_ref().take(PREVIEW_MAX_CHARS));
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// One planned replacement, shown in the preview before anything is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedEdit {
    pub range: Range<usize>,
    pub line: usize,
    pub column: usize,
    pub original: String,
    pub replacement: String,
}

/// Replacement plan for one tab, tied to its snapshot version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabReplacementPlan {
    pub snapshot: TabSnapshot,
    pub edits: Vec<PlannedEdit>,
}

impl TabReplacementPlan {
    pub fn version(&self) -> Version {
        self.snapshot.version
    }

    /// The full snapshot text after applying every planned edit (for preview).
    pub fn preview_text(&self) -> String {
        let all: Vec<usize> = (0..self.edits.len()).collect();
        let text: &str = &self.snapshot.text;
        match self.combined_edit(&all) {
            Some(edit) => {
                let mut out = text.to_owned();
                out.replace_range(edit.range, &edit.replacement);
                out
            }
            None => text.to_owned(),
        }
    }

    /// One edit covering the selected (sorted, deduplicated, valid) indices.
    fn combined_edit(&self, selected: &[usize]) -> Option<Edit> {
        let first = self.edits.get(*selected.first()?)?.range.start;
        let last = self.edits.get(*selected.last()?)?.range.end;
        let text: &str = &self.snapshot.text;
        let mut replacement = String::new();
        let mut cursor = first;
        for &index in selected {
            let edit = &self.edits[index];
            replacement.push_str(&text[cursor..edit.range.start]);
            replacement.push_str(&edit.replacement);
            cursor = edit.range.end;
        }
        Some(Edit {
            range: first..last,
            replacement,
        })
    }
}

/// Replacement preview for every tab with matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplacementPreview {
    /// Query the replacements were built for (display/confirmation only).
    pub query: SearchQuery,
    /// Replacement template, before capture expansion.
    pub replacement: String,
    pub tabs: Vec<TabReplacementPlan>,
}

impl ReplacementPreview {
    pub fn query(&self) -> &SearchQuery {
        &self.query
    }

    pub fn replacement(&self) -> &str {
        &self.replacement
    }

    pub fn tab(&self, document: DocumentId) -> Option<&TabReplacementPlan> {
        self.tabs
            .iter()
            .find(|plan| plan.snapshot.version.document == document)
    }

    pub fn total_edits(&self) -> usize {
        self.tabs.iter().map(|plan| plan.edits.len()).sum()
    }
}

/// Build the full replacement plan for every tab before anything is written.
/// An invalid replacement template fails the whole preview.
pub fn preview_replacements(
    results: &OpenTabsResults,
    replacement: &str,
    cancel: &Cancellation,
) -> Result<ReplacementPreview, SearchError> {
    cancel.check()?;
    if results.query.regex {
        regex::validate_replacement(&results.query, replacement)?;
    }
    let mut tabs = Vec::with_capacity(results.tabs.len());
    for tab in &results.tabs {
        cancel.check()?;
        let text: &str = &tab.snapshot.text;
        let mut edits = Vec::with_capacity(tab.matches.len());
        let mut previous_end = 0;
        for found in &tab.matches {
            let range = found.range.clone();
            if range.start < previous_end || text.get(range.clone()).is_none() {
                return Err(SearchError::InvalidScope);
            }
            previous_end = range.end;
            let expanded = match &found.captures {
                Some(captures) => regex::expand_replacement(text, captures, replacement)?,
                None => replacement.to_owned(),
            };
            edits.push(PlannedEdit {
                original: text[range.clone()].to_owned(),
                range,
                line: found.line,
                column: found.column,
                replacement: expanded,
            });
        }
        tabs.push(TabReplacementPlan {
            snapshot: tab.snapshot.clone(),
            edits,
        });
    }
    Ok(ReplacementPreview {
        query: results.query.clone(),
        replacement: replacement.to_owned(),
        tabs,
    })
}

/// Which planned edits of a tab the user approved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditSelection {
    All,
    /// Indices into `TabReplacementPlan::edits`.
    Only(Vec<usize>),
}

/// User approval for one tab, identified by the previewed snapshot version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabApproval {
    pub version: Version,
    pub edits: EditSelection,
}

impl TabApproval {
    pub fn all(version: Version) -> Self {
        Self {
            version,
            edits: EditSelection::All,
        }
    }

    pub fn only(version: Version, indices: impl Into<Vec<usize>>) -> Self {
        Self {
            version,
            edits: EditSelection::Only(indices.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabApplyStatus {
    /// Written as one undo unit.
    Applied {
        version: Version,
        replacements: usize,
    },
    /// The selected replacements equal the original text; nothing written.
    Unchanged,
    /// The approval selected no edits; nothing written.
    NothingSelected,
    /// The tab was closed after the search.
    Closed,
    /// The tab changed after the search; re-run the search.
    Stale { current: Version },
    /// The approval names a document or revision that is not in the preview.
    NotInPreview,
    /// The same document was approved more than once; only the first is used.
    DuplicateApproval,
    /// An approved edit index does not exist in the plan.
    InvalidSelection,
    /// The host rejected the edit for another reason.
    Failed(CommandError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabApplyReport {
    pub document: DocumentId,
    /// Display label from the preview (empty when not in the preview).
    pub label: String,
    pub status: TabApplyStatus,
}

/// Apply the approved edits, one undo unit per tab, in approval order.
/// Tabs that are not approved are never touched.
pub fn apply_approved(
    preview: &ReplacementPreview,
    approvals: &[TabApproval],
    host: &dyn TabTransactions,
) -> Vec<TabApplyReport> {
    let mut handled = HashSet::new();
    approvals
        .iter()
        .map(|approval| {
            let document = approval.version.document;
            let plan = preview.tab(document);
            let label = plan.map(|p| p.snapshot.label.clone()).unwrap_or_default();
            let status = if !handled.insert(document) {
                TabApplyStatus::DuplicateApproval
            } else {
                match plan {
                    Some(plan) if plan.version() == approval.version => {
                        apply_one(plan, &approval.edits, host)
                    }
                    _ => TabApplyStatus::NotInPreview,
                }
            };
            TabApplyReport {
                document,
                label,
                status,
            }
        })
        .collect()
}

fn apply_one(
    plan: &TabReplacementPlan,
    selection: &EditSelection,
    host: &dyn TabTransactions,
) -> TabApplyStatus {
    let expected = plan.version();
    let selected: Vec<usize> = match selection {
        EditSelection::All => (0..plan.edits.len()).collect(),
        EditSelection::Only(indices) => {
            let mut indices = indices.clone();
            indices.sort_unstable();
            indices.dedup();
            if indices.iter().any(|&index| index >= plan.edits.len()) {
                return TabApplyStatus::InvalidSelection;
            }
            indices
        }
    };
    if selected.is_empty() {
        return TabApplyStatus::NothingSelected;
    }
    match host.live_version(expected.document) {
        None => return TabApplyStatus::Closed,
        Some(current) if current != expected => return TabApplyStatus::Stale { current },
        Some(_) => {}
    }
    let Some(edit) = plan.combined_edit(&selected) else {
        return TabApplyStatus::InvalidSelection;
    };
    if plan.snapshot.text.get(edit.range.clone()) == Some(edit.replacement.as_str()) {
        return TabApplyStatus::Unchanged;
    }
    match host.replace(expected, &edit) {
        Ok(version) => TabApplyStatus::Applied {
            version,
            replacements: selected.len(),
        },
        Err(CommandError::WrongDocument) => TabApplyStatus::Closed,
        Err(CommandError::StaleRevision) => match host.live_version(expected.document) {
            Some(current) => TabApplyStatus::Stale { current },
            None => TabApplyStatus::Closed,
        },
        Err(other) => TabApplyStatus::Failed(other),
    }
}

/// Outcome of activating a hit from the results panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HitResolution {
    /// The tab is open at the searched revision; select `range` in `version`.
    Current {
        version: Version,
        range: Range<usize>,
    },
    /// The tab was closed. Never redirected to another tab.
    Closed,
    /// The tab changed since the search; offsets are no longer valid.
    Stale { current: Version },
    /// The hit belongs to a file search, not an open tab.
    NotADocument,
}

/// Check a hit against the live tabs before selecting it.
pub fn resolve_hit(hit: &SearchHit, host: &dyn TabTransactions) -> HitResolution {
    let SearchTarget::Document(version) = &hit.target else {
        return HitResolution::NotADocument;
    };
    match host.live_version(version.document) {
        None => HitResolution::Closed,
        Some(current) if current != *version => HitResolution::Stale { current },
        Some(_) => HitResolution::Current {
            version: *version,
            range: hit.range.clone(),
        },
    }
}
