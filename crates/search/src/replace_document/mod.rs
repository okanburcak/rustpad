//! Find and replace inside one document or selection (T043).
//!
//! Everything here works on an immutable [`DocumentSnapshot`] and never touches
//! GTK or the live buffer directly. The flow is:
//!
//! 1. Resolve a [`ReplaceScope`] (whole document or a non-empty selection)
//!    against the snapshot. Offsets are half-open UTF-8 byte ranges on `char`
//!    boundaries; anything else is [`SearchError::InvalidScope`].
//! 2. Find matches with the literal engine (`query.regex == false`) or the
//!    PCRE2 engine (`query.regex == true`). Matches must lie entirely inside
//!    the scope, so text outside a selection is never edited.
//! 3. Build a complete [`ReplacePlan`] *before* any write. Every replacement is
//!    expanded up front, so an invalid expression or replacement template
//!    produces an error and no edit at all.
//! 4. [`ReplacePlan::commit`] checks the plan against the live document
//!    version (document identity, revision, and the original text at every
//!    edit range) and yields one [`ReplaceTransaction`]. Applying it returns the
//!    inverse transaction, so one undo step reverses a whole Replace All.
//!
//! Replacement text rules:
//!
//! * Literal mode inserts the replacement verbatim (`$1` stays `$1`).
//! * Regex mode expands `$0`, `$n`, `${n}`, `${name}`, `$name` and `$$` with
//!   [`regex::expand_replacement`].
//! * Replace All skips matches whose replacement equals the matched text. When
//!   nothing would change the plan is `None` and no undo step is recorded.
//!
//! Navigation rules (next/previous): forward picks the first match starting
//! at or after the end of the current selection, backward the last match
//! ending at or before its start. A match equal to the current selection is
//! skipped while another candidate exists, so repeated zero-width matches
//! still advance. With wraparound the search restarts from the opposite edge
//! of the scope; when the current selection is the only match in the scope,
//! wraparound selects that same match again instead of reporting no match.
//!
//! Replace One: if the current selection is exactly a match in the scope it is
//! replaced (one undoable edit) and the caller selects
//! [`ReplacePlan::selection_after`] then calls Find Next on the new snapshot.
//! Otherwise no edit occurs and the next match is selected first.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;

use rustpad_contracts::Version;

use crate::literal::{self, Direction, NavigationHit};
use crate::{regex, Cancellation, CapturedMatch, SearchError, SearchQuery};

#[cfg(test)]
mod tests;

/// Immutable document text tagged with the version it was taken from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentSnapshot<'a> {
    pub version: Version,
    pub text: &'a str,
}

impl<'a> DocumentSnapshot<'a> {
    pub fn new(version: Version, text: &'a str) -> Self {
        Self { version, text }
    }
}

/// Where Find/Replace operates inside one document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ReplaceScope {
    #[default]
    Document,
    /// A non-empty selection in snapshot byte offsets.
    Selection(Range<usize>),
}

impl ReplaceScope {
    /// Absolute byte range of the scope in `text`, validated.
    pub fn resolve(&self, text: &str) -> Result<Range<usize>, SearchError> {
        match self {
            Self::Document => Ok(0..text.len()),
            Self::Selection(range) => {
                if range.is_empty() {
                    return Err(SearchError::InvalidScope);
                }
                literal::validate_scope(text, range)?;
                Ok(range.clone())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplaceError {
    Search(SearchError),
    /// The plan belongs to another document.
    WrongDocument,
    /// The document revision changed after the plan was built.
    StaleRevision,
    /// The text at an edit range no longer matches what was planned.
    ChangedText,
}

impl From<SearchError> for ReplaceError {
    fn from(error: SearchError) -> Self {
        Self::Search(error)
    }
}

impl fmt::Display for ReplaceError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Search(error) => fmt::Display::fmt(error, out),
            Self::WrongDocument => out.write_str("The replacement belongs to another document"),
            Self::StaleRevision => {
                out.write_str("The document changed; search again before replacing")
            }
            Self::ChangedText => out.write_str("The text to replace has changed"),
        }
    }
}

impl std::error::Error for ReplaceError {}

/// One planned edit: `original` is the snapshot text at `range`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub range: Range<usize>,
    pub original: String,
    pub replacement: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplaceKind {
    One,
    All,
}

impl ReplaceKind {
    /// Undo-history label.
    pub fn label(self) -> &'static str {
        match self {
            Self::One => "Replace",
            Self::All => "Replace All",
        }
    }
}

