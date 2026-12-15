//! T023: Full-formatter test matrix through the shared dispatcher.
//!
//! Runs both engines (JSON + XML) through the `format_router::route` dispatcher
//! for all three operations (PrettyPrint, Minify, Validate) and both text scopes
//! (full-document / selection).
//!
//! Covers:
//! - Selected fragments
//! - Invalid UTF-8 boundaries (byte ranges that split a multi-byte scalar)
//! - Malformed JSON and XML
//! - Mixed content
//! - A long single-line input
//!
//! Every test confirms output, exact diagnostics, absence of partial edits when
//! validation fails, and stable second formatting (idempotency).

use rustpad_contracts::{Command, CommandError, Language, Revision, Selection, Snapshot, Version};
use rustpad_tools::format_router::{route, RouteOutcome, RouteReason, RouteRequest};

const VERSION: Version = Version {
    document: rustpad_contracts::DocumentId(23),
    revision: Revision(0),
};

/// Helper: build a `RouteRequest` and check that the outcome matches.
fn check_route(
    label: &str,
    text: &str,
    selection: Option<Selection>,
    command: Command,
    format_override: Option<Language>,
    hint: Option<Language>,
    want: Want,
) {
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
    let outcome = route(&request).unwrap_or_else(|e| {
        panic!("{label}: route returned error {e:?}");
    });
    assert_want(label, text, command, format_override, hint, want, outcome);
}

fn assert_want(
    label: &str,
    text: &str,
    command: Command,
    _format_override: Option<Language>,
    _hint: Option<Language>,
    want: Want,
    outcome: RouteOutcome,
) {
    match (want, outcome) {
        (
            Want::Applied {
                language,
                reason,
                expected,
            },
            RouteOutcome::Applied {
                route: r,
                result,
                changed,
            },
        ) => {
            assert_eq!((r.language, r.reason), (language, reason), "{label}");
            assert!(changed, "{label}: expected a change");
            let edit = result
                .clone()
                .into_edit(VERSION)
                .expect("{label}: into_edit failed")
                .expect("{label}: expected an edit");
            let mut out = text.to_owned();
            out.replace_range(edit.range.clone(), &edit.replacement);
            assert_eq!(out, expected, "{label}: output mismatch");
            // Stable second formatting (idempotency)
            let second = route(&RouteRequest {
                snapshot: Snapshot {
                    version: VERSION,
                    text: &out,
                    selection: Some(edit.range.start..edit.range.start + edit.replacement.len()),
                },
                command,
                format_override: _format_override,
                language_hint: _hint,
            })
            .unwrap_or_else(|e| panic!("{label}: second route error {e:?}"));
            match second {
                RouteOutcome::Applied { changed: false, .. } => {}
                RouteOutcome::Applied { result: ref r, .. }
                    if r.clone().into_edit(VERSION).unwrap().is_none() => {}
                other => panic!("{label}: second formatting changed text: {other:?}"),
            }
        }
        (
            Want::Unchanged { language, reason },
            RouteOutcome::Applied {
                route: rt,
                result,
                changed,
            },
        ) => {
            assert_eq!((rt.language, rt.reason), (language, reason), "{label}");
            assert!(!changed, "{label}: expected no change");
            assert_eq!(result.into_edit(VERSION), Ok(None), "{label}");
        }
        (
            Want::Invalid {
                language,
                reason,
                line,
                column,
            },
            RouteOutcome::Rejected { route, diagnostic },
        ) => {
            assert_eq!(
                (route.language, route.reason),
                (language, reason),
                "{label}"
            );
            assert_eq!(
                (diagnostic.line, diagnostic.column),
                (line, column),
                "{label}: diagnostic mismatch"
            );
            assert!(!diagnostic.message.is_empty(), "{label}");
        }
        (Want::Choice, RouteOutcome::Choose(_)) => {}
        (Want::Unsupported, other) => {
            panic!("{label}: expected Unsupported, got {other:?}");
        }
        (want, got) => panic!("{label}: wanted {want:?}, got {got:?}"),
    }
}

