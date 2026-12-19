//! Automatic routing of Pretty Print, Minify and Validate to JSON or XML.
//!
//! Routing order:
//! 1. A deliberate format override (for example the answer to a
//!    [`FormatChoice`] or an explicit menu choice) always wins.
//! 2. Otherwise the target text is recognized: the non-empty selection, or the
//!    whole document when there is no selection or only a collapsed cursor.
//!    This works the same for named files and unnamed tabs because only the
//!    text is inspected.
//! 3. When recognition cannot decide, the tab's language hint (for example its
//!    highlighting language) resolves it, provided it is JSON or XML.
//! 4. Ambiguous text without a usable hint yields a [`FormatChoice`]; plain
//!    unrecognized text yields [`CommandError::UnsupportedLanguage`].
//!
//! The formatter only ever sees the target's content: a leading BOM and
//! surrounding whitespace stay outside the edited range, so BOMs, blank lines
//! and the text around a selection are preserved. Output for single-line
//! content adopts the document's line ending. Diagnostics are reported in
//! whole-document coordinates. Validation never produces an edit, and a
//! failed operation returns a diagnostic instead of a result, so neither can
//! mutate text. Results keep the revision guard of [`CommandResult`].

use rustpad_contracts::{
    Command, CommandError, CommandResult, Diagnostic, Edit, Formatter, Language, Selection,
    Snapshot, Version,
};

use crate::formatter_for;

/// Whitespace shared by the JSON and XML grammars.
const WS: [char; 4] = [' ', '\t', '\r', '\n'];
const BOM: char = '\u{feff}';

/// Formats offered when the text could be either.
pub const CHOICES: [Language; 2] = [Language::Json, Language::Xml];

/// One routing request against a document snapshot.
#[derive(Clone, Debug)]
pub struct RouteRequest<'a> {
    pub snapshot: Snapshot<'a>,
    pub command: Command,
    /// A format the user chose deliberately. Overrides recognition.
    /// A language without tools (Rust) is rejected as unsupported.
    pub format_override: Option<Language>,
    /// The tab's current language, used only when the text itself is not
    /// recognized. Languages without tools are ignored.
    pub language_hint: Option<Language>,
}

impl<'a> RouteRequest<'a> {
    pub fn new(snapshot: Snapshot<'a>, command: Command) -> Self {
        Self {
            snapshot,
            command,
            format_override: None,
            language_hint: None,
        }
    }

    /// The same request with a deliberate format, e.g. after a [`FormatChoice`].
    pub fn with_override(mut self, language: Language) -> Self {
        self.format_override = Some(language);
        self
    }

    pub fn with_hint(mut self, language: Option<Language>) -> Self {
        self.language_hint = language;
        self
    }
}

/// Why a format was chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteReason {
    Override,
    Detected,
    Hint,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub command: Command,
    pub language: Language,
    pub reason: RouteReason,
    /// Byte range handed to the formatter.
    pub range: Selection,
}

/// The text could be JSON or XML. Ask the user, then route again with
/// [`RouteRequest::with_override`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatChoice {
    pub command: Command,
    pub candidates: [Language; 2],
    /// The target range that was inspected.
    pub range: Selection,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteOutcome {
    /// The operation succeeded. `changed` is false for validation and for
    /// output identical to the input; `result` then carries no edit.
    Applied {
        route: Route,
        result: CommandResult,
        changed: bool,
    },
    /// The text is not valid for the routed format. Document coordinates.
    Rejected {
        route: Route,
        diagnostic: Diagnostic,
    },
    Disabled(Language),
    Choose(FormatChoice),
}

impl RouteOutcome {
    /// The single edit to commit as one undo action, checked against the live
    /// document. Rejections and choices never edit.
    pub fn into_edit(self, current: Version) -> Result<Option<Edit>, CommandError> {
        match self {
            RouteOutcome::Applied { result, .. } => result.into_edit(current),
            RouteOutcome::Rejected { .. } | RouteOutcome::Disabled(_) | RouteOutcome::Choose(_) => {
                Ok(None)
            }
        }
    }