/// A fully expanded set of edits for one snapshot. Nothing is written yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplacePlan {
    pub source: Version,
    pub kind: ReplaceKind,
    /// Scope in source-snapshot offsets.
    pub scope: Range<usize>,
    /// Sorted, non-overlapping edits inside `scope`.
    pub edits: Vec<TextEdit>,
    /// Number of matches found in the scope (including unchanged ones).
    pub match_count: usize,
}

impl ReplacePlan {
    /// Net change in byte length after applying the plan.
    pub fn len_delta(&self) -> isize {
        self.edits
            .iter()
            .map(|edit| edit.replacement.len() as isize - edit.original.len() as isize)
            .sum()
    }

    /// The scope translated to post-edit offsets (keeps a selection scope
    /// selected after Replace All).
    pub fn scope_after(&self) -> Range<usize> {
        let end = (self.scope.end as isize + self.len_delta()) as usize;
        self.scope.start..end
    }

    /// For Replace One: the inserted text in post-edit offsets.
    pub fn selection_after(&self) -> Option<Range<usize>> {
        let edit = self.edits.last()?;
        let start = (edit.range.start as isize + self.len_delta()
            - (edit.replacement.len() as isize - edit.original.len() as isize))
            as usize;
        Some(start..start + edit.replacement.len())
    }

    /// Check the plan against the live document without consuming it.
    pub fn validate(&self, current: DocumentSnapshot<'_>) -> Result<(), ReplaceError> {
        if current.version.document != self.source.document {
            return Err(ReplaceError::WrongDocument);
        }
        if current.version.revision != self.source.revision {
            return Err(ReplaceError::StaleRevision);
        }
        if self.scope.end > current.text.len()
            || self
                .edits
                .iter()
                .any(|edit| current.text.get(edit.range.clone()) != Some(edit.original.as_str()))
        {
            return Err(ReplaceError::ChangedText);
        }
        Ok(())
    }

    /// Validate against the live document and produce one undoable transaction.
    pub fn commit(self, current: DocumentSnapshot<'_>) -> Result<ReplaceTransaction, ReplaceError> {
        self.validate(current)?;
        Ok(ReplaceTransaction {
            label: self.kind.label(),
            edits: self.edits,
        })
    }
}

/// A group of edits applied and undone as one step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaceTransaction {
    pub label: &'static str,
    /// Sorted, non-overlapping edits in pre-apply offsets.
    pub edits: Vec<TextEdit>,
}

impl ReplaceTransaction {
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    /// Check every edit against `text` without changing it.
    pub fn check(&self, text: &str) -> Result<(), ReplaceError> {
        let mut last_end = 0;
        for edit in &self.edits {
            if edit.range.start < last_end
                || text.get(edit.range.clone()) != Some(edit.original.as_str())
            {
                return Err(ReplaceError::ChangedText);
            }
            last_end = edit.range.end;
        }
        Ok(())
    }

    /// The transaction that restores the pre-apply text from the post-apply text.
    pub fn inverse(&self) -> ReplaceTransaction {
        let mut delta = 0isize;
        let mut edits = Vec::with_capacity(self.edits.len());
        for edit in &self.edits {
            let start = (edit.range.start as isize + delta) as usize;
            edits.push(TextEdit {
                range: start..start + edit.replacement.len(),
                original: edit.replacement.clone(),
                replacement: edit.original.clone(),
            });
            delta += edit.replacement.len() as isize - edit.original.len() as isize;
        }
        ReplaceTransaction {
            label: self.label,
            edits,
        }
    }