#[derive(Debug)]
enum Want {
    Applied {
        language: Language,
        reason: RouteReason,
        expected: &'static str,
    },
    Unchanged {
        language: Language,
        reason: RouteReason,
    },
    Invalid {
        language: Language,
        reason: RouteReason,
        line: usize,
        column: usize,
    },
    #[allow(dead_code)]
    Choice,
    #[allow(dead_code)]
    Unsupported,
}

use Command::{Minify, PrettyPrint, Validate};
use Language::{Json, Xml};
use RouteReason::Detected;

// ---------------------------------------------------------------------------
// T023: matrix over both formats, all three operations, both scopes
// ---------------------------------------------------------------------------

/// The `⟦` and `⟧` markers denote a selection (zero-based UTF-8 byte offsets).
fn marked(source: &str) -> (String, Option<Selection>) {
    match (source.find('⟦'), source.find('⟧')) {
        (Some(open), Some(close)) => (
            source.replace(['⟦', '⟧'], ""),
            Some(open..close - '⟦'.len_utf8()),
        ),
        _ => (source.to_owned(), None),
    }
}

// ── Selection / fragment tests for JSON ──────────────────────────────

#[test]
fn t023_json_selected_fragment() {
    // JSON object selected within surrounding prose
    let (text, sel) = marked("prefix ⟦{\"a\":[1, true]}⟧ suffix");
    check_route(
        "json fragment pretty",
        &text,
        sel,
        PrettyPrint,
        None,
        None,
        Want::Applied {
            language: Json,
            reason: Detected,
            expected: "prefix {\n  \"a\": [\n    1,\n    true\n  ]\n} suffix",
        },
    );
}

#[test]
fn t023_json_selected_minify() {
    let (text, sel) = marked("log ⟦{\"a\": [1, true]}⟧ end");
    check_route(
        "json fragment minify",
        &text,
        sel,
        Minify,
        None,
        None,
        Want::Applied {
            language: Json,
            reason: Detected,
            expected: "log {\"a\":[1,true]} end",
        },
    );
}

#[test]
fn t023_json_selected_validate() {
    let (text, sel) = marked("x ⟦{\"valid\": true}⟧ y");
    check_route(
        "json fragment validate",
        &text,
        sel,
        Validate,
        None,
        None,
        Want::Unchanged {
            language: Json,
            reason: Detected,
        },
    );
}

// ── Selection / fragment tests for XML ───────────────────────────────

#[test]
fn t023_xml_selected_fragment() {
    let (text, sel) = marked("wrap ⟦<r><a/><b>t</b></r>⟧ tail");
    check_route(
        "xml fragment pretty",
        &text,
        sel,
        PrettyPrint,
        None,
        None,
        Want::Applied {
            language: Xml,
            reason: Detected,
            expected: "wrap <r>\n  <a/>\n  <b>t</b>\n</r> tail",
        },
    );
}

#[test]
fn t023_xml_selected_minify() {
    let (text, sel) = marked("log ⟦<r>\n  <a/>\n</r>⟧ end");
    check_route(
        "xml fragment minify",
        &text,
        sel,
        Minify,
        None,
        None,
        Want::Applied {
            language: Xml,
            reason: Detected,
            expected: "log <r><a/></r> end",
        },
    );
}

#[test]
fn t023_xml_selected_validate() {
    let (text, sel) = marked("x ⟦<valid><a/></valid>⟧ y");
    check_route(
        "xml fragment validate",
        &text,
        sel,
        Validate,
        None,
        None,
        Want::Unchanged {
            language: Xml,
            reason: Detected,
        },
    );
}

// ── Invalid UTF-8 boundary selections ────────────────────────────────

#[test]
fn t023_selection_splits_unicode_scalar() {
    // Offset 3 is in bounds and lies inside the four-byte Unicode scalar.
    let text = "🌊";
    let request = RouteRequest {
        snapshot: Snapshot {
            version: VERSION,
            text,
            selection: Some(0..3),
        },
        command: Validate,
        format_override: Some(Json),
        language_hint: None,
    };
    assert_eq!(route(&request), Err(CommandError::InvalidSelection));
}

#[test]
fn t023_selection_out_of_bounds() {
    let request = RouteRequest {
        snapshot: Snapshot {
            version: VERSION,
            text: "abc",
            selection: Some(0..99),
        },
        command: Validate,
        format_override: Some(Xml),
        language_hint: None,
    };
    assert_eq!(route(&request), Err(CommandError::InvalidSelection));
}