    /// A status bar message. Never requires a modal dialog.
    pub fn status_message(&self) -> String {
        match self {
            RouteOutcome::Applied { route, changed, .. } => {
                let label = route.language.label();
                match (route.command, changed) {
                    (Command::Validate, _) => format!("Valid {label}"),
                    (Command::PrettyPrint, true) => format!("Formatted {label}"),
                    (Command::PrettyPrint, false) => format!("{label} is already formatted"),
                    (Command::Minify, true) => format!("Minified {label}"),
                    (Command::Minify, false) => format!("{label} is already minified"),
                }
            }
            RouteOutcome::Rejected { route, diagnostic } => {
                format!("Invalid {}: {diagnostic}", route.language.label())
            }
            RouteOutcome::Disabled(language) => {
                format!("{} formatter is disabled in Preferences", language.label())
            }
            RouteOutcome::Choose(choice) => {
                let verb = match choice.command {
                    Command::PrettyPrint => "format",
                    Command::Minify => "minify",
                    Command::Validate => "validate",
                };
                format!(
                    "Choose {} or {} to {verb} this text",
                    choice.candidates[0].label(),
                    choice.candidates[1].label()
                )
            }
        }
    }
}

/// What the content looks like on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recognition {
    Format(Language),
    /// Empty, whitespace only, or carrying signals of both formats.
    Ambiguous,
    Unrecognized,
}

/// Recognize JSON or XML. Valid text is recognized exactly; invalid text is
/// recognized from its delimiters so the user gets a diagnostic for the
/// format it was evidently meant to be.
pub fn recognize(text: &str) -> Recognition {
    let content = text.strip_prefix(BOM).unwrap_or(text).trim_matches(WS);
    if content.is_empty() {
        return Recognition::Ambiguous;
    }
    if rustpad_format_json::validate(content).is_ok() {
        return Recognition::Format(Language::Json);
    }
    if rustpad_format_xml::validate(content).is_ok() {
        return Recognition::Format(Language::Xml);
    }
    let json_end = content.ends_with(['}', ']']);
    let xml_end = content.ends_with('>');
    match (json_start(content), json_end, xml_start(content), xml_end) {
        (true, true, _, _) => Recognition::Format(Language::Json),
        (_, _, true, true) => Recognition::Format(Language::Xml),
        (true, _, _, true) | (_, true, true, _) => Recognition::Ambiguous,
        (true, false, false, _) => Recognition::Format(Language::Json),
        (false, _, true, false) => Recognition::Format(Language::Xml),
        _ => Recognition::Unrecognized,
    }
}

fn json_start(content: &str) -> bool {
    let mut chars = content.chars();
    let open = chars.next();
    let next = chars.as_str().trim_start_matches(WS).chars().next();
    match open {
        Some('{') => matches!(next, Some('"' | ',' | '}')),
        Some('[') => matches!(
            next,
            Some('{' | '[' | '"' | '-' | '0'..='9' | 't' | 'f' | 'n' | ']')
        ),
        _ => false,
    }
}

fn xml_start(content: &str) -> bool {
    let mut chars = content.chars();
    chars.next() == Some('<')
        && chars
            .next()
            .is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | ':' | '?' | '!'))
}

/// The non-empty selection, or the whole document.
fn target_range(text: &str, selection: Option<&Selection>) -> Result<Selection, CommandError> {
    match selection {
        Some(range) if text.get(range.clone()).is_none() => Err(CommandError::InvalidSelection),
        Some(range) if !range.is_empty() => Ok(range.clone()),
        _ => Ok(0..text.len()),
    }
}

/// The target without a leading BOM and surrounding whitespace.
fn content_range(text: &str, target: &Selection) -> Selection {
    let slice = &text[target.clone()];
    let after_bom = slice.strip_prefix(BOM).unwrap_or(slice);
    let trimmed_start = after_bom.trim_start_matches(WS);
    let start = target.start + (slice.len() - trimmed_start.len());
    start..start + trimmed_start.trim_end_matches(WS).len()
}

