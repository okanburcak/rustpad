//! Explicit percent encoding and decoding for editor text (T077).
//!
//! Two modes are kept distinct:
//!
//! * [`UrlMode::Component`] implements RFC 3986 percent-encoding for a URI
//!   component. Unreserved ASCII characters (`A-Z a-z 0-9 - . _ ~`) are copied
//!   verbatim; every other UTF-8 byte is encoded as `%XX` with uppercase hex.
//!   Spaces encode as `%20` and a literal `+` encodes as `%2B`. Decoding does
//!   not treat `+` specially: a raw `+` stays `+`, `%2B` becomes `+` and
//!   `%20` becomes a space.
//! * [`UrlMode::Form`] implements the distinct
//!   `application/x-www-form-urlencoded` form mode. Encoding uses `+` for a
//!   space and `%2B` for a literal plus (and encodes other bytes like URI
//!   component mode). Decoding turns `+` into a space and `%2B` into a literal
//!   plus, so literal plus, encoded plus and space never collapse into each
//!   other.
//!
//! Decoding is strict. A `%` must be followed by exactly two ASCII hex digits;
//! malformed escapes are reported as syntax errors at their exact input offset.
//! Decoded bytes must be valid UTF-8 and must not be binary control data, so a
//! binary or non-UTF-8 payload is reported distinctly from invalid syntax and
//! is never inserted lossily.
//!
//! Snapshot operations are pure. They return an edit bound to the snapshot's
//! [`Version`], which the GTK thread checks with [`UrlResult::into_edit`]
//! against the live document before applying it as one native undoable edit.
//! On any error no edit is produced, so invalid data can never cause a partial
//! replacement.

use std::fmt;
use std::ops::Range;

use rustpad_contracts::{CommandError, Diagnostic, Edit, Snapshot, Version};

/// The encoding convention applied by a URL operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UrlMode {
    /// RFC 3986 component encoding; space is `%20` and plus is `%2B`.
    Component,
    /// `application/x-www-form-urlencoded`; space is `+` and plus is `%2B`.
    Form,
}

/// Alias for callers that refer to the encoding style.
pub type UrlStyle = UrlMode;
/// Alias for callers that refer to URI component versus form mode.
pub type UriMode = UrlMode;

impl UrlMode {
    pub const ALL: [UrlMode; 2] = [UrlMode::Component, UrlMode::Form];

    pub fn label(self) -> &'static str {
        match self {
            UrlMode::Component => "URI component",
            UrlMode::Form => "Form",
        }
    }

    /// Stable action fragment suitable for parameterized menu actions.
    pub fn slug(self) -> &'static str {
        match self {
            UrlMode::Component => "component",
            UrlMode::Form => "form",
        }
    }
}

/// The two explicit URL operations exposed to the editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UrlOperation {
    Encode,
    Decode,
}

impl UrlOperation {
    pub const ALL: [UrlOperation; 2] = [UrlOperation::Encode, UrlOperation::Decode];

    pub fn label(self) -> &'static str {
        match self {
            UrlOperation::Encode => "Encode URL",
            UrlOperation::Decode => "Decode URL",
        }
    }
}

/// Why a URL operation could not produce an editable replacement.
///
/// Invalid percent syntax, non-UTF-8 decoded bytes and binary control data are
/// distinct variants so users and callers can tell malformed escapes apart
/// from valid escapes whose payload cannot be inserted into a text document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UrlError {
    InvalidSelection,
    InvalidSyntax(Diagnostic),
    NonUtf8Output(Diagnostic),
    BinaryOutput(Diagnostic),
}

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UrlError::InvalidSelection => f.write_str("the selection is not valid"),
            UrlError::InvalidSyntax(diagnostic)
            | UrlError::NonUtf8Output(diagnostic)
            | UrlError::BinaryOutput(diagnostic) => fmt::Display::fmt(diagnostic, f),
        }
    }
}

impl std::error::Error for UrlError {}

