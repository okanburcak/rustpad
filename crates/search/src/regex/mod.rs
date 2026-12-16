//! PCRE2 regular-expression search with capture groups and replacement expansion (T038).
//!
//! Rules chosen for RustPad:
//!
//! * Patterns are compiled with `UTF`, `UCP` (Unicode properties for `\w`, `\b`,
//!   `\d`, POSIX classes and caseless matching) and `NEVER_BACKSLASH_C`, so every
//!   reported offset is a UTF-8 scalar boundary. Newlines are `ANYCRLF`, so `$`
//!   works before `\r\n` in CRLF documents.
//! * `SearchQuery::case_sensitive == false` adds `CASELESS`.
//! * `SearchQuery::multiline` adds `MULTILINE`: `^`/`$` match at every line
//!   boundary instead of only at the ends of the subject. `.` never matches a
//!   newline unless the pattern opts in with `(?s)`.
//! * `SearchQuery::whole_word` wraps the pattern so a match can neither start nor
//!   end inside a Unicode word (`\p{L}`, `\p{N}`, `_`). The bare pattern is
//!   validated first, so wrapping never hides a syntax error.
//! * The subject is `text[..scope.end]` and matching starts at `scope.start`:
//!   lookbehind and `\b` can see text before the scope, but nothing after
//!   `scope.end` is visible (`$` matches at the end of a selection).
//! * After a zero-width match the next attempt starts one scalar later. A
//!   non-empty match resumes at its end. Results are sorted and non-overlapping.
//! * Every `pcre2_match` call uses a match context with match, depth and heap
//!   limits, so one pathological attempt has a hard work bound and reports
//!   `SearchError::MatchLimit`. The match limit also bounds total automatic
//!   callout work across one whole search, so a pattern that does a little
//!   work at many starting positions cannot multiply the bound. Automatic
//!   callouts also check cancellation inside a long single match, reporting
//!   `SearchError::Cancelled` promptly.
//! * An empty pattern returns no matches.
//!
//! `CapturedMatch::groups[0]` is the whole match. `groups[i]` is capture group `i`
//! (`None` when it did not participate). `names` maps each group name to its
//! index. For duplicate names (`(?J)`), it uses the lowest index.
//!
//! Replacement syntax (`expand_replacement`):
//!
//! * `$$` gives a literal `$`.
//! * `$0`, `$1`, ... insert a group, reading as many digits as follow. Use `${1}0`
//!   for group 1 followed by a literal `0`.
//! * `${12}`, `${name}` and `$name` insert a numbered or named group.
//! * A group that exists but did not participate inserts nothing.
//! * Any other `$` use, an unknown group or an unknown name is an
//!   `InvalidReplacement` error. Backslashes are literal.
#![allow(clippy::unnecessary_cast)]

use std::collections::BTreeMap;
use std::ffi::{c_int, c_void};
use std::ops::Range;
use std::ptr;

use pcre2_sys as ffi;

use crate::{Cancellation, CapturedMatch, SearchError, SearchQuery};

/// Work limits applied to every single `pcre2_match` call.
///
/// `match_limit` also caps the total number of automatic callout work units
/// across one whole search, so a pattern that works at many start positions
/// cannot reset and multiply the work bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegexLimits {
    /// PCRE2 match limit (backtracking points per attempt) and total per-search
    /// automatic-callout work budget.
    pub match_limit: u32,
    /// PCRE2 depth limit (nested backtracking frames).
    pub depth_limit: u32,
    /// PCRE2 heap limit for backtracking frames, in KiB.
    pub heap_limit_kib: u32,
}

impl Default for RegexLimits {
    fn default() -> Self {
        Self {
            match_limit: 5_000_000,
            depth_limit: 2_000_000,
            heap_limit_kib: 128 * 1024,
        }
    }
}

/// Find all matches of `query` (treated as a PCRE2 pattern) within `scope`.
pub fn find_all(
    text: &str,
    query: &SearchQuery,
    scope: Range<usize>,
    cancel: &Cancellation,
) -> Result<Vec<CapturedMatch>, SearchError> {
    find_all_with_limits(text, query, scope, cancel, RegexLimits::default())
}

/// Same as [`find_all`] with explicit work limits.
pub fn find_all_with_limits(
    text: &str,
    query: &SearchQuery,
    scope: Range<usize>,
    cancel: &Cancellation,
    limits: RegexLimits,
) -> Result<Vec<CapturedMatch>, SearchError> {
    cancel.check()?;
    validate_scope(text, &scope)?;
    if query.text.is_empty() {
        return Ok(Vec::new());
    }
    CompiledRegex::compile(query)?
        .with_limits(limits)
        .find_all(text, scope, cancel)
}

/// A compiled pattern you can reuse across documents or snapshots.
pub struct CompiledRegex {
    code: *mut ffi::pcre2_code_8,
    capture_count: usize,
    names: BTreeMap<String, usize>,
    limits: RegexLimits,
}