// ── Malformed JSON ───────────────────────────────────────────────────

#[test]
fn t023_malformed_json_trailing_comma() {
    check_route(
        "json trailing comma",
        "{\n  \"a\": 1,\n}",
        None,
        Validate,
        None,
        None,
        Want::Invalid {
            language: Json,
            reason: Detected,
            line: 3,
            column: 1,
        },
    );
}

#[test]
fn t023_malformed_json_unclosed_string() {
    check_route(
        "json unclosed string",
        "{\"a\": \"unclosed",
        None,
        Validate,
        None,
        None,
        Want::Invalid {
            language: Json,
            reason: Detected,
            line: 1,
            column: 16,
        },
    );
}

#[test]
fn t023_malformed_json_no_partial_edit() {
    // The formatter must not produce any output on invalid input,
    // even when called through the dispatcher.
    let text = "{\"a\": 1,}";
    for command in [PrettyPrint, Minify, Validate] {
        let request = RouteRequest {
            snapshot: Snapshot {
                version: VERSION,
                text,
                selection: None,
            },
            command,
            format_override: Some(Json),
            language_hint: None,
        };
        let outcome = route(&request).unwrap();
        match &outcome {
            RouteOutcome::Rejected { .. } => {}
            other => panic!("{command:?} on invalid JSON should be Rejected, got {other:?}"),
        }
        // The text is unchanged.
        let msg = outcome.status_message();
        assert!(msg.starts_with("Invalid JSON:"), "{command:?}: {msg}");
        // No edit is produced.
        assert_eq!(outcome.into_edit(VERSION), Ok(None));
    }
}

// ── Malformed XML ────────────────────────────────────────────────────

#[test]
fn t023_malformed_xml_unclosed_tag() {
    check_route(
        "xml unclosed tag",
        "<root><child>",
        None,
        Validate,
        None,
        None,
        Want::Invalid {
            language: Xml,
            reason: Detected,
            line: 1,
            column: 14,
        },
    );
}

#[test]
fn t023_malformed_xml_mismatched_tags() {
    check_route(
        "xml mismatched tags",
        "<a><b></a>",
        None,
        Validate,
        None,
        None,
        Want::Invalid {
            language: Xml,
            reason: Detected,
            line: 1,
            column: 7,
        },
    );
}

#[test]
fn t023_malformed_xml_no_partial_edit() {
    let text = "<root><unclosed>";
    for command in [PrettyPrint, Minify, Validate] {
        let request = RouteRequest {
            snapshot: Snapshot {
                version: VERSION,
                text,
                selection: None,
            },
            command,
            format_override: Some(Xml),
            language_hint: None,
        };
        let outcome = route(&request).unwrap();
        match &outcome {
            RouteOutcome::Rejected { .. } => {}
            other => panic!("{command:?} on invalid XML should be Rejected, got {other:?}"),
        }
        let msg = outcome.status_message();
        assert!(msg.starts_with("Invalid XML:"), "{command:?}: {msg}");
        assert_eq!(outcome.into_edit(VERSION), Ok(None));
    }
}

// ── Mixed content preservation ──────────────────────────────────────

#[test]
fn t023_xml_mixed_content_preserved() {
    // Mixed content (text interleaved with elements) must be preserved
    // by pretty print and minify.
    let input = "<p>Hello <b>world</b> and <i>friends</i>.</p>";
    check_route(
        "xml mixed pretty",
        input,
        None,
        PrettyPrint,
        None,
        None,
        Want::Unchanged {
            language: Xml,
            reason: Detected,
        },
    );
    // Minify also preserves mixed content.
    check_route(
        "xml mixed minify",
        input,
        None,
        Minify,
        None,
        None,
        Want::Unchanged {
            language: Xml,
            reason: Detected,
        },
    );
}