    /// Apply all edits atomically. On any mismatch `text` is left untouched.
    /// Returns the inverse transaction to push on the undo stack.
    pub fn apply(&self, text: &mut String) -> Result<ReplaceTransaction, ReplaceError> {
        self.check(text)?;
        for edit in self.edits.iter().rev() {
            text.replace_range(edit.range.clone(), &edit.replacement);
        }
        Ok(self.inverse())
    }
}

fn literal_capture(range: Range<usize>) -> CapturedMatch {
    CapturedMatch {
        groups: vec![Some(range.clone())],
        range,
        names: BTreeMap::new(),
    }
}

/// All matches of `query` inside `scope`, using the literal or regex engine.
pub fn find_matches(
    snapshot: DocumentSnapshot<'_>,
    query: &SearchQuery,
    scope: &ReplaceScope,
    cancel: &Cancellation,
) -> Result<Vec<CapturedMatch>, ReplaceError> {
    let range = scope.resolve(snapshot.text)?;
    if query.regex {
        Ok(regex::find_all(snapshot.text, query, range, cancel)?)
    } else {
        Ok(literal::find_all(snapshot.text, query, range, cancel)?
            .into_iter()
            .map(literal_capture)
            .collect())
    }
}

fn pick(
    matches: &[CapturedMatch],
    current: &Range<usize>,
    direction: Direction,
    wrap: bool,
) -> Option<(usize, bool)> {
    let total = matches.len();
    if total == 0 {
        return None;
    }
    let found = match direction {
        Direction::Forward => matches
            .iter()
            .position(|m| m.range.start >= current.end && m.range != *current),
        Direction::Backward => matches
            .iter()
            .rposition(|m| m.range.end <= current.start && m.range != *current),
    };
    match (found, direction) {
        (Some(index), _) => Some((index, false)),
        (None, _) if !wrap => None,
        (None, Direction::Forward) => {
            // Prefer another match, but a scope with a single match (or only
            // the current match) wraps to that match rather than reporting
            // "No matches".
            let index = matches
                .iter()
                .position(|m| m.range != *current)
                .unwrap_or(0);
            Some((index, true))
        }
        (None, Direction::Backward) => {
            let index = matches
                .iter()
                .rposition(|m| m.range != *current)
                .unwrap_or(total - 1);
            Some((index, true))
        }
    }
}

fn validate_current(text: &str, current: &Range<usize>) -> Result<(), SearchError> {
    literal::validate_scope(text, current)
}

/// Next/previous match relative to the current selection `current`.
pub fn find_adjacent(
    snapshot: DocumentSnapshot<'_>,
    query: &SearchQuery,
    scope: &ReplaceScope,
    current: Range<usize>,
    direction: Direction,
    wrap: bool,
    cancel: &Cancellation,
) -> Result<Option<NavigationHit>, ReplaceError> {
    validate_current(snapshot.text, &current)?;
    let matches = find_matches(snapshot, query, scope, cancel)?;
    Ok(
        pick(&matches, &current, direction, wrap).map(|(index, wrapped)| NavigationHit {
            version: snapshot.version,
            range: matches[index].range.clone(),
            index,
            total: matches.len(),
            wrapped,
        }),
    )
}

pub fn find_next(
    snapshot: DocumentSnapshot<'_>,
    query: &SearchQuery,
    scope: &ReplaceScope,
    current: Range<usize>,
    wrap: bool,
    cancel: &Cancellation,
) -> Result<Option<NavigationHit>, ReplaceError> {
    find_adjacent(
        snapshot,
        query,
        scope,
        current,
        Direction::Forward,
        wrap,
        cancel,
    )
}