impl From<UrlError> for CommandError {
    fn from(error: UrlError) -> Self {
        match error {
            UrlError::InvalidSelection => CommandError::InvalidSelection,
            UrlError::InvalidSyntax(diagnostic)
            | UrlError::NonUtf8Output(diagnostic)
            | UrlError::BinaryOutput(diagnostic) => CommandError::Diagnostic(diagnostic),
        }
    }
}

/// An approved replacement for the target snapshot range.
///
/// The result carries the revision it was computed from. Converting it into an
/// [`Edit`] checks document identity and revision first, so stale results are
/// refused and the live buffer remains untouched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UrlResult {
    source: Version,
    edit: Option<Edit>,
}

impl UrlResult {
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

/// Percent-encode a URI component using RFC 3986 unreserved characters.
///
/// Spaces become `%20`; literal plus signs become `%2B`; query separators and
/// all other reserved characters are encoded. Non-ASCII text is encoded from
/// its UTF-8 bytes.
pub fn encode_component(input: &str) -> String {
    encode_with_mode(input, UrlMode::Component)
}

/// Decode a percent-encoded URI component into editor text.
///
/// A raw `+` is preserved as a literal plus. Malformed percent escapes,
/// non-UTF-8 output and binary control output are rejected distinctly; no
/// partial or lossy replacement is ever returned.
pub fn decode_component(input: &str) -> Result<String, UrlError> {
    decode_with_mode(input, UrlMode::Component)
}

/// Form-encode text (`application/x-www-form-urlencoded`).
///
/// Spaces become `+`, while a literal `+` becomes `%2B`, keeping the two
/// distinct. Non-ASCII text is encoded from its UTF-8 bytes.
pub fn encode_form(input: &str) -> String {
    encode_with_mode(input, UrlMode::Form)
}

/// Decode form-encoded editor text.
///
/// A raw `+` becomes a space and `%2B` becomes a literal plus; `%20` also
/// becomes a space. Invalid escapes, non-UTF-8 output and binary output are
/// rejected without producing an edit.
pub fn decode_form(input: &str) -> Result<String, UrlError> {
    decode_with_mode(input, UrlMode::Form)
}

/// Encode text in the requested URL mode.
pub fn encode(input: &str, mode: UrlMode) -> String {
    encode_with_mode(input, mode)
}

/// Decode text in the requested URL mode.
pub fn decode(input: &str, mode: UrlMode) -> Result<String, UrlError> {
    decode_with_mode(input, mode)
}

/// Alias for URI-component percent encoding.
pub fn percent_encode(input: &str) -> String {
    encode_component(input)
}

/// Alias for URI-component percent decoding.
pub fn percent_decode(input: &str) -> Result<String, UrlError> {
    decode_component(input)
}

/// Decode a URI component to raw bytes without UTF-8 or text checks.
///
/// This is useful when a caller needs to inspect or reject a binary payload
/// itself. Use [`decode_component`] before inserting anything into an editor
/// buffer.
pub fn decode_component_bytes(input: &str) -> Result<Vec<u8>, UrlError> {
    decode_bytes_with_mode(input, UrlMode::Component)
}

/// Decode form-encoded text to raw bytes without UTF-8 or text checks.
pub fn decode_form_bytes(input: &str) -> Result<Vec<u8>, UrlError> {
    decode_bytes_with_mode(input, UrlMode::Form)
}

/// Decode text in the requested mode to raw bytes without text checks.
pub fn decode_bytes(input: &str, mode: UrlMode) -> Result<Vec<u8>, UrlError> {
    decode_bytes_with_mode(input, mode)
}

/// Encode the snapshot's selection, or the entire buffer when no non-empty
/// selection is present.
pub fn encode_snapshot(snapshot: &Snapshot<'_>, mode: UrlMode) -> Result<UrlResult, UrlError> {
    let range = target_range(snapshot)?;
    let input = &snapshot.text[range.clone()];
    let replacement = encode_with_mode(input, mode);
    Ok(result_for(snapshot.version, range, input, replacement))
}

/// Decode the snapshot's selection, or the entire buffer when no non-empty
/// selection is present. Errors from a selected range are reported at
/// document coordinates and produce no edit.
pub fn decode_snapshot(snapshot: &Snapshot<'_>, mode: UrlMode) -> Result<UrlResult, UrlError> {
    let range = target_range(snapshot)?;
    let input = &snapshot.text[range.clone()];
    let replacement = decode_with_mode(input, mode)
        .map_err(|error| shift_error(error, snapshot.text, range.start))?;
    Ok(result_for(snapshot.version, range, input, replacement))
}

/// Convenience wrapper for encoding a URI component snapshot.
pub fn encode_component_snapshot(snapshot: &Snapshot<'_>) -> Result<UrlResult, UrlError> {
    encode_snapshot(snapshot, UrlMode::Component)
}

/// Convenience wrapper for decoding a URI component snapshot.
pub fn decode_component_snapshot(snapshot: &Snapshot<'_>) -> Result<UrlResult, UrlError> {
    decode_snapshot(snapshot, UrlMode::Component)
}

/// Convenience wrapper for encoding a form-mode snapshot.
pub fn encode_form_snapshot(snapshot: &Snapshot<'_>) -> Result<UrlResult, UrlError> {
    encode_snapshot(snapshot, UrlMode::Form)
}

/// Convenience wrapper for decoding a form-mode snapshot.
pub fn decode_form_snapshot(snapshot: &Snapshot<'_>) -> Result<UrlResult, UrlError> {
    decode_snapshot(snapshot, UrlMode::Form)
}

/// Dispatch an explicit URL operation against one immutable snapshot.
pub fn run_snapshot(
    snapshot: &Snapshot<'_>,
    operation: UrlOperation,
    mode: UrlMode,
) -> Result<UrlResult, UrlError> {
    match operation {
        UrlOperation::Encode => encode_snapshot(snapshot, mode),
        UrlOperation::Decode => decode_snapshot(snapshot, mode),
    }
}

fn encode_with_mode(input: &str, mode: UrlMode) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut output = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                output.push(byte as char);
            }
            b' ' if mode == UrlMode::Form => output.push('+'),
            _ => {
                output.push('%');
                output.push(HEX[(byte >> 4) as usize] as char);
                output.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    output
}