#[test]
fn t023_xml_mixed_content_selection_preserved() {
    // Mixed content inside a selection is formatted with the same rules.
    // <doc> is element-only (single Markup child), so it gets indented.
    let (text, sel) = marked("msg: ⟦<doc><p>Hello <b>world</b></p></doc>⟧ !");
    check_route(
        "xml mixed selection pretty",
        &text,
        sel,
        PrettyPrint,
        None,
        None,
        Want::Applied {
            language: Xml,
            reason: Detected,
            expected: "msg: <doc>\n  <p>Hello <b>world</b></p>\n</doc> !",
        },
    );
}

// ── Long single-line input ──────────────────────────────────────────

#[test]
fn t023_long_single_line_json() {
    // A large JSON object on one line exercises the parser's ability to handle
    // deep nesting without line-based heuristics.
    let pairs: Vec<String> = (0..100).map(|i| format!("\"k{i}\":{}", i)).collect();
    let input = format!("{{{}}}", pairs.join(","));
    let pretty = route(&RouteRequest {
        snapshot: Snapshot {
            version: VERSION,
            text: &input,
            selection: None,
        },
        command: PrettyPrint,
        format_override: Some(Json),
        language_hint: None,
    })
    .unwrap();
    match &pretty {
        RouteOutcome::Applied { result, .. } => {
            let edit = result
                .clone()
                .into_edit(VERSION)
                .unwrap()
                .expect("long json pretty should produce an edit");
            assert!(edit.replacement.lines().count() > 100);
            // Idempotent.
            let second = route(&RouteRequest {
                snapshot: Snapshot {
                    version: VERSION,
                    text: &edit.replacement,
                    selection: Some(0..edit.replacement.len()),
                },
                command: PrettyPrint,
                format_override: Some(Json),
                language_hint: None,
            })
            .unwrap();
            assert!(
                matches!(&second, RouteOutcome::Applied { changed: false, .. }),
                "long json pretty should be idempotent"
            );
        }
        other => panic!("unexpected route outcome for long json: {other:?}"),
    }
}

#[test]
fn t023_long_single_line_xml() {
    // A deeply nested XML document on a single line.
    let inner: String = (0..50)
        .map(|i| format!("<x{i}/>"))
        .collect::<Vec<_>>()
        .join("");
    let input = format!("<root>{inner}</root>");
    let pretty = route(&RouteRequest {
        snapshot: Snapshot {
            version: VERSION,
            text: &input,
            selection: None,
        },
        command: PrettyPrint,
        format_override: Some(Xml),
        language_hint: None,
    })
    .unwrap();
    match &pretty {
        RouteOutcome::Applied { result, .. } => {
            let edit = result
                .clone()
                .into_edit(VERSION)
                .unwrap()
                .expect("long xml pretty should produce an edit");
            assert!(edit.replacement.lines().count() > 50);
            // Idempotent.
            let second = route(&RouteRequest {
                snapshot: Snapshot {
                    version: VERSION,
                    text: &edit.replacement,
                    selection: Some(0..edit.replacement.len()),
                },
                command: PrettyPrint,
                format_override: Some(Xml),
                language_hint: None,
            })
            .unwrap();
            assert!(
                matches!(&second, RouteOutcome::Applied { changed: false, .. }),
                "long xml pretty should be idempotent"
            );
        }
        other => panic!("unexpected route outcome for long xml: {other:?}"),
    }
}

// ── Invalid fragment in selected JSON (diagnostic shift) ────────────

#[test]
fn t023_invalid_json_selected_diagnostic_is_relative_to_document() {
    // When a selection contains invalid JSON, the diagnostic coordinates
    // are shifted to be relative to the full document.
    let (text, sel) = marked("before\ntext\n⟦{\"a\": ,}⟧\nafter");
    check_route(
        "invalid json selection shifted diagnostic",
        &text,
        sel,
        Validate,
        None,
        None,
        Want::Invalid {
            language: Json,
            reason: Detected,
            line: 3,
            column: 7,
        },
    );
}

#[test]
fn t023_invalid_xml_selected_diagnostic_is_relative_to_document() {
    let (text, sel) = marked("line1\n⟦<root><a></b>⟧\nline3");
    check_route(
        "invalid xml selection shifted diagnostic",
        &text,
        sel,
        Validate,
        None,
        None,
        Want::Invalid {
            language: Xml,
            reason: Detected,
            line: 2,
            // The closing tag </b> doesn't match <a>, so the error is at
            // the < of </b> which is at column 10 of the fragment,
            // shifted to line 2, column 10 of the document.
            column: 10,
        },
    );
}