pub fn find_previous(
    snapshot: DocumentSnapshot<'_>,
    query: &SearchQuery,
    scope: &ReplaceScope,
    current: Range<usize>,
    wrap: bool,
    cancel: &Cancellation,
) -> Result<Option<NavigationHit>, ReplaceError> {
    find_adjacent(
        snapshot,
        query,
        scope,
        current,
        Direction::Backward,
        wrap,
        cancel,
    )
}

fn expand(
    text: &str,
    query: &SearchQuery,
    matched: &CapturedMatch,
    replacement: &str,
) -> Result<String, SearchError> {
    if query.regex {
        regex::expand_replacement(text, matched, replacement)
    } else {
        Ok(replacement.to_owned())
    }
}

fn edit_for(
    text: &str,
    query: &SearchQuery,
    matched: &CapturedMatch,
    replacement: &str,
) -> Result<TextEdit, SearchError> {
    Ok(TextEdit {
        range: matched.range.clone(),
        original: text[matched.range.clone()].to_owned(),
        replacement: expand(text, query, matched, replacement)?,
    })
}

/// Build a Replace All plan. Returns `None` when no text would change.
/// Every replacement is expanded before returning, so errors mean no edit.
pub fn plan_replace_all(
    snapshot: DocumentSnapshot<'_>,
    query: &SearchQuery,
    replacement: &str,
    scope: &ReplaceScope,
    cancel: &Cancellation,
) -> Result<Option<ReplacePlan>, ReplaceError> {
    let range = scope.resolve(snapshot.text)?;
    let matches = find_matches(snapshot, query, scope, cancel)?;
    if query.regex {
        regex::validate_replacement(query, replacement)?;
    }
    let mut edits = Vec::with_capacity(matches.len());
    for (count, matched) in matches.iter().enumerate() {
        if count % 1024 == 0 {
            cancel.check()?;
        }
        let edit = edit_for(snapshot.text, query, matched, replacement)?;
        if edit.original != edit.replacement {
            edits.push(edit);
        }
    }
    cancel.check()?;
    if edits.is_empty() {
        return Ok(None);
    }
    Ok(Some(ReplacePlan {
        source: snapshot.version,
        kind: ReplaceKind::All,
        scope: range,
        edits,
        match_count: matches.len(),
    }))
}

/// Result of a Replace One request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplaceOneOutcome {
    /// The current selection was a match: commit this plan, select
    /// [`ReplacePlan::selection_after`] and then Find Next on the new snapshot.
    Replace(ReplacePlan),
    /// The selection was not a match: nothing is edited, select this match.
    Select(NavigationHit),
    NoMatch,
}

/// Replace the current selection if it is a match, otherwise select the next one.
pub fn plan_replace_one(
    snapshot: DocumentSnapshot<'_>,
    query: &SearchQuery,
    replacement: &str,
    scope: &ReplaceScope,
    current: Range<usize>,
    wrap: bool,
    cancel: &Cancellation,
) -> Result<ReplaceOneOutcome, ReplaceError> {
    validate_current(snapshot.text, &current)?;
    let range = scope.resolve(snapshot.text)?;
    let matches = find_matches(snapshot, query, scope, cancel)?;
    if query.regex {
        regex::validate_replacement(query, replacement)?;
    }
    if let Some(matched) = matches.iter().find(|m| m.range == current) {
        let edit = edit_for(snapshot.text, query, matched, replacement)?;
        return Ok(ReplaceOneOutcome::Replace(ReplacePlan {
            source: snapshot.version,
            kind: ReplaceKind::One,
            scope: range,
            edits: vec![edit],
            match_count: 1,
        }));
    }
    Ok(match pick(&matches, &current, Direction::Forward, wrap) {
        Some((index, wrapped)) => ReplaceOneOutcome::Select(NavigationHit {
            version: snapshot.version,
            range: matches[index].range.clone(),
            index,
            total: matches.len(),
            wrapped,
        }),
        None => ReplaceOneOutcome::NoMatch,
    })
}
