//! Explicit Base64 encode and decode operations for editor text.
//!
//! Encoding operates on the UTF-8 bytes of the selected snapshot text and emits
//! canonical RFC 4648 Base64 with padding. Decoding accepts only canonical
//! Base64 (standard alphabet and required canonical padding) so malformed input
//! is reported instead of repaired. Decoded bytes must be valid UTF-8 and
//! printable editor text; non-UTF-8 data and binary control bytes are rejected
//! instead of being inserted lossily.
//!
//! Snapshot operations are pure. They return an edit bound to the snapshot's
//! [`Version`], which the GTK thread checks with [`Base64Result::into_edit`]
//! against the live document before applying it as one native undoable edit.

use std::fmt;
use std::ops::Range;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use rustpad_contracts::{CommandError, Diagnostic, Edit, Snapshot, Version};

/// The two explicit Base64 operations exposed to the editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Base64Operation {
    Encode,
    Decode,
}

impl Base64Operation {
    pub const ALL: [Base64Operation; 2] = [Base64Operation::Encode, Base64Operation::Decode];

    pub fn label(self) -> &'static str {
        match self {
            Base64Operation::Encode => "Encode Base64",
            Base64Operation::Decode => "Decode Base64",
        }
    }
}

/// Why a Base64 operation could not produce an editable replacement.
///
/// Invalid syntax, non-UTF-8 output and binary output are separate variants so
/// callers and users can tell malformed Base64 apart from valid Base64 whose
/// payload cannot be inserted into a text document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Base64Error {
    InvalidSelection,
    InvalidSyntax(Diagnostic),
    NonUtf8Output(Diagnostic),
    BinaryOutput(Diagnostic),
}

impl fmt::Display for Base64Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Base64Error::InvalidSelection => f.write_str("the selection is not valid"),
            Base64Error::InvalidSyntax(diagnostic)
            | Base64Error::NonUtf8Output(diagnostic)
            | Base64Error::BinaryOutput(diagnostic) => fmt::Display::fmt(diagnostic, f),
        }
    }
}

impl std::error::Error for Base64Error {}

impl From<Base64Error> for CommandError {
    fn from(error: Base64Error) -> Self {
        match error {
            Base64Error::InvalidSelection => CommandError::InvalidSelection,
            Base64Error::InvalidSyntax(diagnostic)
            | Base64Error::NonUtf8Output(diagnostic)
            | Base64Error::BinaryOutput(diagnostic) => CommandError::Diagnostic(diagnostic),
        }
    }
}

/// An approved replacement for the target snapshot range.
///
/// The result carries the revision it was computed from. Converting it into an
/// [`Edit`] checks document identity and revision first, so stale results are
/// refused and the live buffer remains untouched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Base64Result {
    source: Version,
    edit: Option<Edit>,
}

impl Base64Result {
    pub fn source(&self) -> Version {
        self.source
    }

    pub fn edit(&self) -> Option<&Edit> {
        self.edit.as_ref()
    }

    pub fn into_edit(self, current: Version) -> Result<Option<Edit>, CommandError> {
        if self.source.document != current.document {
            return Err(CommandError::WrongDocument);
        }
        if self.source.revision != current.revision {
            return Err(CommandError::StaleRevision);
        }
        Ok(self.edit)
    }
}

/// Encode text as canonical padded standard Base64 of its UTF-8 bytes.
pub fn encode(input: &str) -> String {
    STANDARD.encode(input.as_bytes())
}

/// Decode canonical padded standard Base64 into editor text.
///
/// Invalid syntax, non-UTF-8 payloads and binary control characters are
/// rejected with distinct errors; no lossy replacement is ever returned.
pub fn decode(input: &str) -> Result<String, Base64Error> {
    let bytes = decode_bytes(input)?;
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            let offset = error.utf8_error().valid_up_to();
            let byte = error.as_bytes().get(offset).copied().unwrap_or(0);
            let message = format!(
                "decoded Base64 data is not valid UTF-8 \
                 (invalid byte 0x{byte:02X} at decoded byte {offset}) \
                 and cannot be inserted without loss"
            );
            return Err(Base64Error::NonUtf8Output(diagnostic_at(input, 0, message)));
        }
    };
    if let Some((offset, character)) = first_binary_character(&text) {
        let codepoint = character as u32;
        let message = format!(
            "decoded Base64 data is binary \
             (control character U+{codepoint:04X} at decoded byte {offset}) \
             and cannot be inserted as text"
        );
        return Err(Base64Error::BinaryOutput(diagnostic_at(input, 0, message)));
    }
    Ok(text)
}

/// Alias for [`encode`] that makes the text-to-text contract explicit.
pub fn encode_text(input: &str) -> String {
    encode(input)
}