// SAFETY: a compiled PCRE2 pattern is immutable after compilation and the PCRE2
// documentation allows sharing it between threads. Each search creates its own
// match data and match context.
unsafe impl Send for CompiledRegex {}
unsafe impl Sync for CompiledRegex {}

impl Drop for CompiledRegex {
    fn drop(&mut self) {
        if !self.code.is_null() {
            // SAFETY: `code` came from pcre2_compile_8 and is freed exactly once.
            unsafe { ffi::pcre2_code_free_8(self.code) };
        }
    }
}

impl std::fmt::Debug for CompiledRegex {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("CompiledRegex")
            .field("capture_count", &self.capture_count)
            .field("names", &self.names)
            .field("limits", &self.limits)
            .finish()
    }
}

const ANYCRLF_PREFIX: &str = "(*ANYCRLF)";
const WORD_START: &str = "(?<![\\p{L}\\p{N}_])(?:";
const WORD_END: &str = "\\E)(?![\\p{L}\\p{N}_])";

impl CompiledRegex {
    /// Compile `query.text` with the flags described in the module docs.
    pub fn compile(query: &SearchQuery) -> Result<Self, SearchError> {
        let pattern = query.text.as_str();
        let mut options = (ffi::PCRE2_UTF
            | ffi::PCRE2_UCP
            | ffi::PCRE2_NEVER_BACKSLASH_C
            | ffi::PCRE2_AUTO_CALLOUT) as u32;
        if !query.case_sensitive {
            options |= ffi::PCRE2_CASELESS as u32;
        }
        if query.multiline {
            options |= ffi::PCRE2_MULTILINE as u32;
        }

        // Validate the bare pattern first so diagnostics refer to what the user typed
        // and whole-word wrapping can never turn an invalid pattern into a valid one.
        let bare = compile_raw(pattern, options)
            .map_err(|(code, offset)| diagnostic(pattern, code, offset))?;
        let bare = Self::from_code(bare)?;

        let (verbs, body) = split_leading_verbs(pattern);
        let mut full = String::with_capacity(pattern.len() + 64);
        full.push_str(ANYCRLF_PREFIX);
        full.push_str(verbs);
        if query.whole_word {
            full.push_str(WORD_START);
            full.push_str(body);
            full.push_str(WORD_END);
        } else {
            full.push_str(body);
        }
        let code = compile_raw(&full, options).map_err(|(code, offset)| {
            // Map the offset back into the user's pattern, clamped to its length.
            let inserted = ANYCRLF_PREFIX.len()
                + if query.whole_word && offset >= ANYCRLF_PREFIX.len() + verbs.len() {
                    WORD_START.len()
                } else {
                    0
                };
            let offset = offset.saturating_sub(inserted).min(pattern.len());
            diagnostic(pattern, code, offset)
        })?;
        let compiled = Self::from_code(code)?;
        if compiled.capture_count != bare.capture_count {
            return Err(SearchError::InvalidQuery(
                "Invalid regular expression: whole-word wrapping changed the capture groups".into(),
            ));
        }
        Ok(compiled)
    }

    fn from_code(code: *mut ffi::pcre2_code_8) -> Result<Self, SearchError> {
        let mut compiled = Self {
            code,
            capture_count: 0,
            names: BTreeMap::new(),
            limits: RegexLimits::default(),
        };
        compiled.capture_count = compiled.info_u32(ffi::PCRE2_INFO_CAPTURECOUNT as u32)? as usize;
        compiled.names = compiled.read_name_table()?;
        Ok(compiled)
    }