fn decode_with_mode(input: &str, mode: UrlMode) -> Result<String, UrlError> {
    let bytes = decode_bytes_with_mode(input, mode)?;
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            let offset = error.utf8_error().valid_up_to();
            let byte = error.as_bytes().get(offset).copied().unwrap_or(0);
            let message = format!(
                "decoded URL data is not valid UTF-8 \
                 (invalid byte 0x{byte:02X} at decoded byte {offset}) \
                 and cannot be inserted without loss"
            );
            return Err(UrlError::NonUtf8Output(diagnostic_at(input, 0, message)));
        }
    };
    if let Some((offset, character)) = first_binary_character(&text) {
        let codepoint = character as u32;
        let message = format!(
            "decoded URL data is binary \
             (control character U+{codepoint:04X} at decoded byte {offset}) \
             and cannot be inserted as text"
        );
        return Err(UrlError::BinaryOutput(diagnostic_at(input, 0, message)));
    }
    Ok(text)
}

fn decode_bytes_with_mode(input: &str, mode: UrlMode) -> Result<Vec<u8>, UrlError> {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    let message = "incomplete percent escape; expected two hexadecimal digits";
                    return Err(UrlError::InvalidSyntax(diagnostic_at(
                        input, index, message,
                    )));
                }
                let high = hex_value(bytes[index + 1]);
                let low = hex_value(bytes[index + 2]);
                match (high, low) {
                    (Some(high), Some(low)) => {
                        output.push((high << 4) | low);
                        index += 3;
                    }
                    _ => {
                        let message = "invalid percent escape; expected two hexadecimal digits";
                        return Err(UrlError::InvalidSyntax(diagnostic_at(
                            input, index, message,
                        )));
                    }
                }
            }
            b'+' if mode == UrlMode::Form => {
                output.push(b' ');
                index += 1;
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    Ok(output)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn target_range(snapshot: &Snapshot<'_>) -> Result<Range<usize>, UrlError> {
    match &snapshot.selection {
        Some(range) if snapshot.text.get(range.clone()).is_none() => {
            Err(UrlError::InvalidSelection)
        }
        Some(range) if !range.is_empty() => Ok(range.clone()),
        _ => Ok(0..snapshot.text.len()),
    }
}

fn result_for(
    version: Version,
    range: Range<usize>,
    input: &str,
    replacement: String,
) -> UrlResult {
    let edit = if replacement != input {
        Some(Edit { range, replacement })
    } else {
        None
    };
    UrlResult {
        source: version,
        edit,
    }
}

fn shift_error(error: UrlError, text: &str, start: usize) -> UrlError {
    let shift = |diagnostic: Diagnostic| diagnostic.shifted(text, start).unwrap_or(diagnostic);
    match error {
        UrlError::InvalidSelection => UrlError::InvalidSelection,
        UrlError::InvalidSyntax(diagnostic) => UrlError::InvalidSyntax(shift(diagnostic)),
        UrlError::NonUtf8Output(diagnostic) => UrlError::NonUtf8Output(shift(diagnostic)),
        UrlError::BinaryOutput(diagnostic) => UrlError::BinaryOutput(shift(diagnostic)),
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
        message: "invalid URL input".to_owned(),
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

    fn decode_and_apply(text: &str, mode: UrlMode) -> Result<String, UrlError> {
        let v = version();
        let result = decode_snapshot(&snapshot(v, text, None), mode)?;
        match result
            .into_edit(v)
            .expect("snapshot and live version match")
        {
            Some(edit) => Ok(apply_edit(text, edit)),
            None => Ok(text.to_owned()),
        }
    }

    #[test]
    fn t077_component_reserved_query_separators_spaces_and_plus() {
        assert_eq!(
            encode_component("AZaz09-._~"),
            "AZaz09-._~",
            "RFC 3986 unreserved characters stay literal"
        );
        assert_eq!(
            encode_component("a b+c&d=e?f/g:h#i%j"),
            "a%20b%2Bc%26d%3De%3Ff%2Fg%3Ah%23i%25j"
        );
        assert_eq!(
            encode_component("?q=İstanbul şehir&dil=tr&x=a+b"),
            "%3Fq%3D%C4%B0stanbul%20%C5%9Fehir%26dil%3Dtr%26x%3Da%2Bb"
        );

        // URI-component decoding never treats a raw plus as a space.
        assert_eq!(decode_component("a+b").unwrap(), "a+b");
        assert_eq!(decode_component("a%2Bb").unwrap(), "a+b");
        assert_eq!(decode_component("a%20b").unwrap(), "a b");
        assert_eq!(decode_component("a%2bb").unwrap(), "a+b");
        assert_eq!(decode_component("a%20b%2Bc").unwrap(), "a b+c");
        assert_eq!(
            decode_component("%3Fq%3D%C4%B0stanbul%20%C5%9Fehir%26dil%3Dtr").unwrap(),
            "?q=İstanbul şehir&dil=tr"
        );
    }

    #[test]
    fn t077_form_mode_preserves_literal_plus_encoded_plus_and_space() {
        assert_eq!(encode_form("a b"), "a+b");
        assert_eq!(encode_form("a+b"), "a%2Bb");
        assert_eq!(encode_form("a+b c"), "a%2Bb+c");
        assert_eq!(encode_form("a%20b"), "a%2520b");
        assert_eq!(
            encode_form("İzmir şehir&x=1+2"),
            "%C4%B0zmir+%C5%9Fehir%26x%3D1%2B2"
        );

        // Form decoding: raw plus is space, %2B is plus, %20 is also space.
        assert_eq!(decode_form("a+b").unwrap(), "a b");
        assert_eq!(decode_form("a%2Bb").unwrap(), "a+b");
        assert_eq!(decode_form("a%20b").unwrap(), "a b");
        assert_eq!(decode_form("a+b%2Bc%20d").unwrap(), "a b+c d");
        assert_eq!(
            decode_form("%C4%B0zmir+%C5%9Fehir%26x%3D1%2B2").unwrap(),
            "İzmir şehir&x=1+2"
        );

        // The two modes remain distinct and round-trip their own output.
        let text = "İstanbul + şehir & x = 1 + 2";
        let component = encode_component(text);
        let form = encode_form(text);
        assert_ne!(component, form);
        assert!(!component.contains('+'));
        assert!(form.contains('+'));
        assert_eq!(decode_component(&component).unwrap(), text);
        assert_eq!(decode_form(&form).unwrap(), text);

        // Cross-mode decoding must not conflate the three cases.
        assert_eq!(decode_component("+%2B%20").unwrap(), "++ ");
        assert_eq!(decode_form("+%2B%20").unwrap(), " + ");
    }

    #[test]
    fn t077_turkish_text_round_trips_in_both_modes() {
        let text = "İstanbul'da güzel bir gün: şğüöçıİ 😀\r\n";
        for mode in UrlMode::ALL {
            let encoded = encode(text, mode);
            assert!(encoded.is_ascii(), "{mode:?}: {encoded}");
            assert!(!encoded.contains('\n') && !encoded.contains('\r'));
            assert_eq!(decode(&encoded, mode).unwrap(), text);
            assert_eq!(decode_bytes(&encoded, mode).unwrap(), text.as_bytes());
        }
        assert_eq!(
            encode_component("şğüöçıİ"),
            "%C5%9F%C4%9F%C3%BC%C3%B6%C3%A7%C4%B1%C4%B0"
        );
        assert_eq!(
            encode_form("şğüöçıİ"),
            "%C5%9F%C4%9F%C3%BC%C3%B6%C3%A7%C4%B1%C4%B0"
        );
    }

    #[test]
    fn t077_malformed_percent_escapes_and_binary_or_non_utf8_are_distinct() {
        for invalid in ["%", "%2", "%GG", "%2G", "%g0", "abc%", "abc%4", "%41%ZZ"] {
            match decode_component(invalid) {
                Err(UrlError::InvalidSyntax(diagnostic)) => {
                    assert!(
                        diagnostic.message.contains("percent escape"),
                        "{invalid}: {}",
                        diagnostic.message
                    );
                    assert!(diagnostic.to_string().contains("percent escape"));
                }
                other => panic!("{invalid}: expected invalid syntax, got {other:?}"),
            }
        }
        // The same strict escape rules apply to form mode.
        assert!(matches!(
            decode_form("a+b%zz"),
            Err(UrlError::InvalidSyntax(_))
        ));
        match decode_form("%") {
            Err(UrlError::InvalidSyntax(diagnostic)) => {
                assert_eq!((diagnostic.line, diagnostic.column), (1, 1));
            }
            other => panic!("expected invalid syntax, got {other:?}"),
        }

        // Valid escapes whose bytes are not UTF-8 are not syntax errors.
        for non_utf8 in ["%FF", "%C3%28", "%A0%A1", "ok%ED%A0%80"] {
            match decode_component(non_utf8) {
                Err(UrlError::NonUtf8Output(diagnostic)) => {
                    assert!(
                        diagnostic.message.contains("not valid UTF-8"),
                        "{non_utf8}: {}",
                        diagnostic.message
                    );
                }
                other => panic!("{non_utf8}: expected non-UTF-8 output, got {other:?}"),
            }
        }

        // Valid UTF-8 that decodes to binary control data is a separate error.
        for binary in ["%00", "%01%02", "%7F", "%C2%80"] {
            match decode_component(binary) {
                Err(UrlError::BinaryOutput(diagnostic)) => {
                    assert!(
                        diagnostic.message.contains("binary"),
                        "{binary}: {}",
                        diagnostic.message
                    );
                }
                other => panic!("{binary}: expected binary output, got {other:?}"),
            }
        }

        // Raw byte decoding keeps exact payloads available for inspection.
        assert_eq!(
            decode_component_bytes("%FF%00%2B+").unwrap(),
            vec![0xff, 0x00, b'+', b'+']
        );
        assert_eq!(
            decode_form_bytes("+%2B%20%00").unwrap(),
            vec![b' ', b'+', b' ', 0x00]
        );

        // Tab and line breaks remain valid editor text.
        let text = "\tline one\nline two\r\n";
        assert_eq!(decode_component(&encode_component(text)).unwrap(), text);
        assert_eq!(decode_form(&encode_form(text)).unwrap(), text);
    }

    #[test]
    fn t077_snapshot_selection_preserves_context_and_line_endings() {
        let text = "Başlık\r\nİstanbul: selam dünya + 😀\r\nSon satır";
        let selected = "selam dünya + 😀";
        let start = text.find(selected).unwrap();
        let range = start..start + selected.len();
        let v = version();

        for mode in UrlMode::ALL {
            let encoded_result =
                encode_snapshot(&snapshot(v, text, Some(range.clone())), mode).unwrap();
            let encoded_edit = encoded_result.into_edit(v).unwrap().unwrap();
            assert_eq!(encoded_edit.range, range);
            assert_eq!(encoded_edit.replacement, encode(selected, mode));
            let encoded_document = apply_edit(text, encoded_edit);
            let encoded_end = start + encode(selected, mode).len();
            assert_eq!(&encoded_document[..start], &text[..start]);
            assert_eq!(&encoded_document[encoded_end..], &text[range.end..]);
            assert_eq!(encoded_document.matches("\r\n").count(), 2);

            let decoded_result = decode_snapshot(
                &snapshot(v, &encoded_document, Some(start..encoded_end)),
                mode,
            )
            .unwrap();
            let decoded_edit = decoded_result.into_edit(v).unwrap().unwrap();
            assert_eq!(decoded_edit.range, start..encoded_end);
            assert_eq!(apply_edit(&encoded_document, decoded_edit), text);
            assert_eq!(&text.as_bytes()[range.clone()], selected.as_bytes());
        }
    }

    #[test]
    fn t077_invalid_data_never_produces_partial_replacement() {
        let v = version();
        let original = "önce\r\n{payload}\r\nsonra";

        let invalid = original.replace("{payload}", "%41%ZZ");
        let start = invalid.find("%41%ZZ").unwrap();
        let end = start + "%41%ZZ".len();
        match decode_snapshot(&snapshot(v, &invalid, Some(start..end)), UrlMode::Component) {
            Err(UrlError::InvalidSyntax(diagnostic)) => {
                assert_eq!(diagnostic.line, 2);
                assert_eq!(diagnostic.column, 4, "diagnostic points at malformed %");
                assert!(diagnostic.to_string().contains("percent escape"));
                // Even though %41 decodes to 'A', no partial replacement is
                // returned when the later escape is malformed.
                assert!(decode_and_apply(&invalid, UrlMode::Component).is_err());
                assert_eq!(invalid, original.replace("{payload}", "%41%ZZ"));
            }
            other => panic!("expected invalid syntax, got {other:?}"),
        }

        let non_utf8 = original.replace("{payload}", "%FF");
        let start = non_utf8.find("%FF").unwrap();
        let end = start + "%FF".len();
        match decode_snapshot(&snapshot(v, &non_utf8, Some(start..end)), UrlMode::Form) {
            Err(UrlError::NonUtf8Output(diagnostic)) => {
                assert_eq!((diagnostic.line, diagnostic.column), (2, 1));
                assert!(diagnostic.to_string().contains("not valid UTF-8"));
                assert!(decode_and_apply(&non_utf8, UrlMode::Form).is_err());
            }
            other => panic!("expected non-UTF-8 output, got {other:?}"),
        }

        let binary = original.replace("{payload}", "%00%01");
        let start = binary.find("%00%01").unwrap();
        let end = start + "%00%01".len();
        match decode_snapshot(&snapshot(v, &binary, Some(start..end)), UrlMode::Component) {
            Err(UrlError::BinaryOutput(diagnostic)) => {
                assert_eq!((diagnostic.line, diagnostic.column), (2, 1));
                assert!(diagnostic.to_string().contains("binary"));
                assert!(decode_and_apply(&binary, UrlMode::Component).is_err());
            }
            other => panic!("expected binary output, got {other:?}"),
        }
    }

    #[test]
    fn t077_collapsed_selection_targets_full_buffer_and_rejects_bad_ranges() {
        let text = "ş\r\nfoo+bar baz";
        let v = version();
        for selection in [None, Some(0..0), Some(text.len()..text.len())] {
            for mode in UrlMode::ALL {
                let result = encode_snapshot(&snapshot(v, text, selection.clone()), mode).unwrap();
                let edit = result.into_edit(v).unwrap().unwrap();
                assert_eq!(edit.range, 0..text.len());
                assert_eq!(edit.replacement, encode(text, mode));
            }
        }

        let reversed = || {
            let start = 4usize;
            let end = 2usize;
            start..end
        };
        for selection in [1..2, 0..text.len() + 1, reversed()] {
            for mode in UrlMode::ALL {
                assert_eq!(
                    encode_snapshot(&snapshot(v, text, Some(selection.clone())), mode),
                    Err(UrlError::InvalidSelection)
                );
                assert_eq!(
                    decode_snapshot(&snapshot(v, text, Some(selection.clone())), mode),
                    Err(UrlError::InvalidSelection)
                );
            }
        }
    }

    #[test]
    fn t077_stale_revision_wrong_document_and_no_op_have_no_edit() {
        let v = version();
        let text = "Türkçe metin + boşluk";
        let result = encode_snapshot(&snapshot(v, text, None), UrlMode::Component).unwrap();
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

        for mode in UrlMode::ALL {
            for result in [
                encode_snapshot(&snapshot(v, "", None), mode).unwrap(),
                decode_snapshot(&snapshot(v, "", None), mode).unwrap(),
                // Decoding already-unreserved text is a no-op with no edit.
                decode_snapshot(&snapshot(v, "AZaz09-._~", None), mode).unwrap(),
            ] {
                assert!(result.edit().is_none());
                assert_eq!(result.into_edit(v), Ok(None));
            }
        }
    }

    #[test]
    fn t077_operation_dispatch_labels_and_aliases() {
        assert_eq!(UrlMode::ALL, [UrlMode::Component, UrlMode::Form]);
        assert_eq!(UrlMode::Component.label(), "URI component");
        assert_eq!(UrlMode::Form.label(), "Form");
        assert_eq!(
            [UrlMode::Component.slug(), UrlMode::Form.slug()],
            ["component", "form"]
        );
        assert_eq!(
            UrlOperation::ALL,
            [UrlOperation::Encode, UrlOperation::Decode]
        );
        assert_eq!(UrlOperation::Encode.label(), "Encode URL");
        assert_eq!(UrlOperation::Decode.label(), "Decode URL");

        assert_eq!(percent_encode("a b+c"), "a%20b%2Bc");
        assert_eq!(percent_decode("a%20b%2Bc").unwrap(), "a b+c");

        let text = "İzmir 😀 + deneme";
        let v = version();
        for mode in UrlMode::ALL {
            assert_eq!(
                encode_component_snapshot(&snapshot(v, text, None)).unwrap(),
                encode_snapshot(&snapshot(v, text, None), UrlMode::Component).unwrap()
            );
            assert_eq!(
                encode_form_snapshot(&snapshot(v, text, None)).unwrap(),
                encode_snapshot(&snapshot(v, text, None), UrlMode::Form).unwrap()
            );
            assert_eq!(
                decode_component_snapshot(&snapshot(v, "a%20b", None)).unwrap(),
                decode_snapshot(&snapshot(v, "a%20b", None), UrlMode::Component).unwrap()
            );
            assert_eq!(
                decode_form_snapshot(&snapshot(v, "a+b", None)).unwrap(),
                decode_snapshot(&snapshot(v, "a+b", None), UrlMode::Form).unwrap()
            );
            let encoded_result =
                run_snapshot(&snapshot(v, text, None), UrlOperation::Encode, mode).unwrap();
            let edit = encoded_result.into_edit(v).unwrap().unwrap();
            let encoded = apply_edit(text, edit);
            assert_eq!(encoded, encode(text, mode));

            let decoded_result =
                run_snapshot(&snapshot(v, &encoded, None), UrlOperation::Decode, mode).unwrap();
            let edit = decoded_result.into_edit(v).unwrap().unwrap();
            assert_eq!(apply_edit(&encoded, edit), text);
        }
    }
}