/// Alias for [`decode`] that makes the text-to-text contract explicit.
pub fn decode_text(input: &str) -> Result<String, Base64Error> {
    decode(input)
}

/// Decode canonical padded standard Base64 to raw bytes without text checks.
///
/// This is useful when a caller needs to inspect or reject a binary payload
/// itself. Use [`decode`] before inserting anything into an editor buffer.
pub fn decode_bytes(input: &str) -> Result<Vec<u8>, Base64Error> {
    STANDARD.decode(input.as_bytes()).map_err(|error| {
        let offset = match &error {
            base64::DecodeError::InvalidByte(offset, _)
            | base64::DecodeError::InvalidLastSymbol(offset, _) => *offset,
            base64::DecodeError::InvalidLength(_) | base64::DecodeError::InvalidPadding => {
                input.len()
            }
        };
        Base64Error::InvalidSyntax(diagnostic_at(
            input,
            offset,
            format!("invalid Base64 syntax: {error}"),
        ))
    })
}

/// Encode the snapshot's selection, or the entire buffer when no non-empty
/// selection is present.
pub fn encode_snapshot(snapshot: &Snapshot<'_>) -> Result<Base64Result, Base64Error> {
    let range = target_range(snapshot)?;
    let input = &snapshot.text[range.clone()];
    let replacement = encode(input);
    let edit = if replacement != input {
        Some(Edit { range, replacement })
    } else {
        None
    };
    Ok(Base64Result {
        source: snapshot.version,
        edit,
    })
}

/// Decode the snapshot's selection, or the entire buffer when no non-empty
/// selection is present. Errors from a selected range are reported at
/// document coordinates.
pub fn decode_snapshot(snapshot: &Snapshot<'_>) -> Result<Base64Result, Base64Error> {
    let range = target_range(snapshot)?;
    let input = &snapshot.text[range.clone()];
    let replacement =
        decode(input).map_err(|error| shift_error(error, snapshot.text, range.start))?;
    let edit = if replacement != input {
        Some(Edit { range, replacement })
    } else {
        None
    };
    Ok(Base64Result {
        source: snapshot.version,
        edit,
    })
}

/// Dispatch an explicit Base64 operation against one immutable snapshot.
pub fn run_snapshot(
    snapshot: &Snapshot<'_>,
    operation: Base64Operation,
) -> Result<Base64Result, Base64Error> {
    match operation {
        Base64Operation::Encode => encode_snapshot(snapshot),
        Base64Operation::Decode => decode_snapshot(snapshot),
    }
}

fn target_range(snapshot: &Snapshot<'_>) -> Result<Range<usize>, Base64Error> {
    match &snapshot.selection {
        Some(range) if snapshot.text.get(range.clone()).is_none() => {
            Err(Base64Error::InvalidSelection)
        }
        Some(range) if !range.is_empty() => Ok(range.clone()),
        _ => Ok(0..snapshot.text.len()),
    }
}

fn shift_error(error: Base64Error, text: &str, start: usize) -> Base64Error {
    let shift = |diagnostic: Diagnostic| diagnostic.shifted(text, start).unwrap_or(diagnostic);
    match error {
        Base64Error::InvalidSelection => Base64Error::InvalidSelection,
        Base64Error::InvalidSyntax(diagnostic) => Base64Error::InvalidSyntax(shift(diagnostic)),
        Base64Error::NonUtf8Output(diagnostic) => Base64Error::NonUtf8Output(shift(diagnostic)),
        Base64Error::BinaryOutput(diagnostic) => Base64Error::BinaryOutput(shift(diagnostic)),
    }
}

fn diagnostic_at(text: &str, byte: usize, message: impl Into<String>) -> Diagnostic {
    let mut offset = byte.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    Diagnostic::at(text, offset, message).unwrap_or_else(|| Diagnostic {
        line: 1,
        column: 1,
        message: "invalid Base64 input".to_owned(),
    })
}