    /// Replace the per-attempt work limits.
    pub fn with_limits(mut self, limits: RegexLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Number of capture groups, not counting group 0.
    pub fn capture_count(&self) -> usize {
        self.capture_count
    }

    /// Map from group name to group index.
    pub fn group_names(&self) -> &BTreeMap<String, usize> {
        &self.names
    }

    /// Check `replacement` against this pattern without needing a match.
    /// Invalid templates are rejected even when a search finds nothing.
    pub fn validate_replacement(&self, replacement: &str) -> Result<(), SearchError> {
        let mut groups = Vec::with_capacity(self.capture_count + 1);
        for _ in 0..=self.capture_count {
            groups.push(Some(0..0));
        }
        let matched = CapturedMatch {
            range: 0..0,
            groups,
            names: self.names.clone(),
        };
        expand_replacement("", &matched, replacement).map(|_| ())
    }

    /// Find all matches in `text` within `scope`. Offsets are absolute.
    pub fn find_all(
        &self,
        text: &str,
        scope: Range<usize>,
        cancel: &Cancellation,
    ) -> Result<Vec<CapturedMatch>, SearchError> {
        self.find_all_observed(text, scope, cancel, &mut |_| {})
    }

    fn find_all_observed(
        &self,
        text: &str,
        scope: Range<usize>,
        cancel: &Cancellation,
        observe: &mut dyn FnMut(&CapturedMatch),
    ) -> Result<Vec<CapturedMatch>, SearchError> {
        cancel.check()?;
        validate_scope(text, &scope)?;
        let mut state = MatchState::new(self.code, self.limits, cancel)?;
        let subject = &text.as_bytes()[..scope.end];
        let options = ffi::PCRE2_NO_UTF_CHECK as u32;
        let mut results = Vec::new();
        let mut pos = scope.start;

        while pos <= scope.end {
            cancel.check()?;
            // SAFETY: subject is valid UTF-8 (prefix of a &str ending on a char
            // boundary) and `pos` is a char boundary, so NO_UTF_CHECK is sound.
            // The code, match data and context pointers are live and non-null.
            let rc = unsafe {
                ffi::pcre2_match_8(
                    self.code,
                    subject.as_ptr(),
                    subject.len(),
                    pos,
                    options,
                    state.data,
                    state.context,
                )
            };
            if let Some(abort) = state.callout.aborted.take() {
                return Err(match abort {
                    CalloutAbort::Cancelled => SearchError::Cancelled,
                    CalloutAbort::Limit => SearchError::MatchLimit,
                });
            }
            if rc == ffi::PCRE2_ERROR_NOMATCH as c_int {
                break;
            }
            if rc < 0 {
                return Err(runtime_error(rc));
            }
            let found = self.read_match(&state, rc as usize, text)?;
            if found.range.start < pos || found.range.end < found.range.start {
                return Err(SearchError::InvalidQuery(
                    "Invalid regular expression: matches that end before they start (\\K in a lookaround) are not supported"
                        .into(),
                ));
            }
            let (start, end) = (found.range.start, found.range.end);
            observe(&found);
            results.push(found);
            if start == end {
                if end >= scope.end {
                    break;
                }
                pos = end + scalar_len_at(text, end);
            } else {
                pos = end;
            }
        }
        Ok(results)
    }

    fn read_match(
        &self,
        state: &MatchState,
        set_pairs: usize,
        text: &str,
    ) -> Result<CapturedMatch, SearchError> {
        // SAFETY: match data was created from this pattern and the last match
        // succeeded, so the ovector holds `count` valid pairs.
        let ovector = unsafe {
            let count = ffi::pcre2_get_ovector_count_8(state.data) as usize;
            std::slice::from_raw_parts(ffi::pcre2_get_ovector_pointer_8(state.data), count * 2)
        };
        let unset = !0usize;
        let mut groups = Vec::with_capacity(self.capture_count + 1);
        for index in 0..=self.capture_count {
            let pair = if index < set_pairs && index * 2 + 1 < ovector.len() {
                let (start, end) = (ovector[index * 2], ovector[index * 2 + 1]);
                if start == unset || end == unset {
                    None
                } else if start > end
                    || end > text.len()
                    || !text.is_char_boundary(start)
                    || !text.is_char_boundary(end)
                {
                    if index == 0 {
                        return Err(SearchError::InvalidQuery(
                            "Invalid regular expression: match is not on character boundaries"
                                .into(),
                        ));
                    }
                    None
                } else {
                    Some(start..end)
                }
            } else {
                None
            };
            groups.push(pair);
        }
        let range = groups[0].clone().ok_or_else(|| {
            SearchError::InvalidQuery("Regular expression match has no range".into())
        })?;
        Ok(CapturedMatch {
            range,
            groups,
            names: self.names.clone(),
        })
    }

    fn info_u32(&self, what: u32) -> Result<u32, SearchError> {
        let mut value: u32 = 0;
        // SAFETY: all the queried items write a uint32_t.
        let rc =
            unsafe { ffi::pcre2_pattern_info_8(self.code, what, (&mut value as *mut u32).cast()) };
        if rc != 0 {
            return Err(SearchError::InvalidQuery(format!(
                "Invalid regular expression: pattern info failed: {}",
                error_message(rc)
            )));
        }
        Ok(value)
    }

    fn read_name_table(&self) -> Result<BTreeMap<String, usize>, SearchError> {
        let mut names = BTreeMap::new();
        let count = self.info_u32(ffi::PCRE2_INFO_NAMECOUNT as u32)? as usize;
        if count == 0 {
            return Ok(names);
        }
        let entry_size = self.info_u32(ffi::PCRE2_INFO_NAMEENTRYSIZE as u32)? as usize;
        let mut table: *const u8 = ptr::null();
        // SAFETY: PCRE2_INFO_NAMETABLE writes a PCRE2_SPTR.
        let rc = unsafe {
            ffi::pcre2_pattern_info_8(
                self.code,
                ffi::PCRE2_INFO_NAMETABLE as u32,
                (&mut table as *mut *const u8).cast(),
            )
        };
        if rc != 0 || table.is_null() || entry_size < 3 {
            return Ok(names);
        }
        // SAFETY: the table has `count` entries of `entry_size` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(table, count * entry_size) };
        for entry in bytes.chunks_exact(entry_size) {
            let group = ((entry[0] as usize) << 8) | entry[1] as usize;
            let raw = &entry[2..];
            let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            if let Ok(name) = std::str::from_utf8(&raw[..len]) {
                names.entry(name.to_owned()).or_insert(group);
            }
        }
        Ok(names)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CalloutAbort {
    Cancelled,
    Limit,
}

struct CalloutState<'a> {
    cancel: &'a Cancellation,
    remaining: u64,
    aborted: Option<CalloutAbort>,
}

const CALLOUT_ABORT: c_int = -9999;

unsafe extern "C" fn callout_callback(_block: *mut c_void, data: *mut c_void) -> c_int {
    if data.is_null() {
        return CALLOUT_ABORT;
    }
    // SAFETY: `data` points at the boxed CalloutState installed on this
    // match context for the duration of this pcre2_match call.
    let state = &mut *(data as *mut CalloutState<'_>);
    if state.cancel.is_cancelled() {
        state.aborted = Some(CalloutAbort::Cancelled);
        return CALLOUT_ABORT;
    }
    if state.remaining == 0 {
        state.aborted = Some(CalloutAbort::Limit);
        return CALLOUT_ABORT;
    }
    state.remaining -= 1;
    0
}

// The pcre2-sys bindings do not expose the callout accessor in a stable
// high-level form, but the underlying C symbol is always part of PCRE2.
extern "C" {
    fn pcre2_set_callout_8(
        mcontext: *mut c_void,
        callout: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int>,
        callout_data: *mut c_void,
    ) -> c_int;
}

fn total_work_limit(limits: RegexLimits) -> u64 {
    u64::from(limits.match_limit.max(1))
}

struct MatchState<'a> {
    data: *mut ffi::pcre2_match_data_8,
    context: *mut ffi::pcre2_match_context_8,
    callout: Box<CalloutState<'a>>,
}

impl<'a> MatchState<'a> {
    fn new(
        code: *const ffi::pcre2_code_8,
        limits: RegexLimits,
        cancel: &'a Cancellation,
    ) -> Result<Self, SearchError> {
        // SAFETY: plain allocation calls. Null results are checked, and Drop
        // frees whatever was allocated.
        unsafe {
            let data = ffi::pcre2_match_data_create_from_pattern_8(code, ptr::null_mut());
            let context = ffi::pcre2_match_context_create_8(ptr::null_mut());
            if data.is_null() || context.is_null() {
                if !data.is_null() {
                    ffi::pcre2_match_data_free_8(data);
                }
                if !context.is_null() {
                    ffi::pcre2_match_context_free_8(context);
                }
                return Err(SearchError::InvalidQuery(
                    "Out of memory preparing regular expression".into(),
                ));
            }
            ffi::pcre2_set_match_limit_8(context, limits.match_limit.max(1));
            ffi::pcre2_set_depth_limit_8(context, limits.depth_limit.max(1));
            ffi::pcre2_set_heap_limit_8(context, limits.heap_limit_kib);
            let mut callout = Box::new(CalloutState {
                cancel,
                remaining: total_work_limit(limits),
                aborted: None,
            });
            let callout_ptr = (&mut *callout as *mut CalloutState<'_>).cast::<c_void>();
            let rc = pcre2_set_callout_8(
                context.cast::<c_void>(),
                Some(callout_callback),
                callout_ptr,
            );
            if rc != 0 {
                ffi::pcre2_match_context_free_8(context);
                ffi::pcre2_match_data_free_8(data);
                return Err(SearchError::InvalidQuery(format!(
                    "Unable to install regular expression work checks: {}",
                    error_message(rc)
                )));
            }
            Ok(Self {
                data,
                context,
                callout,
            })
        }
    }
}

impl Drop for MatchState<'_> {
    fn drop(&mut self) {
        // SAFETY: pointers were allocated by PCRE2 and are freed once. PCRE2's
        // free functions accept null.
        unsafe {
            if !self.data.is_null() {
                ffi::pcre2_match_data_free_8(self.data);
            }
            if !self.context.is_null() {
                ffi::pcre2_match_context_free_8(self.context);
            }
        }
    }
}

fn compile_raw(pattern: &str, options: u32) -> Result<*mut ffi::pcre2_code_8, (c_int, usize)> {
    let mut error_code: c_int = 0;
    let mut error_offset: usize = 0;
    // SAFETY: pattern pointer/length describe a valid UTF-8 buffer.
    let code = unsafe {
        ffi::pcre2_compile_8(
            pattern.as_ptr(),
            pattern.len(),
            options,
            &mut error_code,
            &mut error_offset,
            ptr::null_mut(),
        )
    };
    if code.is_null() {
        Err((error_code, error_offset))
    } else {
        Ok(code)
    }
}

fn error_message(code: c_int) -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: buffer pointer/length are valid.
    let len = unsafe { ffi::pcre2_get_error_message_8(code, buffer.as_mut_ptr(), buffer.len()) };
    if len < 0 {
        format!("PCRE2 error {code}")
    } else {
        String::from_utf8_lossy(&buffer[..len as usize]).into_owned()
    }
}

fn diagnostic(pattern: &str, code: c_int, offset: usize) -> SearchError {
    let mut offset = offset.min(pattern.len());
    while !pattern.is_char_boundary(offset) {
        offset -= 1;
    }
    let position = pattern[..offset].chars().count();
    SearchError::InvalidQuery(format!(
        "Invalid regular expression at position {position}: {}",
        error_message(code)
    ))
}

fn runtime_error(rc: c_int) -> SearchError {
    if rc == ffi::PCRE2_ERROR_MATCHLIMIT as c_int
        || rc == ffi::PCRE2_ERROR_DEPTHLIMIT as c_int
        || rc == ffi::PCRE2_ERROR_HEAPLIMIT as c_int
        || rc == ffi::PCRE2_ERROR_NOMEMORY as c_int
    {
        SearchError::MatchLimit
    } else {
        SearchError::InvalidQuery(format!("Regular expression failed: {}", error_message(rc)))
    }
}

/// Split leading start-of-pattern verbs such as `(*UCP)` or `(*LIMIT_MATCH=10)`,
/// which must stay at the very start when the pattern is wrapped. Backtracking
/// verbs such as `(*SKIP)` are part of the pattern body and stay in place.
const BACKTRACKING_VERBS: &[&str] = &["ACCEPT", "FAIL", "F", "COMMIT", "PRUNE", "SKIP", "THEN"];

fn split_leading_verbs(pattern: &str) -> (&str, &str) {
    let mut end = 0;
    while pattern[end..].starts_with("(*") {
        let rest = &pattern[end + 2..];
        let Some(close) = rest.find(')') else { break };
        let name = &rest[..close];
        if name.is_empty()
            || BACKTRACKING_VERBS.contains(&name)
            || !name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_' || b == b'=')
        {
            break;
        }
        end += 2 + close + 1;
    }
    pattern.split_at(end)
}

fn validate_scope(text: &str, scope: &Range<usize>) -> Result<(), SearchError> {
    if scope.start > scope.end
        || scope.end > text.len()
        || !text.is_char_boundary(scope.start)
        || !text.is_char_boundary(scope.end)
    {
        return Err(SearchError::InvalidScope);
    }
    Ok(())
}

fn scalar_len_at(text: &str, at: usize) -> usize {
    text[at..].chars().next().map_or(1, char::len_utf8)
}

/// Validate a replacement template against `query` without a document.
pub fn validate_replacement(query: &SearchQuery, replacement: &str) -> Result<(), SearchError> {
    CompiledRegex::compile(query)?.validate_replacement(replacement)
}

/// Expand `replacement` for one match. See the module docs for the syntax.
pub fn expand_replacement(
    text: &str,
    matched: &CapturedMatch,
    replacement: &str,
) -> Result<String, SearchError> {
    let valid = |range: &Range<usize>| {
        range.start <= range.end
            && range.end <= text.len()
            && text.is_char_boundary(range.start)
            && text.is_char_boundary(range.end)
    };
    if !valid(&matched.range) || matched.groups.iter().flatten().any(|range| !valid(range)) {
        return Err(SearchError::InvalidReplacement(
            "Match ranges do not fit the text being replaced".into(),
        ));
    }

    let group_text = |index: usize| -> Result<&str, SearchError> {
        match matched.groups.get(index) {
            Some(Some(range)) => Ok(&text[range.clone()]),
            Some(None) => Ok(""),
            None if index == 0 => Ok(&text[matched.range.clone()]),
            None => Err(SearchError::InvalidReplacement(format!(
                "Replacement refers to group {index}, but the pattern has {} group(s)",
                matched.groups.len().saturating_sub(1)
            ))),
        }
    };
    let named = |name: &str| -> Result<&str, SearchError> {
        match matched.names.get(name) {
            Some(&index) => group_text(index),
            None => Err(SearchError::InvalidReplacement(format!(
                "Replacement refers to unknown group name '{name}'"
            ))),
        }
    };
    let number = |digits: &str| -> Result<usize, SearchError> {
        digits.parse::<usize>().map_err(|_| {
            SearchError::InvalidReplacement(format!("Group number {digits} is too large"))
        })
    };
    let is_ident_start = |b: u8| b.is_ascii_alphabetic() || b == b'_';
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';

    let bytes = replacement.as_bytes();
    let mut out = String::with_capacity(replacement.len());
    let mut literal_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        out.push_str(&replacement[literal_start..i]);
        let position = replacement[..i].chars().count();
        match bytes.get(i + 1).copied() {
            None => {
                return Err(SearchError::InvalidReplacement(format!(
                    "Replacement has a dangling '$' at position {position}; use '$$' for a literal '$'"
                )));
            }
            Some(b'$') => {
                out.push('$');
                i += 2;
            }
            Some(b) if b.is_ascii_digit() => {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                out.push_str(group_text(number(&replacement[i + 1..j])?)?);
                i = j;
            }
            Some(b'{') => {
                let Some(close) = replacement[i + 2..].find('}') else {
                    return Err(SearchError::InvalidReplacement(format!(
                        "Replacement has an unterminated '${{' at position {position}"
                    )));
                };
                let inner = &replacement[i + 2..i + 2 + close];
                if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit()) {
                    out.push_str(group_text(number(inner)?)?);
                } else if !inner.is_empty()
                    && is_ident_start(inner.as_bytes()[0])
                    && inner.bytes().all(is_ident)
                {
                    out.push_str(named(inner)?);
                } else {
                    return Err(SearchError::InvalidReplacement(format!(
                        "Replacement has an invalid group reference '${{{inner}}}' at position {position}"
                    )));
                }
                i += 2 + close + 1;
            }
            Some(b) if is_ident_start(b) => {
                let mut j = i + 1;
                while j < bytes.len() && is_ident(bytes[j]) {
                    j += 1;
                }
                out.push_str(named(&replacement[i + 1..j])?);
                i = j;
            }
            Some(_) => {
                return Err(SearchError::InvalidReplacement(format!(
                    "Replacement has an invalid '$' at position {position}; use '$$' for a literal '$'"
                )));
            }
        }
        literal_start = i;
    }
    out.push_str(&replacement[literal_start..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn query(pattern: &str) -> SearchQuery {
        SearchQuery {
            text: pattern.into(),
            case_sensitive: true,
            whole_word: false,
            regex: true,
            multiline: false,
        }
    }

    fn ranges(text: &str, q: &SearchQuery) -> Vec<Range<usize>> {
        find_all(text, q, 0..text.len(), &Cancellation::default())
            .unwrap()
            .into_iter()
            .map(|m| m.range)
            .collect()
    }

    fn invalid_message(result: Result<Vec<CapturedMatch>, SearchError>) -> String {
        match result {
            Err(SearchError::InvalidQuery(message)) => message,
            other => panic!("expected InvalidQuery, got {other:?}"),
        }
    }

    #[test]
    fn t038_invalid_patterns_report_diagnostics() {
        let cancel = Cancellation::default();
        for pattern in [
            "a(b",
            "[z-a]",
            "(?<n>a)(?<n>b)",
            "\\",
            "*a",
            "a{2,1}",
            "(?P<1x>a)",
            "\\C",
        ] {
            let message = invalid_message(find_all("abc", &query(pattern), 0..3, &cancel));
            assert!(
                message.starts_with("Invalid regular expression at position"),
                "{pattern}: {message}"
            );
        }
        let message = invalid_message(find_all("abc", &query("a(b"), 0..3, &cancel));
        assert!(message.contains("position 3"), "{message}");
        // Positions are counted in characters, not bytes.
        let message = invalid_message(find_all("abc", &query("é(b"), 0..3, &cancel));
        assert!(message.contains("position 3"), "{message}");
        // Whole-word wrapping must not make an unbalanced pattern compile.
        let mut q = query("a)|(b");
        q.whole_word = true;
        invalid_message(find_all("a b", &q, 0..3, &cancel));
    }

    #[test]
    fn t038_unicode_captures_have_absolute_byte_ranges() {
        let text = "naïve=café; Δx=🎉";
        let q = query(r"(?<key>\w+)=(?<value>[^;]+)");
        let found = find_all(text, &q, 0..text.len(), &Cancellation::default()).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].range, 0..12);
        assert_eq!(found[0].groups, vec![Some(0..12), Some(0..6), Some(7..12)]);
        assert_eq!(found[1].range, 14..22);
        assert_eq!(&text[found[1].groups[1].clone().unwrap()], "Δx");
        assert_eq!(&text[found[1].groups[2].clone().unwrap()], "🎉");
        assert_eq!(found[0].names.get("key"), Some(&1));
        assert_eq!(found[0].names.get("value"), Some(&2));
        assert_eq!(
            expand_replacement(text, &found[0], "${value}<-$1").unwrap(),
            "café<-naïve"
        );
        assert_eq!(
            expand_replacement(text, &found[1], "$value/$key").unwrap(),
            "🎉/Δx"
        );
    }

    #[test]
    fn t038_caseless_matching_is_unicode_aware() {
        let mut q = query("CAFÉ");
        q.case_sensitive = false;
        assert_eq!(ranges("Café café", &q), vec![0..5, 6..11]);
        q.case_sensitive = true;
        assert!(ranges("Café café", &q).is_empty());
    }

    #[test]
    fn t038_replacement_references() {
        let text = "john@example";
        let q = query(r"(?<user>\w+)@(\w+)");
        let m = &find_all(text, &q, 0..text.len(), &Cancellation::default()).unwrap()[0];
        assert_eq!(
            expand_replacement(text, m, "$2: ${user} $$ $0 C:\\path").unwrap(),
            "example: john $ john@example C:\\path"
        );
        assert_eq!(expand_replacement(text, m, "${1}0").unwrap(), "john0");
        assert_eq!(expand_replacement(text, m, "").unwrap(), "");
        for bad in [
            "$9", "$10", "${nope}", "$nope", "cost $", "${1", "${}", "$-", "${a-b}",
        ] {
            assert!(
                matches!(
                    expand_replacement(text, m, bad),
                    Err(SearchError::InvalidReplacement(_))
                ),
                "{bad}"
            );
        }

        // Groups that exist but did not participate expand to nothing.
        let m = &find_all("b", &query("(a)|(b)"), 0..1, &Cancellation::default()).unwrap()[0];
        assert_eq!(m.groups, vec![Some(0..1), None, Some(0..1)]);
        assert_eq!(expand_replacement("b", m, "[$1][$2]").unwrap(), "[][b]");

        // Stale or foreign ranges are rejected rather than panicking.
        let stale = CapturedMatch {
            range: 0..50,
            groups: vec![Some(0..50)],
            names: BTreeMap::new(),
        };
        assert!(matches!(
            expand_replacement("short", &stale, "$0"),
            Err(SearchError::InvalidReplacement(_))
        ));
        let split = CapturedMatch {
            range: 0..1,
            groups: vec![Some(0..1)],
            names: BTreeMap::new(),
        };
        assert!(matches!(
            expand_replacement("é", &split, "$0"),
            Err(SearchError::InvalidReplacement(_))
        ));
    }

    #[test]
    fn t038_zero_width_matches_advance_by_one_scalar() {
        assert_eq!(ranges("aé🎉", &query("x*")), vec![0..0, 1..1, 3..3, 7..7]);
        assert_eq!(ranges("baaa", &query("a*")), vec![0..0, 1..4, 4..4]);
        assert_eq!(ranges("aéé", &query("(?=é)")), vec![1..1, 3..3]);
        assert_eq!(ranges("", &query("^")), vec![0..0]);
        let mut q = query("^");
        q.multiline = true;
        // PCRE2 multiline `^` does not match after a newline that ends the subject.
        assert_eq!(ranges("ab\nç\nd", &q), vec![0..0, 3..3, 6..6]);
        // Word boundaries around non-ASCII letters (UCP).
        assert_eq!(ranges("été x", &query(r"\b")), vec![0..0, 5..5, 6..6, 7..7]);
    }

    #[test]
    fn t038_multiline_mode_and_crlf() {
        let mut q = query("^b$");
        assert!(ranges("a\nb\nc", &q).is_empty());
        q.multiline = true;
        assert_eq!(ranges("a\nb\nc", &q), vec![2..3]);
        assert_eq!(ranges("a\r\nb\r\nc", &q), vec![3..4]);
        // `.` does not cross lines unless the pattern opts in.
        assert!(ranges("a\nb", &query("a.b")).is_empty());
        assert_eq!(ranges("a\nb", &query("(?s)a.b")), vec![0..3]);
    }

    #[test]
    fn t038_whole_word_uses_unicode_word_characters() {
        let mut q = query("cat");
        q.whole_word = true;
        assert_eq!(ranges("cat concat cat_x caté cat", &q), vec![0..3, 23..26]);
        let mut q = query("(*UCP)c(a)t");
        q.whole_word = true;
        let found = find_all("cat", &q, 0..3, &Cancellation::default()).unwrap();
        assert_eq!(found[0].groups, vec![Some(0..3), Some(1..2)]);
        let mut q = query(r"\Qa.b");
        q.whole_word = true;
        assert_eq!(ranges("a.b xa.b", &q), vec![0..3]);
    }

    #[test]
    fn t038_scope_is_respected_and_validated() {
        let text = "abc abc abc";
        let found = find_all(text, &query("(b)c"), 4..11, &Cancellation::default()).unwrap();
        assert_eq!(
            found.iter().map(|m| m.range.clone()).collect::<Vec<_>>(),
            vec![5..7, 9..11]
        );
        assert_eq!(found[0].groups[1], Some(5..6));
        // Lookbehind may see text before the scope, nothing after it is visible.
        assert_eq!(
            find_all("xab", &query("(?<=x)a"), 1..3, &Cancellation::default()).unwrap()[0].range,
            1..2
        );
        assert_eq!(
            find_all("abc", &query("b$"), 0..2, &Cancellation::default()).unwrap()[0].range,
            1..2
        );
        let cancel = Cancellation::default();
        assert_eq!(
            find_all("abc", &query("a"), 0..100, &cancel),
            Err(SearchError::InvalidScope)
        );
        assert_eq!(
            find_all("é", &query("a"), 1..2, &cancel),
            Err(SearchError::InvalidScope)
        );
        #[allow(clippy::reversed_empty_ranges)]
        let reversed = 2..1;
        assert_eq!(
            find_all("abc", &query("a"), reversed, &cancel),
            Err(SearchError::InvalidScope)
        );
        assert_eq!(find_all("abc", &query(""), 0..3, &cancel), Ok(Vec::new()));
    }

    #[test]
    fn t038_cancellation_before_and_between_matches() {
        let cancel = Cancellation::default();
        cancel.cancel();
        assert_eq!(
            find_all("aaa", &query("a"), 0..3, &cancel),
            Err(SearchError::Cancelled)
        );

        let cancel = Cancellation::default();
        let text = "a,".repeat(1000);
        let compiled = CompiledRegex::compile(&query("a")).unwrap();
        let mut seen = 0;
        let result = compiled.find_all_observed(&text, 0..text.len(), &cancel, &mut |_| {
            seen += 1;
            if seen == 3 {
                cancel.cancel();
            }
        });
        assert_eq!(result, Err(SearchError::Cancelled));
        assert_eq!(seen, 3);
    }

    #[test]
    fn t038_cancellation_token_is_shared_with_worker_threads() {
        let text = std::sync::Arc::new("ab".repeat(1_000));
        let cancel = Cancellation::default();
        cancel.cancel();
        let worker = {
            let (text, cancel) = (text.clone(), cancel.clone());
            std::thread::spawn(move || find_all(&text, &query("b"), 0..text.len(), &cancel))
        };
        assert_eq!(worker.join().unwrap(), Err(SearchError::Cancelled));
    }

    #[test]
    fn t038_pathological_patterns_hit_a_hard_work_bound() {
        let text = "An input string that takes a long time or even makes this regex to hang!";
        let q = query(r"^(\w+\s?)*$");
        let cancel = Cancellation::default();
        let tight = RegexLimits {
            match_limit: 10_000,
            depth_limit: 10_000,
            heap_limit_kib: 1024,
        };
        assert_eq!(
            find_all_with_limits(text, &q, 0..text.len(), &cancel, tight),
            Err(SearchError::MatchLimit)
        );

        let started = Instant::now();
        assert_eq!(
            find_all(text, &q, 0..text.len(), &cancel),
            Err(SearchError::MatchLimit)
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "took {:?}",
            started.elapsed()
        );

        // Patterns cannot raise the caller's limits with (*LIMIT_MATCH=...).
        let q = query(r"(*LIMIT_MATCH=4000000000)^(\w+\s?)*$");
        assert_eq!(
            find_all_with_limits(text, &q, 0..text.len(), &cancel, tight),
            Err(SearchError::MatchLimit)
        );
    }

    #[test]
    fn t038_compiled_regex_is_shareable_across_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<CompiledRegex>();
        let compiled = std::sync::Arc::new(CompiledRegex::compile(&query(r"(?<d>\d+)")).unwrap());
        assert_eq!(compiled.capture_count(), 1);
        assert_eq!(compiled.group_names().get("d"), Some(&1));
        let handle = {
            let compiled = compiled.clone();
            std::thread::spawn(move || {
                compiled
                    .find_all("a1 b22", 0..6, &Cancellation::default())
                    .unwrap()
                    .len()
            })
        };
        assert_eq!(handle.join().unwrap(), 2);
    }

    #[test]
    fn t038_leading_verbs_are_split() {
        assert_eq!(
            split_leading_verbs("(*UCP)(*LIMIT_MATCH=5)ab"),
            ("(*UCP)(*LIMIT_MATCH=5)", "ab")
        );
        assert_eq!(split_leading_verbs("(*SKIP)a"), ("", "(*SKIP)a"));
        assert_eq!(
            split_leading_verbs("(*CRLF)(*FAIL)"),
            ("(*CRLF)", "(*FAIL)")
        );
        assert_eq!(split_leading_verbs("ab(*UCP)"), ("", "ab(*UCP)"));
        assert_eq!(split_leading_verbs("(*"), ("", "(*"));
    }

    #[test]
    fn t038_aggregate_work_and_cancellation() {
        // Every starting position does only a little work, well below the
        // per-attempt match limit, but together they exceed the total search
        // work budget.
        let text = format!("{} ", "a".repeat(2500));
        let pattern = format!("(*NO_START_OPT){}b", "a".repeat(50));
        let q = query(&pattern);
        let tight = RegexLimits {
            match_limit: 1000,
            depth_limit: 1000,
            heap_limit_kib: 1024,
        };
        assert_eq!(
            find_all_with_limits(&text, &q, 0..text.len(), &Cancellation::default(), tight),
            Err(SearchError::MatchLimit)
        );

        // Cancellation from another thread interrupts one long match via the
        // PCRE2 automatic callout instead of waiting for it to finish.
        let long = format!("{}!", "a".repeat(48));
        let q = query(r"^(a+)+$");
        let cancel = Cancellation::default();
        let cancel_from_thread = cancel.clone();
        let text_for_worker = long.clone();
        let query_for_worker = q.clone();
        let started = Instant::now();
        let worker = std::thread::spawn(move || {
            let limits = RegexLimits {
                match_limit: 1_000_000_000,
                depth_limit: 1_000_000,
                heap_limit_kib: 1024 * 1024,
            };
            find_all_with_limits(
                &text_for_worker,
                &query_for_worker,
                0..text_for_worker.len(),
                &cancel,
                limits,
            )
        });
        std::thread::sleep(Duration::from_millis(20));
        cancel_from_thread.cancel();
        let outcome = worker.join().unwrap();
        assert_eq!(outcome, Err(SearchError::Cancelled));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "cancellation during match took {:?}",
            started.elapsed()
        );
    }
}
