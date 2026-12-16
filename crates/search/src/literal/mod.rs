//! Literal (non-regex) matching on immutable text snapshots.
//!
//! All offsets are half-open UTF-8 byte ranges into the snapshot text, and
//! every returned range starts and ends on a `char` boundary.
//!
//! # Matching rules
//!
//! * **Empty query** – yields no matches (never zero-width matches), and the
//!   navigation helpers return `None`.
//! * **Scope** – the scope must satisfy `start <= end <= text.len()` with both
//!   ends on `char` boundaries, otherwise [`SearchError::InvalidScope`] is
//!   returned. A match must lie entirely inside the scope; matches straddling
//!   a selection edge are excluded.
//! * **Order** – matches are sorted, non-overlapping and leftmost-first: after
//!   an accepted match the scan resumes at its end. A candidate rejected by the
//!   whole-word rule does not consume text; the scan resumes one scalar later.
//! * **Case-insensitive comparison** – each Unicode scalar is compared after a
//!   locale-independent *simple* (one scalar to one scalar) case fold, see
//!   [`fold_char`]. A fold never changes the number of scalars, so a match
//!   covers exactly as many scalars as the query, although its byte length may
//!   differ (for example `K` KELVIN SIGN is three bytes but matches `k`).
//!   Multi-scalar expansions such as `ß` ↔ `ss` are deliberately not applied.
//! * **Dotted and dotless I** – the rules follow Unicode simple case folding
//!   without the Turkic (`T`) mappings, regardless of the user locale:
//!   - `I` (U+0049) and `i` (U+0069) match each other;
//!   - `İ` (U+0130, capital I with dot above) matches only itself;
//!   - `ı` (U+0131, small dotless i) matches only itself.
//!
//!   With case sensitivity enabled every scalar matches only itself.
//! * **Whole word** – word characters are `char::is_alphanumeric` plus `_`.
//!   When the first matched scalar is a word character, the scalar before the
//!   match in the *full text* (not just the scope) must not be a word
//!   character; the same applies symmetrically at the end. Edges of the query
//!   that are not word characters impose no constraint, mirroring `\b`.
//! * **Navigation** – [`find_next`] and [`find_previous`] step through the
//!   same match set that [`find_all`] reports, so highlighted matches and the
//!   "n of m" counter stay consistent. Forward search returns the first match
//!   starting at or after `from` (pass the selection end); backward search
//!   returns the last match ending at or before `from` (pass the selection
//!   start). `from` is clamped into the scope. With wraparound enabled the
//!   search continues from the opposite edge of the *scope* and the result is
//!   flagged as `wrapped`.
//! * **Revisions** – navigation and the tagged variants carry the
//!   [`Version`] of the snapshot that produced them; callers must drop
//!   results whose version is no longer current.

use std::ops::Range;

use rustpad_contracts::Version;

use crate::{Cancellation, SearchError, SearchQuery};

#[cfg(test)]
mod tests;

/// Number of scanned scalars/candidates between cancellation checks.
const CANCEL_STRIDE: usize = 4096;

/// An immutable text snapshot tagged with the document version it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot<'a> {
    pub version: Version,
    pub text: &'a str,
}

impl<'a> Snapshot<'a> {
    pub fn new(version: Version, text: &'a str) -> Self {
        Self { version, text }
    }

    /// The scope covering the whole snapshot.
    pub fn document_scope(&self) -> Range<usize> {
        0..self.text.len()
    }
}

/// A match range tagged with the version of the snapshot it was found in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionedRange {
    pub version: Version,
    pub range: Range<usize>,
}

impl VersionedRange {
    /// Whether the range still refers to the given (current) document version.
    pub fn is_current(&self, current: Version) -> bool {
        self.version == current
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
}

/// Result of a next/previous step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavigationHit {
    pub version: Version,
    pub range: Range<usize>,
    /// Zero-based index of the match within the scope's match set.
    pub index: usize,
    /// Number of matches in the scope.
    pub total: usize,
    /// True when the search continued from the opposite edge of the scope.
    pub wrapped: bool,
}