fn document_newline(text: &str) -> &'static str {
    match text.find(['\r', '\n']).map(|i| &text[i..]) {
        Some(rest) if rest.starts_with("\r\n") => "\r\n",
        Some(rest) if rest.starts_with('\r') => "\r",
        _ => "\n",
    }
}

/// True when `text` has a `\n` that is not part of `\r\n`.
fn has_bare_lf(text: &str) -> bool {
    text.match_indices('\n')
        .any(|(i, _)| i == 0 || text.as_bytes()[i - 1] != b'\r')
}

/// Fits formatter output into the surrounding document: trailing whitespace
/// added by a formatter is dropped (the original stays outside the range) and
/// line breaks introduced by a formatter use the content's own ending, or the
/// document's ending for single-line content.
struct Shaped<'a> {
    inner: &'a dyn Formatter,
    newline: &'static str,
}

impl Shaped<'_> {
    fn shape(&self, input: &str, output: String) -> String {
        let output = output.trim_end_matches(WS);
        let newline = if input.contains(['\r', '\n']) {
            document_newline(input)
        } else {
            self.newline
        };
        // Without a bare LF in the input, every bare LF in the output was
        // introduced by the formatter, so verbatim text is never rewritten.
        if newline == "\n" || has_bare_lf(input) {
            return output.to_owned();
        }
        let mut shaped = String::with_capacity(output.len() + output.len() / 8);
        let mut previous = None;
        for c in output.chars() {
            if c == '\n' && previous != Some('\r') {
                shaped.push_str(newline);
            } else {
                shaped.push(c);
            }
            previous = Some(c);
        }
        shaped
    }
}

impl Formatter for Shaped<'_> {
    fn pretty_print(&self, input: &str) -> Result<String, Diagnostic> {
        self.inner
            .pretty_print(input)
            .map(|out| self.shape(input, out))
    }

    fn minify(&self, input: &str) -> Result<String, Diagnostic> {
        self.inner.minify(input).map(|out| self.shape(input, out))
    }

    fn validate(&self, input: &str) -> Result<(), Diagnostic> {
        self.inner.validate(input)
    }
}

/// Route a command to JSON or XML and run it without touching the document.
///
/// Errors: [`CommandError::InvalidSelection`] for a range that is out of
/// bounds or splits a character, [`CommandError::UnsupportedLanguage`] for an
/// override without tools or unrecognized text without a usable hint.
pub fn route(request: &RouteRequest<'_>) -> Result<RouteOutcome, CommandError> {
    route_with(request, |_| true)
}