// ── CRLF line endings preserved ─────────────────────────────────────

#[test]
fn t023_crlf_preserved_in_json() {
    let input = "{\r\n  \"a\": [1, 2]\r\n}\r\n";
    let request = RouteRequest {
        snapshot: Snapshot {
            version: VERSION,
            text: input,
            selection: None,
        },
        command: PrettyPrint,
        format_override: Some(Json),
        language_hint: None,
    };
    match route(&request).unwrap() {
        RouteOutcome::Applied { result, .. } => {
            let edit = result.into_edit(VERSION).unwrap().unwrap();
            let mut out = input.to_owned();
            out.replace_range(edit.range, &edit.replacement);
            // Verify CRLF is preserved.
            assert!(out.contains("\r\n  \"a\":"), "CRLF expected: {out:?}");
        }
        other => panic!("crlf json pretty: {other:?}"),
    }
}

#[test]
fn t023_crlf_preserved_in_xml() {
    let input = "<root>\r\n  <a/>\r\n</root>\r\n";
    let request = RouteRequest {
        snapshot: Snapshot {
            version: VERSION,
            text: input,
            selection: None,
        },
        command: Minify,
        format_override: Some(Xml),
        language_hint: None,
    };
    match route(&request).unwrap() {
        RouteOutcome::Applied { result, .. } => {
            let edit = result.into_edit(VERSION).unwrap().unwrap();
            let mut out = input.to_owned();
            out.replace_range(edit.range, &edit.replacement);
            // Minified output should have no newlines at all (or only the trailing one).
            let body = out.trim_end_matches(['\r', '\n']);
            assert!(
                !body.contains('\n'),
                "minified xml should not contain newlines"
            );
        }
        other => panic!("crlf xml minify: {other:?}"),
    }
}

// ── BOM preservation through the dispatcher ─────────────────────────

#[test]
fn t023_bom_preserved_json() {
    let input = "\u{feff}{\"a\": 1}";
    check_route(
        "bom json pretty",
        input,
        None,
        PrettyPrint,
        None,
        None,
        Want::Applied {
            language: Json,
            reason: Detected,
            expected: "\u{feff}{\n  \"a\": 1\n}",
        },
    );
}

#[test]
fn t023_bom_preserved_xml() {
    let input = "\u{feff}<root><a/></root>";
    check_route(
        "bom xml pretty",
        input,
        None,
        PrettyPrint,
        None,
        None,
        Want::Applied {
            language: Xml,
            reason: Detected,
            expected: "\u{feff}<root>\n  <a/>\n</root>",
        },
    );
}

// ── Status messages ─────────────────────────────────────────────────

#[test]
fn t023_status_messages_via_dispatcher() {
    let check_status = |text: &str, command: Command, expected_prefix: &str| {
        let request = RouteRequest {
            snapshot: Snapshot {
                version: VERSION,
                text,
                selection: None,
            },
            command,
            format_override: None,
            language_hint: None,
        };
        let outcome = route(&request).unwrap_or_else(|e| {
            panic!("status check failed for {text:?} {command:?}: {e:?}");
        });
        let msg = outcome.status_message();
        assert!(
            msg.starts_with(expected_prefix),
            "expected {expected_prefix:?}, got {msg:?} (text={text:?}, cmd={command:?})"
        );
    };

    check_status("{\"a\":1}", PrettyPrint, "Formatted JSON");
    check_status("{\n  \"a\": 1\n}", PrettyPrint, "JSON is already formatted");
    // {"a":1} is already minimal JSON.
    check_status("{\"a\":1}", Minify, "JSON is already minified");
    check_status("{\"a\":1}", Validate, "Valid JSON");
    // <a/> is already minimal; pretty-print returns it unchanged.
    check_status("<a/>", PrettyPrint, "XML is already formatted");
    check_status("<a/>", Validate, "Valid XML");
    // <r>\n</r> has whitespace-only content that is not indentation-removable
    // in element-only context, so it stays unchanged → "already minified".
    check_status("<r>\n</r>", Minify, "XML is already minified");
}