impl NavigationHit {
    pub fn is_current(&self, current: Version) -> bool {
        self.version == current
    }
}

/// Check that `scope` is a valid half-open range of `char` boundaries in `text`.
pub fn validate_scope(text: &str, scope: &Range<usize>) -> Result<(), SearchError> {
    if scope.start > scope.end
        || scope.end > text.len()
        || !text.is_char_boundary(scope.start)
        || !text.is_char_boundary(scope.end)
    {
        Err(SearchError::InvalidScope)
    } else {
        Ok(())
    }
}

/// Locale-independent simple case fold used for case-insensitive matching.
///
/// `İ` (U+0130) and `ı` (U+0131) fold to themselves; `I` folds to `i`.
pub fn fold_char(c: char) -> char {
    match c {
        // Explicit Turkic-sensitive letters: no cross-matching with I/i.
        '\u{0130}' | '\u{0131}' => c,
        // Simple case folds that `to_lowercase` does not provide.
        '\u{03C2}' => '\u{03C3}', // ς -> σ
        '\u{017F}' => 's',        // ſ -> s
        '\u{03D0}' => '\u{03B2}', // ϐ -> β
        '\u{03D1}' => '\u{03B8}', // ϑ -> θ
        '\u{03D5}' => '\u{03C6}', // ϕ -> φ
        '\u{03D6}' => '\u{03C0}', // ϖ -> π
        '\u{03F0}' => '\u{03BA}', // ϰ -> κ
        '\u{03F1}' => '\u{03C1}', // ϱ -> ρ
        '\u{03F5}' => '\u{03B5}', // ϵ -> ε
        '\u{1E9B}' => '\u{1E61}', // ẛ -> ṡ
        '\u{1FBE}' => '\u{03B9}', // ι -> ι
        _ => {
            let mut lower = c.to_lowercase();
            match (lower.next(), lower.next()) {
                (Some(single), None) => single,
                _ => c,
            }
        }
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_word(c: Option<char>) -> bool {
    matches!(c, Some(c) if is_word_char(c))
}

fn is_whole_word(text: &str, range: &Range<usize>) -> bool {
    let matched = &text[range.clone()];
    let first = matched.chars().next();
    let last = matched.chars().next_back();
    let before = text[..range.start].chars().next_back();
    let after = text[range.end..].chars().next();
    let start_ok = !is_word(first) || !is_word(before);
    let end_ok = !is_word(last) || !is_word(after);
    start_ok && end_ok
}

fn char_len_at(text: &str, at: usize) -> usize {
    text[at..].chars().next().map_or(1, char::len_utf8)
}

enum Matcher<'q> {
    Exact(&'q str),
    Folded(Vec<char>),
}

impl<'q> Matcher<'q> {
    fn new(query: &'q SearchQuery) -> Self {
        if query.case_sensitive {
            Self::Exact(&query.text)
        } else {
            Self::Folded(query.text.chars().map(fold_char).collect())
        }
    }

    /// Next candidate fully inside `pos..end`. `pos` must be a char boundary.
    fn next_candidate(
        &self,
        text: &str,
        pos: usize,
        end: usize,
        cancel: &Cancellation,
    ) -> Result<Option<Range<usize>>, SearchError> {
        match self {
            Self::Exact(needle) => Ok(text[pos..end]
                .find(needle)
                .map(|offset| pos + offset..pos + offset + needle.len())),
            Self::Folded(needle) => {
                let haystack = &text[pos..end];
                for (count, (offset, _)) in haystack.char_indices().enumerate() {
                    if count > 0 && count % CANCEL_STRIDE == 0 {
                        cancel.check()?;
                    }
                    if let Some(len) = folded_prefix_len(&haystack[offset..], needle) {
                        return Ok(Some(pos + offset..pos + offset + len));
                    }
                }
                Ok(None)
            }
        }
    }
}

/// Byte length of the prefix of `haystack` matching the folded `needle`.
fn folded_prefix_len(haystack: &str, needle: &[char]) -> Option<usize> {
    let mut chars = haystack.char_indices();
    for &want in needle {
        let (_, c) = chars.next()?;
        if fold_char(c) != want {
            return None;
        }
    }
    Some(chars.next().map_or(haystack.len(), |(index, _)| index))
}

/// All sorted, non-overlapping literal matches of `query` inside `scope`.
///
/// `query.regex` and `query.multiline` are ignored: the query text is always
/// treated literally, and line breaks in it match line breaks in the text.
pub fn find_all(
    text: &str,
    query: &SearchQuery,
    scope: Range<usize>,
    cancel: &Cancellation,
) -> Result<Vec<Range<usize>>, SearchError> {
    cancel.check()?;
    validate_scope(text, &scope)?;
    if query.text.is_empty() {
        return Ok(Vec::new());
    }
    let matcher = Matcher::new(query);
    let mut matches = Vec::new();
    let mut pos = scope.start;
    let mut steps = 0usize;
    while pos < scope.end {
        steps += 1;
        if steps.is_multiple_of(CANCEL_STRIDE) {
            cancel.check()?;
        }
        let candidate = match matcher.next_candidate(text, pos, scope.end, cancel)? {
            Some(candidate) => candidate,
            None => break,
        };
        debug_assert!(candidate.start < candidate.end);
        if !query.whole_word || is_whole_word(text, &candidate) {
            pos = candidate.end;
            matches.push(candidate);
        } else {
            pos = candidate.start + char_len_at(text, candidate.start);
        }
    }
    cancel.check()?;
    Ok(matches)
}

/// [`find_all`] with every range tagged by the snapshot version.
pub fn find_all_versioned(
    snapshot: Snapshot<'_>,
    query: &SearchQuery,
    scope: Range<usize>,
    cancel: &Cancellation,
) -> Result<Vec<VersionedRange>, SearchError> {
    Ok(find_all(snapshot.text, query, scope, cancel)?
        .into_iter()
        .map(|range| VersionedRange {
            version: snapshot.version,
            range,
        })
        .collect())
}

/// Step to the adjacent match from `from` in `direction`, optionally wrapping
/// around the scope edges. See the module documentation for the rules.
pub fn find_adjacent(
    snapshot: Snapshot<'_>,
    query: &SearchQuery,
    scope: Range<usize>,
    from: usize,
    direction: Direction,
    wrap: bool,
    cancel: &Cancellation,
) -> Result<Option<NavigationHit>, SearchError> {
    let matches = find_all(snapshot.text, query, scope.clone(), cancel)?;
    let total = matches.len();
    if total == 0 {
        return Ok(None);
    }
    let from = from.clamp(scope.start, scope.end);
    let picked = match direction {
        Direction::Forward => match matches.iter().position(|m| m.start >= from) {
            Some(index) => Some((index, false)),
            None if wrap => Some((0, true)),
            None => None,
        },
        Direction::Backward => match matches.iter().rposition(|m| m.end <= from) {
            Some(index) => Some((index, false)),
            None if wrap => Some((total - 1, true)),
            None => None,
        },
    };
    Ok(picked.map(|(index, wrapped)| NavigationHit {
        version: snapshot.version,
        range: matches[index].clone(),
        index,
        total,
        wrapped,
    }))
}

/// Next match starting at or after `from` (normally the selection end).
pub fn find_next(
    snapshot: Snapshot<'_>,
    query: &SearchQuery,
    scope: Range<usize>,
    from: usize,
    wrap: bool,
    cancel: &Cancellation,
) -> Result<Option<NavigationHit>, SearchError> {
    find_adjacent(
        snapshot,
        query,
        scope,
        from,
        Direction::Forward,
        wrap,
        cancel,
    )
}

/// Previous match ending at or before `from` (normally the selection start).
pub fn find_previous(
    snapshot: Snapshot<'_>,
    query: &SearchQuery,
    scope: Range<usize>,
    from: usize,
    wrap: bool,
    cancel: &Cancellation,
) -> Result<Option<NavigationHit>, SearchError> {
    find_adjacent(
        snapshot,
        query,
        scope,
        from,
        Direction::Backward,
        wrap,
        cancel,
    )
}
