//! Binds the standalone format crates to `rustpad_contracts::Formatter`.
//!
//! The format crates keep their own `Diagnostic` types so they build without
//! any workspace dependency. This crate converts them and is the single
//! registration point mapping a `Language` to its formatter.

pub mod format_router;

use rustpad_contracts::{Diagnostic, Formatter, Language};

fn from_json(d: rustpad_format_json::Diagnostic) -> Diagnostic {
    Diagnostic {
        line: d.line,
        column: d.column,
        message: d.message,
    }
}

fn from_xml(d: rustpad_format_xml::Diagnostic) -> Diagnostic {
    Diagnostic {
        line: d.line,
        column: d.column,
        message: d.message,
    }
}

/// JSON adapter. Literal tokens are copied verbatim by every operation.
#[derive(Clone, Copy, Debug, Default)]
pub struct JsonFormatter;

impl Formatter for JsonFormatter {
    fn pretty_print(&self, input: &str) -> Result<String, Diagnostic> {
        rustpad_format_json::pretty_print(input).map_err(from_json)
    }

    fn minify(&self, input: &str) -> Result<String, Diagnostic> {
        minify_json(input)
    }

    fn validate(&self, input: &str) -> Result<(), Diagnostic> {
        rustpad_format_json::validate(input).map_err(from_json)
    }
}

/// JSON minification through the format crate's parser-driven minifier
/// (`rustpad_format_json::minify::minify`). Strings, numbers and literals are
/// copied byte for byte and a BOM is kept. Invalid input yields a diagnostic
/// and no output.
pub fn minify_json(input: &str) -> Result<String, Diagnostic> {
    rustpad_format_json::minify::minify(input).map_err(from_json)
}

/// XML adapter. Mixed content is preserved and external entities are never resolved.
#[derive(Clone, Copy, Debug, Default)]
pub struct XmlFormatter;

impl Formatter for XmlFormatter {
    fn pretty_print(&self, input: &str) -> Result<String, Diagnostic> {
        rustpad_format_xml::pretty_print(input).map_err(from_xml)
    }

    fn minify(&self, input: &str) -> Result<String, Diagnostic> {
        rustpad_format_xml::minify::minify(input).map_err(from_xml)
    }

    fn validate(&self, input: &str) -> Result<(), Diagnostic> {
        rustpad_format_xml::validate(input).map_err(from_xml)
    }
}

/// The formatter for a language, or None when the language has no tools.
pub fn formatter_for(language: Language) -> Option<&'static dyn Formatter> {
    match language {
        Language::Json => Some(&JsonFormatter),
        Language::Xml => Some(&XmlFormatter),
        Language::Rust => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpad_contracts::{Command, CommandError, DocumentId, Revision, Snapshot, Version};

    fn run(
        language: Language,
        command: Command,
        text: &str,
        selection: Option<std::ops::Range<usize>>,
    ) -> Result<Option<String>, CommandError> {
        let formatter = formatter_for(language).ok_or(CommandError::UnsupportedLanguage)?;
        let version = Version {
            document: DocumentId(1),
            revision: Revision(0),
        };
        let snapshot = Snapshot {
            version,
            text,
            selection,
        };
        let edit = snapshot.run(command, formatter)?.into_edit(version)?;
        Ok(edit.map(|edit| {
            let mut out = text.to_owned();
            out.replace_range(edit.range, &edit.replacement);
            out
        }))
    }

    /// One valid and one invalid request per formatter and command.
    #[test]
    fn t007_contract_each_formatter_accepts_valid_and_rejects_invalid() {
        let cases = [
            (
                Language::Json,
                "{\"a\": [1, true]}",
                "{\"a\": [1,]}",
                (1, 10),
            ),
            (Language::Xml, "<a><b>x</b></a>", "<a><b></a>", (1, 7)),
        ];
        for (language, valid, invalid, (line, column)) in cases {
            for command in Command::ALL {
                let ok = run(language, command, valid, None);
                assert!(ok.is_ok(), "{language:?} {command:?}: {ok:?}");
                match run(language, command, invalid, None) {
                    Err(CommandError::Diagnostic(d)) => {
                        assert_eq!(
                            (d.line, d.column),
                            (line, column),
                            "{language:?} {command:?}"
                        );
                        assert!(!d.message.is_empty());
                    }
                    other => panic!("{language:?} {command:?} accepted invalid input: {other:?}"),
                }
            }
        }
        assert_eq!(
            run(Language::Rust, Command::Validate, "fn main() {}", None),
            Err(CommandError::UnsupportedLanguage)
        );
    }

    #[test]
    fn t007_fixture_outputs_through_adapters() {
        assert_eq!(
            run(
                Language::Json,
                Command::Minify,
                "{\"şehir\": \"İzmir\", \"amount\": 1.20e+03, \"escape\": \"\\u0041\"}",
                None
            ),
            Ok(Some(
                "{\"şehir\":\"İzmir\",\"amount\":1.20e+03,\"escape\":\"\\u0041\"}".to_owned()
            ))
        );
        assert_eq!(
            run(
                Language::Xml,
                Command::PrettyPrint,
                "<root><a/><b>Türkçe</b></root>",
                None
            )
            .map(|out| out.map(|s| s.trim_end().to_owned())),
            Ok(Some("<root>\n  <a/>\n  <b>Türkçe</b>\n</root>".to_owned()))
        );
        let text = "Başlık 😀\nThe quick brown {fox jumps over the lazy dog.\n\n{\"name\": \"selected\", \"value\": 42}\n\nSon.";
        assert_eq!(
            run(Language::Json, Command::PrettyPrint, text, Some(61..94)),
            Ok(Some("Başlık 😀\nThe quick brown {fox jumps over the lazy dog.\n\n{\n  \"name\": \"selected\",\n  \"value\": 42\n}\n\nSon.".to_owned()))
        );
        // Validation of valid input never produces an edit.
        assert_eq!(run(Language::Json, Command::Validate, "[]", None), Ok(None));
    }

    #[test]
    fn t007_json_minify_keeps_strings_bom_and_literals() {
        assert_eq!(
            minify_json("\u{feff}[ \"a \\\" b\\\\\" , -0.10E+2 ,\r\n null ]").unwrap(),
            "\u{feff}[\"a \\\" b\\\\\",-0.10E+2,null]"
        );
        assert_eq!(minify_json("[1 2]").unwrap_err().column, 4);
    }

    /// The JSON adapter is wired to the T010 minifier and agrees with it on
    /// output and diagnostics, including multi-element containers.
    #[test]
    fn t010_json_adapter_uses_format_crate_minifier() {
        let input = "{\n  \"a\": [1, 2, {\"b\": null}],\n  \"c\": \"x y\"\n}";
        let expected = rustpad_format_json::minify::minify(input).unwrap();
        assert_eq!(expected, "{\"a\":[1,2,{\"b\":null}],\"c\":\"x y\"}");
        assert_eq!(JsonFormatter.minify(input), Ok(expected));
        let bad = "[1,\n 2,,]";
        let direct = rustpad_format_json::minify::minify(bad).unwrap_err();
        let adapted = JsonFormatter.minify(bad).unwrap_err();
        assert_eq!((adapted.line, adapted.column), (direct.line, direct.column));
        assert_eq!((adapted.line, adapted.column), (2, 4));
    }
}
pub mod base64;
pub mod checksum;
pub mod diff;
pub mod json_tree;
pub mod jwt;
pub mod lines;
pub mod log_filter;
pub mod sql;
pub mod timestamp;
pub mod url;
pub mod user_commands;
pub mod uuid;