fn first_binary_character(text: &str) -> Option<(usize, char)> {
    text.char_indices().find(|(_, character)| {
        let codepoint = *character as u32;
        let allowed_whitespace = matches!(*character, '\t' | '\n' | '\r');
        !allowed_whitespace && (codepoint < 0x20 || (0x7f..=0x9f).contains(&codepoint))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpad_contracts::{DocumentId, Revision, Selection};

    fn version() -> Version {
        Version {
            document: DocumentId(1),
            revision: Revision(7),
        }
    }

    fn snapshot<'a>(version: Version, text: &'a str, selection: Option<Selection>) -> Snapshot<'a> {
        Snapshot {
            version,
            text,
            selection,
        }
    }

    fn apply_edit(text: &str, edit: Edit) -> String {
        let mut output = text.to_owned();
        output.replace_range(edit.range, &edit.replacement);
        output
    }

    #[test]
    fn t069_rfc4648_vectors_padding_and_invalid_syntax() {
        let vectors = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (plain, encoded) in vectors {
            assert_eq!(encode(plain), encoded);
            assert_eq!(decode(encoded), Ok(plain.to_owned()));
            assert_eq!(encode_text(plain), encoded);
            assert_eq!(decode_text(encoded), Ok(plain.to_owned()));
        }

        // Missing, extra and non-canonical padding are syntax errors, not
        // repaired input. Whitespace is not silently stripped either.
        for invalid in [
            "Zg",
            "Zg=",
            "Zg===",
            "Zh==",
            "Zm9v====",
            "SGVs bG8=",
            "Zg==\n",
        ] {
            match decode(invalid) {
                Err(Base64Error::InvalidSyntax(diagnostic)) => {
                    assert!(
                        diagnostic.message.contains("invalid Base64"),
                        "{invalid}: {}",
                        diagnostic.message
                    );
                    assert!(diagnostic.to_string().contains("invalid Base64"));
                }
                other => panic!("{invalid}: expected invalid syntax, got {other:?}"),
            }
        }

        // Non-ASCII editor characters are invalid Base64 syntax, not non-UTF-8
        // decoded output.
        assert!(matches!(decode("şğü"), Err(Base64Error::InvalidSyntax(_))));
    }

    #[test]
    fn t069_turkish_example_round_trips() {
        let text = "İstanbul'da güzel bir gün: şğüöçıİ 😀\r\n";
        let encoded = encode(text);
        assert!(encoded.is_ascii());
        assert_eq!(encoded.len() % 4, 0);
        assert!(!encoded.contains('\n') && !encoded.contains('\r'));
        assert_eq!(decode_bytes(&encoded).unwrap(), text.as_bytes());
        assert_eq!(decode(&encoded).unwrap(), text);

        let v = version();
        let encoded_result = encode_snapshot(&snapshot(v, text, None)).unwrap();
        let encoded_edit = encoded_result.into_edit(v).unwrap().unwrap();
        assert_eq!(encoded_edit.range, 0..text.len());
        let encoded_document = apply_edit(text, encoded_edit);

        let decoded_result = decode_snapshot(&snapshot(
            v,
            &encoded_document,
            Some(0..encoded_document.len()),
        ))
        .unwrap();
        let decoded_edit = decoded_result.into_edit(v).unwrap().unwrap();
        assert_eq!(decoded_edit.range, 0..encoded_document.len());
        assert_eq!(apply_edit(&encoded_document, decoded_edit), text);
    }

    #[test]
    fn t069_selection_edit_preserves_context_and_line_endings() {
        let text = "Başlık\r\nİstanbul: selam dünya 😀\r\nSon satır";
        let selected = "selam dünya 😀";
        let start = text.find(selected).unwrap();
        let range = start..start + selected.len();
        let v = version();

        let encoded_result = encode_snapshot(&snapshot(v, text, Some(range.clone()))).unwrap();
        let encoded_edit = encoded_result.into_edit(v).unwrap().unwrap();
        assert_eq!(encoded_edit.range, range);
        assert_eq!(encoded_edit.replacement, encode(selected));
        let encoded_document = apply_edit(text, encoded_edit);
        assert_eq!(&encoded_document[..start], &text[..start]);
        let encoded_end = start + encode(selected).len();
        assert_eq!(&encoded_document[encoded_end..], &text[range.end..]);
        assert_eq!(encoded_document.matches("\r\n").count(), 2);

        let decoded_result =
            decode_snapshot(&snapshot(v, &encoded_document, Some(start..encoded_end))).unwrap();
        let decoded_edit = decoded_result.into_edit(v).unwrap().unwrap();
        assert_eq!(decoded_edit.range, start..encoded_end);
        assert_eq!(apply_edit(&encoded_document, decoded_edit), text);
        assert_eq!(&text.as_bytes()[range], selected.as_bytes());
    }

    #[test]
    fn t069_collapsed_selection_targets_full_buffer_and_rejects_bad_ranges() {
        let text = "ş\r\nfoo";
        let v = version();
        for selection in [None, Some(0..0), Some(text.len()..text.len())] {
            let result = encode_snapshot(&snapshot(v, text, selection)).unwrap();
            let edit = result.into_edit(v).unwrap().unwrap();
            assert_eq!(edit.range, 0..text.len());
            assert_eq!(edit.replacement, encode(text));
        }

        let reversed = || {
            let start = 4usize;
            let end = 2usize;
            start..end
        };
        for selection in [1..2, 0..text.len() + 1, reversed()] {
            assert_eq!(
                encode_snapshot(&snapshot(v, text, Some(selection))),
                Err(Base64Error::InvalidSelection)
            );
        }
    }

    #[test]
    fn t069_invalid_input_and_binary_output_leave_original_unchanged() {
        let v = version();
        let original = "önce\r\n{payload}\r\nsonra";

        let invalid_input = original.replace("{payload}", "not base64!");
        let bad_start = invalid_input.find("not base64!").unwrap();
        let bad_end = bad_start + "not base64!".len();
        match decode_snapshot(&snapshot(v, &invalid_input, Some(bad_start..bad_end))) {
            Err(Base64Error::InvalidSyntax(diagnostic)) => {
                assert_eq!(diagnostic.line, 2);
                assert!(diagnostic.column >= 1);
                assert!(diagnostic.to_string().contains("invalid Base64"));
                assert_eq!(invalid_input, original.replace("{payload}", "not base64!"));
            }
            other => panic!("expected invalid syntax, got {other:?}"),
        }

        let non_utf8 = STANDARD.encode([0xff, 0xfe]);
        let non_utf8_text = original.replace("{payload}", &non_utf8);
        let start = non_utf8_text.find(&non_utf8).unwrap();
        let end = start + non_utf8.len();
        match decode_snapshot(&snapshot(v, &non_utf8_text, Some(start..end))) {
            Err(Base64Error::NonUtf8Output(diagnostic)) => {
                assert_eq!((diagnostic.line, diagnostic.column), (2, 1));
                assert!(diagnostic.to_string().contains("not valid UTF-8"));
                assert_eq!(non_utf8_text, original.replace("{payload}", &non_utf8));
            }
            other => panic!("expected non-UTF-8 output, got {other:?}"),
        }

        let binary = STANDARD.encode([0x00, 0x01, 0x02]);
        let binary_text = original.replace("{payload}", &binary);
        let start = binary_text.find(&binary).unwrap();
        let end = start + binary.len();
        match decode_snapshot(&snapshot(v, &binary_text, Some(start..end))) {
            Err(Base64Error::BinaryOutput(diagnostic)) => {
                assert_eq!((diagnostic.line, diagnostic.column), (2, 1));
                assert!(diagnostic.to_string().contains("binary"));
                assert_eq!(binary_text, original.replace("{payload}", &binary));
            }
            other => panic!("expected binary output, got {other:?}"),
        }

        // Raw byte decoding keeps the exact payload available for inspection.
        assert_eq!(decode_bytes("/wA=").unwrap(), vec![0xff, 0x00]);
        assert_eq!(decode_bytes("AAEC").unwrap(), vec![0x00, 0x01, 0x02]);

        // Ordinary tab and line-ending characters are still valid editor text.
        let text_with_controls = "\tline one\nline two\r\n";
        let encoded = encode(text_with_controls);
        assert_eq!(decode(&encoded).unwrap(), text_with_controls);
    }

    #[test]
    fn t069_stale_revision_wrong_document_and_no_op_have_no_edit() {
        let v = version();
        let text = "Türkçe metin";
        let result = encode_snapshot(&snapshot(v, text, None)).unwrap();
        let mut stale = v;
        stale.revision = Revision(8);
        assert_eq!(
            result.clone().into_edit(stale),
            Err(CommandError::StaleRevision)
        );
        let mut wrong = v;
        wrong.document = DocumentId(2);
        assert_eq!(
            result.clone().into_edit(wrong),
            Err(CommandError::WrongDocument)
        );
        let edit = result.into_edit(v).unwrap().unwrap();
        assert_eq!(edit.range, 0..text.len());
        assert_ne!(apply_edit(text, edit), text);

        for result in [
            encode_snapshot(&snapshot(v, "", None)).unwrap(),
            decode_snapshot(&snapshot(v, "", None)).unwrap(),
        ] {
            assert!(result.edit().is_none());
            assert_eq!(result.into_edit(v), Ok(None));
        }
    }

    #[test]
    fn t069_operation_dispatch_uses_snapshot_encode_and_decode() {
        assert_eq!(
            Base64Operation::ALL,
            [Base64Operation::Encode, Base64Operation::Decode]
        );
        assert_eq!(Base64Operation::Encode.label(), "Encode Base64");
        assert_eq!(Base64Operation::Decode.label(), "Decode Base64");

        let text = "İzmir 😀";
        let v = version();
        let encoded_result =
            run_snapshot(&snapshot(v, text, None), Base64Operation::Encode).unwrap();
        let edit = encoded_result.into_edit(v).unwrap().unwrap();
        let encoded = apply_edit(text, edit);
        assert_eq!(encoded, encode(text));

        let decoded_result =
            run_snapshot(&snapshot(v, &encoded, None), Base64Operation::Decode).unwrap();
        let edit = decoded_result.into_edit(v).unwrap().unwrap();
        assert_eq!(apply_edit(&encoded, edit), text);
    }
}