/// Run a routed command only if the selected format is enabled.
pub fn route_with(
    request: &RouteRequest<'_>,
    enabled: impl FnOnce(Language) -> bool,
) -> Result<RouteOutcome, CommandError> {
    let text = request.snapshot.text;
    let version = request.snapshot.version;
    let target = target_range(text, request.snapshot.selection.as_ref())?;
    let content = content_range(text, &target);

    let (language, reason) = match request.format_override {
        Some(language) if language.has_tools() => (language, RouteReason::Override),
        Some(_) => return Err(CommandError::UnsupportedLanguage),
        None => {
            let hint = request.language_hint.filter(|l| l.has_tools());
            match (recognize(&text[content.clone()]), hint) {
                (Recognition::Format(language), _) => (language, RouteReason::Detected),
                (_, Some(language)) => (language, RouteReason::Hint),
                (Recognition::Ambiguous, None) => {
                    return Ok(RouteOutcome::Choose(FormatChoice {
                        command: request.command,
                        candidates: CHOICES,
                        range: target,
                    }));
                }
                (Recognition::Unrecognized, None) => {
                    return Err(CommandError::UnsupportedLanguage);
                }
            }
        }
    };
    if !enabled(language) {
        return Ok(RouteOutcome::Disabled(language));
    }
    let formatter = formatter_for(language).ok_or(CommandError::UnsupportedLanguage)?;

    // Empty content cannot be valid; let the formatter report where it fails.
    let range = if content.is_empty() { target } else { content };
    let snapshot = Snapshot {
        version,
        text,
        selection: Some(range.clone()),
    };
    let shaped = Shaped {
        inner: formatter,
        newline: document_newline(text),
    };
    let route = Route {
        command: request.command,
        language,
        reason,
        range: range.clone(),
    };
    match snapshot.run(request.command, &shaped) {
        Ok(result) => {
            let changed = matches!(result.clone().into_edit(version), Ok(Some(_)));
            debug_assert!(request.command.may_edit() || !changed);
            Ok(RouteOutcome::Applied {
                route,
                result,
                changed,
            })
        }
        Err(CommandError::Diagnostic(relative)) => {
            let diagnostic = relative.shifted(text, range.start).unwrap_or(relative);
            Ok(RouteOutcome::Rejected { route, diagnostic })
        }
        Err(other) => Err(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpad_contracts::{DocumentId, Revision};

    const VERSION: Version = Version {
        document: DocumentId(16),
        revision: Revision(4),
    };

    /// `⟦` and `⟧` mark the selection; adjacent markers are a collapsed cursor.
    fn marked(source: &str) -> (String, Option<Selection>) {
        match (source.find('⟦'), source.find('⟧')) {
            (Some(open), Some(close)) => (
                source.replace(['⟦', '⟧'], ""),
                Some(open..close - '⟦'.len_utf8()),
            ),
            _ => (source.to_owned(), None),
        }
    }

    fn run(
        text: &str,
        selection: Option<Selection>,
        command: Command,
        format_override: Option<Language>,
        hint: Option<Language>,
    ) -> Result<RouteOutcome, CommandError> {
        let request = RouteRequest {
            snapshot: Snapshot {
                version: VERSION,
                text,
                selection,
            },
            command,
            format_override,
            language_hint: hint,
        };
        route(&request)
    }

    #[derive(Debug)]
    enum Want {
        /// Applied with an edit; the whole resulting document.
        Text(Language, RouteReason, &'static str),
        /// Applied without an edit.
        Same(Language, RouteReason),
        Invalid(Language, RouteReason, usize, usize),
        Choice,
        Unsupported,
    }

    use Command::{Minify as Min, PrettyPrint as Pretty, Validate as Val};
    use Language::{Json, Rust, Xml};
    use RouteReason::{Detected, Hint, Override};
    use Want::*;

    #[allow(clippy::type_complexity)]
    #[rustfmt::skip]
    const CASES: &[(
        &str,
        &str,
        Command,
        Option<Language>,
        Option<Language>,
        Want,
    )] = &[
        // JSON, all three operations, unnamed tab (no path, no hint).
        ("json pretty untitled", "{\"a\":[1,true],\"b\":null}", Pretty, None, None,
            Text(Json, Detected, "{\n  \"a\": [\n    1,\n    true\n  ],\n  \"b\": null\n}")),
        ("json minify keeps final newline", "{\n  \"a\": [1, true]\n}\n", Min, None, None,
            Text(Json, Detected, "{\"a\":[1,true]}\n")),
        ("json validate", "[1, 2]", Val, None, None, Same(Json, Detected)),
        ("json invalid", "{\n  \"a\": 1,\n}", Val, None, None, Invalid(Json, Detected, 3, 1)),
        ("json invalid pretty", "{\n  \"a\": 1,\n}", Pretty, None, None, Invalid(Json, Detected, 3, 1)),
        // XML, all three operations.
        ("xml pretty untitled", "<r><a/><b>t</b></r>", Pretty, None, None,
            Text(Xml, Detected, "<r>\n  <a/>\n  <b>t</b>\n</r>")),
        ("xml minify keeps final newline", "<r>\n  <a/>\n</r>\n", Min, None, None,
            Text(Xml, Detected, "<r><a/></r>\n")),
        ("xml validate", "<r><a/></r>", Val, None, None, Same(Xml, Detected)),
        ("xml invalid", "<r>\n  <a>\n</r>", Val, None, None, Invalid(Xml, Detected, 3, 1)),
        ("xml invalid minify", "<r>\n  <a>\n</r>", Min, None, None, Invalid(Xml, Detected, 3, 1)),
        // BOMs stay in place and count as a column, like the formatters.
        ("json bom pretty", "\u{feff}{\"a\":1}", Pretty, None, None,
            Text(Json, Detected, "\u{feff}{\n  \"a\": 1\n}")),
        ("xml bom pretty", "\u{feff}<r><a/></r>\n", Pretty, None, None,
            Text(Xml, Detected, "\u{feff}<r>\n  <a/>\n</r>\n")),
        ("json bom invalid", "\u{feff}{\"a\":}", Val, None, None, Invalid(Json, Detected, 1, 7)),
        ("xml bom minify unchanged", "\u{feff}<r><a/></r>", Min, None, None, Same(Xml, Detected)),
        ("selected bom json", "⟦\u{feff}[1, 2]⟧\n", Min, None, None,
            Text(Json, Detected, "\u{feff}[1,2]\n")),
        // Surrounding whitespace and line endings.
        ("whitespace kept around json", "\n\n  {\"a\":1}  \n", Pretty, None, None,
            Text(Json, Detected, "\n\n  {\n  \"a\": 1\n}  \n")),
        ("crlf document xml", "<r><a/></r>\r\n", Pretty, None, None,
            Text(Xml, Detected, "<r>\r\n  <a/>\r\n</r>\r\n")),
        ("whitespace only", "  \n\t", Val, None, None, Choice),
        ("whitespace only with override", "  \n\t", Val, Some(Json), None,
            Invalid(Json, Override, 2, 2)),
        ("empty untitled", "", Pretty, None, None, Choice),
        ("empty with xml hint", "", Val, None, Some(Xml), Invalid(Xml, Hint, 1, 1)),
        // Unsupported text.
        ("plain prose", "Hello, world.", Val, None, None, Unsupported),
        ("rust source", "fn main() {}", Pretty, None, None, Unsupported),
        ("bracketed log line", "[INFO] started <worker>", Val, None, None, Unsupported),
        ("rust override", "{\"a\":1}", Pretty, Some(Rust), None, Unsupported),
        ("rust hint ignored", "Hello", Val, None, Some(Rust), Unsupported),
        ("prose with json hint", "Hello", Val, None, Some(Json), Invalid(Json, Hint, 1, 1)),
        // Override first, then recognition, then hint.
        ("override beats recognition", "{\"a\":1}", Val, Some(Xml), None,
            Invalid(Xml, Override, 1, 1)),
        ("json override on xml", "<a/>", Pretty, Some(Json), None, Invalid(Json, Override, 1, 1)),
        ("override agrees", "<a> <b/> </a>", Val, Some(Xml), Some(Json), Same(Xml, Override)),
        ("recognition beats hint", "{\"a\":1}", Min, None, Some(Xml), Same(Json, Detected)),
        ("ambiguous fragment", "<a>{\"k\": 1}", Val, None, None, Choice),
        ("ambiguous resolved by hint", "<a>{\"k\": 1}", Val, None, Some(Xml),
            Invalid(Xml, Hint, 1, 12)),
        // Unnamed tab with a collapsed cursor targets the whole document.
        ("untitled collapsed cursor", "<no⟦⟧te><to>A</to></note>", Pretty, None, None,
            Text(Xml, Detected, "<note>\n  <to>A</to>\n</note>")),
        // JSON selected in a log.
        ("json selected in crlf log",
            "2026-12-15 10:00:01 INFO body: ⟦{\"id\":7,\"tags\":[\"a\"]}⟧\r\n2026-12-15 10:00:02 INFO done\r\n",
            Pretty, None, None,
            Text(Json, Detected,
                "2026-12-15 10:00:01 INFO body: {\r\n  \"id\": 7,\r\n  \"tags\": [\r\n    \"a\"\r\n  ]\r\n}\r\n2026-12-15 10:00:02 INFO done\r\n")),
        ("json selected with spaces in log", "INFO body:⟦ {\"id\":7} ⟧done", Min, None, None,
            Same(Json, Detected)),
        ("json selected in log minify", "INFO body: ⟦{ \"id\" : 7 }⟧ done", Min, None, None,
            Text(Json, Detected, "INFO body: {\"id\":7} done")),
        ("json selected in log validate", "INFO ⟦[1, 2]⟧ done", Val, None, None, Same(Json, Detected)),
        ("invalid json selected in log", "line one\nERR payload ⟦{\"id\":7,}⟧ end", Val, None, None,
            Invalid(Json, Detected, 2, 21)),
        ("whole log unsupported",
            "2026-12-15 10:00:01 INFO body: {\"id\":7}\n2026-12-15 10:00:02 INFO done\n",
            Val, None, None, Unsupported),
        ("xml selected in log", "log ⟦<r><a/></r>⟧ tail", Pretty, None, None,
            Text(Xml, Detected, "log <r>\n  <a/>\n</r> tail")),
    ];

    #[test]
    fn t016_routes_both_formats_and_all_operations() {
        for (name, source, command, format_override, hint, want) in CASES {
            let (text, selection) = marked(source);
            let outcome = run(&text, selection, *command, *format_override, *hint);
            match (want, outcome) {
                (
                    Text(language, reason, expected),
                    Ok(RouteOutcome::Applied {
                        route,
                        result,
                        changed,
                    }),
                ) => {
                    assert_eq!(
                        (route.language, route.reason),
                        (*language, *reason),
                        "{name}"
                    );
                    assert!(changed, "{name}");
                    let edit = result.into_edit(VERSION).unwrap().expect(name);
                    assert!(route.range.start <= edit.range.start, "{name}");
                    assert!(edit.range.end <= route.range.end, "{name}");
                    let mut out = text.clone();
                    let start = edit.range.start;
                    out.replace_range(edit.range, &edit.replacement);
                    assert_eq!(out, *expected, "{name}");
                    // Formatting the replaced text again is stable.
                    let replaced = Some(start..start + edit.replacement.len());
                    let again = run(&out, replaced, *command, *format_override, *hint).unwrap();
                    assert_eq!(again.into_edit(VERSION), Ok(None), "{name} idempotent");
                }
                (
                    Same(language, reason),
                    Ok(RouteOutcome::Applied {
                        route,
                        result,
                        changed,
                    }),
                ) => {
                    assert_eq!(
                        (route.language, route.reason),
                        (*language, *reason),
                        "{name}"
                    );
                    assert!(!changed, "{name}");
                    assert_eq!(result.into_edit(VERSION), Ok(None), "{name}");
                }
                (
                    Invalid(language, reason, line, column),
                    Ok(RouteOutcome::Rejected { route, diagnostic }),
                ) => {
                    assert_eq!(
                        (route.language, route.reason),
                        (*language, *reason),
                        "{name}"
                    );
                    assert_eq!(
                        (diagnostic.line, diagnostic.column),
                        (*line, *column),
                        "{name}"
                    );
                    assert!(!diagnostic.message.is_empty(), "{name}");
                }
                (Choice, Ok(RouteOutcome::Choose(choice))) => {
                    assert_eq!(choice.candidates, [Json, Xml], "{name}");
                    assert_eq!(choice.command, *command, "{name}");
                }
                (Unsupported, Err(CommandError::UnsupportedLanguage)) => {}
                (want, got) => panic!("{name}: wanted {want:?}, got {got:?}"),
            }
        }
    }

    #[test]
    fn t016_validation_never_returns_an_edit() {
        let mut checked = 0;
        for (name, source, ..) in CASES {
            let (text, selection) = marked(source);
            for format_override in [None, Some(Json), Some(Xml)] {
                for hint in [None, Some(Json), Some(Xml)] {
                    let outcome = run(&text, selection.clone(), Val, format_override, hint);
                    let Ok(outcome) = outcome else { continue };
                    if let RouteOutcome::Applied {
                        changed, result, ..
                    } = &outcome
                    {
                        assert!(!changed, "{name}");
                        assert_eq!(result.clone().into_edit(VERSION), Ok(None), "{name}");
                    }
                    assert_eq!(outcome.into_edit(VERSION), Ok(None), "{name}");
                    checked += 1;
                }
            }
        }
        assert!(checked >= CASES.len() * 2, "only {checked} validations ran");
    }

    #[test]
    fn t016_choice_resolves_with_override_and_failures_do_not_edit() {
        let text = "<a>{\"k\": 1}";
        let request = RouteRequest::new(
            Snapshot {
                version: VERSION,
                text,
                selection: None,
            },
            Command::PrettyPrint,
        );
        let outcome = route(&request).unwrap();
        assert_eq!(
            outcome,
            RouteOutcome::Choose(FormatChoice {
                command: Command::PrettyPrint,
                candidates: [Json, Xml],
                range: 0..text.len(),
            })
        );
        assert_eq!(
            outcome.status_message(),
            "Choose JSON or XML to format this text"
        );
        let json = route(&request.clone().with_override(Json)).unwrap();
        let RouteOutcome::Rejected {
            route: chosen,
            diagnostic,
        } = &json
        else {
            panic!("{json:?}");
        };
        assert_eq!((chosen.language, chosen.reason), (Json, Override));
        assert_eq!((diagnostic.line, diagnostic.column), (1, 1));
        assert!(json
            .status_message()
            .starts_with("Invalid JSON: line 1, column 1: "));
        assert_eq!(json.into_edit(VERSION), Ok(None));
        let xml = route(&request.with_hint(Some(Rust)).with_override(Xml)).unwrap();
        assert!(matches!(&xml, RouteOutcome::Rejected { route, .. } if route.language == Xml));
        assert_eq!(xml.into_edit(VERSION), Ok(None));
    }

    #[test]
    fn t016_revision_guard_selection_checks_and_status() {
        let text = "x ⟦{\"a\":1}⟧ y";
        let (text, selection) = marked(text);
        let outcome = run(&text, selection, Pretty, None, None).unwrap();
        assert_eq!(outcome.status_message(), "Formatted JSON");
        let stale = Version {
            revision: Revision(5),
            ..VERSION
        };
        assert_eq!(
            outcome.clone().into_edit(stale),
            Err(CommandError::StaleRevision)
        );
        assert!(outcome.into_edit(VERSION).unwrap().is_some());

        // A range that splits a character or leaves the buffer is rejected.
        let text = "ş{\"a\":1}";
        assert_eq!(
            run(text, Some(1..4), Val, None, None),
            Err(CommandError::InvalidSelection)
        );
        assert_eq!(
            run(text, Some(2..99), Val, Some(Json), None),
            Err(CommandError::InvalidSelection)
        );
        let valid = run(text, Some(2..text.len()), Val, None, None).unwrap();
        assert_eq!(valid.status_message(), "Valid JSON");
        let same = run("<a/>", None, Min, None, None).unwrap();
        assert_eq!(same.status_message(), "XML is already minified");
    }

    #[test]
    fn t016_recognize_table() {
        let cases = [
            ("{}", Recognition::Format(Json)),
            ("\u{feff} [true] \n", Recognition::Format(Json)),
            ("\"just a string\"", Recognition::Format(Json)),
            ("{\"a\": }", Recognition::Format(Json)),
            ("[1, 2", Recognition::Format(Json)),
            ("<?xml version=\"1.0\"?><r/>", Recognition::Format(Xml)),
            ("<!-- c --><r>", Recognition::Format(Xml)),
            ("<a> 1", Recognition::Format(Xml)),
            ("<r><a></r>", Recognition::Format(Xml)),
            ("", Recognition::Ambiguous),
            (" \r\n\t", Recognition::Ambiguous),
            ("<a>[1]", Recognition::Ambiguous),
            ("[\"x\"] <b>", Recognition::Ambiguous),
            ("[INFO] ok", Recognition::Unrecognized),
            ("{ not json }", Recognition::Unrecognized),
            ("{,}", Recognition::Format(Json)),
            ("{,\n}", Recognition::Format(Json)),
            ("a < b > c", Recognition::Unrecognized),
            ("42 apples", Recognition::Unrecognized),
        ];
        for (text, want) in cases {
            assert_eq!(recognize(text), want, "{text:?}");
        }
    }
}
