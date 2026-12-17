//! Generate UUID v4 values for insertion or copy-only use.
//!
//! Values come from [`uuid::Uuid::new_v4`], which uses the crate's system
//! randomness (the `uuid` dependency's `v4` feature). Formatting is always an
//! explicit choice: hyphenated, simple (32 hex digits), braced or URN form,
//! each in lower or upper case. A batch can contain one or several values,
//! joined with an explicit separator (newline by default).
//!
//! Snapshot operations are pure and follow the same pattern as the other
//! text tools:
//!
//! * a non-empty selection is replaced by the generated text;
//! * a collapsed selection inserts at that UTF-8 byte offset, preserving the
//!   text on both sides;
//! * an absent selection appends at the end of the snapshot, preserving all
//!   existing bytes.
//!
//! Insert mode produces exactly one revision-guarded [`Edit`], so committing it
//! on the GTK thread is one native user action and one Undo removes the whole
//! batch. Copy-only mode returns the same generated text with no edit, so it
//! never touches the document, revision, dirty state or undo history. Copy-only
//! is also allowed in read-only mode; insert mode refuses read-only snapshots
//! with [`UuidError::ReadOnly`]. Invalid counts and invalid selections produce
//! no edit.

use std::fmt;
use std::ops::Range;

use rustpad_contracts::{CommandError, Diagnostic, Edit, Snapshot, Version};
use uuid::{Uuid, Variant};

/// Largest batch accepted in one request. This keeps generated text bounded.
pub const MAX_BATCH_COUNT: usize = 10_000;

/// Explicit representation for generated UUID values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UuidFormat {
    /// `xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx` (lower case)
    Hyphenated,
    /// `xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx` (upper case)
    HyphenatedUpper,
    /// `xxxxxxxxxxxx4xxxyxxxxxxxxxxxxxxx` (lower case)
    Simple,
    /// `xxxxxxxxxxxx4xxxyxxxxxxxxxxxxxxx` (upper case)
    SimpleUpper,
    /// `{xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx}` (lower case)
    Braced,
    /// `{xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx}` (upper case)
    BracedUpper,
    /// `urn:uuid:xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx` (lower case)
    Urn,
    /// `URN:UUID:xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx` (upper case)
    UrnUpper,
}

impl UuidFormat {
    pub const ALL: [UuidFormat; 8] = [
        UuidFormat::Hyphenated,
        UuidFormat::HyphenatedUpper,
        UuidFormat::Simple,
        UuidFormat::SimpleUpper,
        UuidFormat::Braced,
        UuidFormat::BracedUpper,
        UuidFormat::Urn,
        UuidFormat::UrnUpper,
    ];

    pub fn label(self) -> &'static str {
        match self {
            UuidFormat::Hyphenated => "Hyphenated lowercase",
            UuidFormat::HyphenatedUpper => "Hyphenated uppercase",
            UuidFormat::Simple => "Simple lowercase",
            UuidFormat::SimpleUpper => "Simple uppercase",
            UuidFormat::Braced => "Braced lowercase",
            UuidFormat::BracedUpper => "Braced uppercase",
            UuidFormat::Urn => "URN lowercase",
            UuidFormat::UrnUpper => "URN uppercase",
        }
    }

    pub fn is_uppercase(self) -> bool {
        matches!(
            self,
            UuidFormat::HyphenatedUpper
                | UuidFormat::SimpleUpper
                | UuidFormat::BracedUpper
                | UuidFormat::UrnUpper
        )
    }

    pub fn has_hyphens(self) -> bool {
        !matches!(self, UuidFormat::Simple | UuidFormat::SimpleUpper)
    }

    /// Render one UUID in this exact format.
    pub fn format(self, uuid: &Uuid) -> String {
        let base = match self {
            UuidFormat::Hyphenated | UuidFormat::HyphenatedUpper => uuid.hyphenated().to_string(),
            UuidFormat::Simple | UuidFormat::SimpleUpper => uuid.simple().to_string(),
            UuidFormat::Braced | UuidFormat::BracedUpper => uuid.braced().to_string(),
            UuidFormat::Urn | UuidFormat::UrnUpper => uuid.urn().to_string(),
        };
        if self.is_uppercase() {
            base.to_ascii_uppercase()
        } else {
            base
        }
    }
}

/// Separator between values in a batch. Defaults to a single `\n`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UuidSeparator {
    Newline,
    CrLf,
    Space,
    Comma,
    CommaSpace,
}

impl UuidSeparator {
    pub const ALL: [UuidSeparator; 5] = [
        UuidSeparator::Newline,
        UuidSeparator::CrLf,
        UuidSeparator::Space,
        UuidSeparator::Comma,
        UuidSeparator::CommaSpace,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            UuidSeparator::Newline => "\n",
            UuidSeparator::CrLf => "\r\n",
            UuidSeparator::Space => " ",
            UuidSeparator::Comma => ",",
            UuidSeparator::CommaSpace => ", ",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            UuidSeparator::Newline => "New line",
            UuidSeparator::CrLf => "CRLF",
            UuidSeparator::Space => "Space",
            UuidSeparator::Comma => "Comma",
            UuidSeparator::CommaSpace => "Comma and space",
        }
    }
}

/// Parameters for one UUID generation request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UuidOptions {
    pub count: usize,
    pub format: UuidFormat,
    pub separator: UuidSeparator,
    /// Generate text for copying without proposing a document edit.
    pub copy_only: bool,
    /// Current document read-only state. Inserting refuses a protected
    /// document; copy-only only produces clipboard text.
    pub read_only: bool,
}

/// Alternate name matching the request-oriented tool modules.
pub type UuidRequest = UuidOptions;

impl Default for UuidOptions {
    fn default() -> Self {
        Self {
            count: 1,
            format: UuidFormat::Hyphenated,
            separator: UuidSeparator::Newline,
            copy_only: false,
            read_only: false,
        }
    }
}

impl UuidOptions {
    pub fn new(count: usize, format: UuidFormat) -> Self {
        Self {
            count,
            format,
            ..Self::default()
        }
    }

    pub fn with_separator(mut self, separator: UuidSeparator) -> Self {
        self.separator = separator;
        self
    }

    pub fn copy_only(mut self) -> Self {
        self.copy_only = true;
        self
    }

    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }
}

/// Why a UUID request could not produce a result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UuidError {
    /// Batch count must be between 1 and [`MAX_BATCH_COUNT`].
    InvalidCount { requested: usize, max: usize },
    /// Insert mode was requested for a read-only document.
    ReadOnly,
    /// The snapshot selection is out of bounds or splits a UTF-8 scalar.
    InvalidSelection,
}

impl fmt::Display for UuidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UuidError::InvalidCount { requested, max } => {
                write!(
                    f,
                    "UUID count {requested} is outside the allowed range 1..={max}"
                )
            }
            UuidError::ReadOnly => {
                f.write_str("the document is read-only; UUIDs can only be copied")
            }
            UuidError::InvalidSelection => f.write_str("the selection is not valid"),
        }
    }
}

impl std::error::Error for UuidError {}

impl From<UuidError> for CommandError {
    fn from(error: UuidError) -> Self {
        match error {
            UuidError::InvalidSelection => CommandError::InvalidSelection,
            other => CommandError::Diagnostic(Diagnostic {
                line: 1,
                column: 1,
                message: other.to_string(),
            }),
        }
    }
}

/// Generated batch text and the optional revision-guarded edit for inserting it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UuidResult {
    source: Version,
    text: String,
    edit: Option<Edit>,
    copy_only: bool,
}

impl UuidResult {
    pub fn source(&self) -> Version {
        self.source
    }

    /// The formatted UUID batch. In copy-only mode this is what the caller
    /// places on the clipboard.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Alias for [`UuidResult::text`] used by clipboard callers.
    pub fn clipboard_text(&self) -> &str {
        &self.text
    }

    pub fn edit(&self) -> Option<&Edit> {
        self.edit.as_ref()
    }

    pub fn is_copy_only(&self) -> bool {
        self.copy_only
    }

    /// Check document identity and revision immediately before committing.
    /// Copy-only results always yield `Ok(None)` once the version matches.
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

/// Create one UUID v4 using the `uuid` crate's system randomness.
pub fn generate_uuid() -> Uuid {
    Uuid::new_v4()
}

/// Check that a UUID is version 4 and uses the RFC 4122 variant.
pub fn is_valid_v4(uuid: &Uuid) -> bool {
    uuid.get_version_num() == 4 && uuid.get_variant() == Variant::RFC4122
}

/// Generate and format one UUID v4.
pub fn generate(format: UuidFormat) -> String {
    format.format(&generate_uuid())
}

/// Generate one UUID v4 in the requested format (explicit alias).
pub fn generate_one(format: UuidFormat) -> String {
    generate(format)
}

/// Render one UUID in the requested format.
pub fn format_uuid(uuid: &Uuid, format: UuidFormat) -> String {
    format.format(uuid)
}

/// Validate the batch count used by every generation path.
pub fn validate_count(count: usize) -> Result<(), UuidError> {
    if (1..=MAX_BATCH_COUNT).contains(&count) {
        Ok(())
    } else {
        Err(UuidError::InvalidCount {
            requested: count,
            max: MAX_BATCH_COUNT,
        })
    }
}

/// Generate `count` UUID v4 values in the requested format.
pub fn generate_batch(count: usize, format: UuidFormat) -> Result<Vec<String>, UuidError> {
    validate_count(count)?;
    Ok((0..count)
        .map(|_| format.format(&generate_uuid()))
        .collect())
}

/// Generate one or more formatted UUID v4 values joined by `separator`.
pub fn generate_batch_text(
    count: usize,
    format: UuidFormat,
    separator: UuidSeparator,
) -> Result<String, UuidError> {
    let values = generate_batch(count, format)?;
    Ok(values.join(separator.as_str()))
}

/// Join already-generated values with an explicit separator.
pub fn join_batch(values: &[String], separator: UuidSeparator) -> String {
    values.join(separator.as_str())
}

/// Generate a batch and optionally wrap it in a single insertion edit.
pub fn run_snapshot(
    snapshot: &Snapshot<'_>,
    options: &UuidOptions,
) -> Result<UuidResult, UuidError> {
    validate_count(options.count)?;
    if options.read_only && !options.copy_only {
        return Err(UuidError::ReadOnly);
    }

    let text = generate_batch_text(options.count, options.format, options.separator)?;
    let edit = if options.copy_only {
        None
    } else {
        let range = target_range(snapshot)?;
        Some(Edit {
            range,
            replacement: text.clone(),
        })
    };

    Ok(UuidResult {
        source: snapshot.version,
        text,
        edit,
        copy_only: options.copy_only,
    })
}

/// Generate with default options, either inserting or copying.
pub fn run_with(
    snapshot: &Snapshot<'_>,
    count: usize,
    format: UuidFormat,
    copy_only: bool,
    read_only: bool,
) -> Result<UuidResult, UuidError> {
    let options = UuidOptions {
        count,
        format,
        copy_only,
        read_only,
        ..UuidOptions::default()
    };
    run_snapshot(snapshot, &options)
}

fn target_range(snapshot: &Snapshot<'_>) -> Result<Range<usize>, UuidError> {
    match &snapshot.selection {
        Some(range) => {
            if snapshot.text.get(range.clone()).is_none() {
                Err(UuidError::InvalidSelection)
            } else {
                Ok(range.clone())
            }
        }
        // No selection carries no cursor position in a snapshot: append at
        // the end without disturbing any existing bytes.
        None => Ok(snapshot.text.len()..snapshot.text.len()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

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

    fn apply_edit(text: &str, edit: &Edit) -> String {
        let mut output = text.to_owned();
        output.replace_range(edit.range.clone(), &edit.replacement);
        output
    }

    #[test]
    fn t076_generated_values_are_uuid_v4_rfc4122_and_unique() {
        let values = generate_batch(64, UuidFormat::Hyphenated).unwrap();
        assert_eq!(values.len(), 64);
        let mut seen = HashSet::new();
        for value in &values {
            let parsed = Uuid::parse_str(value).unwrap();
            assert_eq!(parsed.get_version_num(), 4, "not version 4: {value}");
            assert_eq!(
                parsed.get_variant(),
                Variant::RFC4122,
                "not RFC 4122 variant: {value}"
            );
            assert!(is_valid_v4(&parsed));
            assert!(
                seen.insert(value.clone()),
                "duplicate generated UUID: {value}"
            );
        }
        // Version nibble and variant bits literally agree in the rendered text.
        for (index, value) in values.iter().enumerate() {
            let bytes = value.as_bytes();
            assert_eq!(bytes[14], b'4', "value {index}: {value}");
            assert!(matches!(bytes[19], b'8' | b'9' | b'a' | b'b'), "{value}");
        }
    }

    #[test]
    fn t076_explicit_format_choices_and_batch_count() {
        let uuid = Uuid::parse_str("67e55044-10b1-426f-9247-bb680e5fe0c8").unwrap();
        let rendered = [
            (
                UuidFormat::Hyphenated,
                "67e55044-10b1-426f-9247-bb680e5fe0c8",
            ),
            (
                UuidFormat::HyphenatedUpper,
                "67E55044-10B1-426F-9247-BB680E5FE0C8",
            ),
            (UuidFormat::Simple, "67e5504410b1426f9247bb680e5fe0c8"),
            (UuidFormat::SimpleUpper, "67E5504410B1426F9247BB680E5FE0C8"),
            (UuidFormat::Braced, "{67e55044-10b1-426f-9247-bb680e5fe0c8}"),
            (
                UuidFormat::BracedUpper,
                "{67E55044-10B1-426F-9247-BB680E5FE0C8}",
            ),
            (
                UuidFormat::Urn,
                "urn:uuid:67e55044-10b1-426f-9247-bb680e5fe0c8",
            ),
            (
                UuidFormat::UrnUpper,
                "URN:UUID:67E55044-10B1-426F-9247-BB680E5FE0C8",
            ),
        ];
        assert_eq!(UuidFormat::ALL.len(), rendered.len());
        for ((format, expected), listed) in rendered.into_iter().zip(UuidFormat::ALL) {
            assert_eq!(format, listed);
            assert_eq!(format_uuid(&uuid, format), expected);
            assert_eq!(Uuid::parse_str(expected).unwrap(), uuid);
            assert!(!format.label().is_empty());
            let generated = generate(format);
            let parsed = Uuid::parse_str(&generated).unwrap();
            assert!(is_valid_v4(&parsed));
            assert_eq!(
                generate_batch(3, format).unwrap().len(),
                3,
                "{format:?} batch count"
            );
        }

        // Explicit separators join each requested value exactly once.
        for separator in UuidSeparator::ALL {
            let text = generate_batch_text(4, UuidFormat::Hyphenated, separator).unwrap();
            let parts: Vec<_> = text.split(separator.as_str()).collect();
            assert_eq!(parts.len(), 4, "{separator:?}");
            assert!(parts
                .iter()
                .all(|part| is_valid_v4(&Uuid::parse_str(part).unwrap())));
            assert!(!separator.label().is_empty());
        }
        let single = generate_batch_text(1, UuidFormat::Simple, UuidSeparator::Newline).unwrap();
        assert!(!single.contains('\n'));
    }

    #[test]
    fn t076_invalid_count_and_read_only_are_refused_without_edit() {
        let v = version();
        let text = "önce\r\nsonra";
        for count in [0, MAX_BATCH_COUNT + 1, usize::MAX] {
            assert_eq!(
                generate_batch(count, UuidFormat::Hyphenated),
                Err(UuidError::InvalidCount {
                    requested: count,
                    max: MAX_BATCH_COUNT
                })
            );
            let options = UuidOptions::new(count, UuidFormat::Hyphenated);
            assert!(matches!(
                run_snapshot(&snapshot(v, text, None), &options),
                Err(UuidError::InvalidCount { .. })
            ));
        }

        // Insert mode in a read-only document fails before proposing an edit.
        let options = UuidOptions::new(3, UuidFormat::Hyphenated).read_only(true);
        assert_eq!(
            run_snapshot(&snapshot(v, text, None), &options),
            Err(UuidError::ReadOnly)
        );
        assert!(UuidError::ReadOnly.to_string().contains("read-only"));
        assert!(!matches!(
            CommandError::from(UuidError::ReadOnly),
            CommandError::Diagnostic(ref diagnostic) if diagnostic.message.is_empty()
        ));
    }

    #[test]
    fn t076_insert_selection_is_one_batch_edit_and_one_undo_restores_it() {
        let v = version();
        let original = "Başlık\r\n{placeholder}\r\nSon 😀";
        let marker = "{placeholder}";
        let start = original.find(marker).unwrap();
        let range = start..start + marker.len();
        let options = UuidOptions::new(5, UuidFormat::Hyphenated);

        let result = run_snapshot(&snapshot(v, original, Some(range.clone())), &options).unwrap();
        assert!(!result.is_copy_only());
        let edit = result.clone().into_edit(v).unwrap().unwrap();
        assert_eq!(edit.range, range);
        let lines: Vec<_> = edit.replacement.split('\n').collect();
        assert_eq!(lines.len(), 5);
        for line in &lines {
            let uuid = Uuid::parse_str(line).unwrap();
            assert!(is_valid_v4(&uuid));
        }

        let edited = apply_edit(original, &edit);
        // Untouched bytes and the CRLF line endings around the edit survive.
        assert!(edited.starts_with("Başlık\r\n"));
        assert!(edited.ends_with("\r\nSon 😀"));
        assert_eq!(edited.matches("\r\n").count(), 2);
        assert_eq!(
            edited.len(),
            original.len() - marker.len() + edit.replacement.len()
        );

        // The batch is one contiguous edit: reverting that single edit (what
        // one native Undo does) restores the original document exactly.
        let prefix_len = start;
        let suffix_start = start + edit.replacement.len();
        let mut undone = edited.clone();
        undone.replace_range(prefix_len..suffix_start, marker);
        assert_eq!(undone, original);

        // Explicitly choosing another format and separator still yields one edit.
        let braced =
            UuidOptions::new(3, UuidFormat::BracedUpper).with_separator(UuidSeparator::CommaSpace);
        let result = run_snapshot(&snapshot(v, original, Some(range.clone())), &braced).unwrap();
        let edit = result.into_edit(v).unwrap().unwrap();
        assert_eq!(edit.range, range);
        let joined = apply_edit(original, &edit);
        let middle_start = start;
        let middle_end = joined.len() - (original.len() - range.end);
        let values: Vec<_> = joined[middle_start..middle_end].split(", ").collect();
        assert_eq!(values.len(), 3);
        for value in values {
            assert!(value.starts_with('{') && value.ends_with('}'));
            assert!(is_valid_v4(&Uuid::parse_str(value).unwrap()));
        }
    }

    #[test]
    fn t076_collapsed_and_absent_selection_insert_without_replacing_bytes() {
        let v = version();
        let text = "önce\r\nİstanbul 😀\r\nsonra";
        let marker = "İstanbul 😀";
        let start = text.find(marker).unwrap();
        let after_marker = start + marker.len();
        let options = UuidOptions::new(2, UuidFormat::Simple);

        // Collapsed cursor inserts at the exact UTF-8 byte boundary.
        let result = run_snapshot(
            &snapshot(v, text, Some(after_marker..after_marker)),
            &options,
        )
        .unwrap();
        let edit = result.into_edit(v).unwrap().unwrap();
        assert_eq!(edit.range, after_marker..after_marker);
        let inserted = apply_edit(text, &edit);
        let (before, after) = inserted.split_at(after_marker);
        assert_eq!(before, &text[..after_marker]);
        let (generated, suffix) = after.split_at(edit.replacement.len());
        assert_eq!(suffix, &text[after_marker..]);
        assert_eq!(generated.lines().count(), 2);
        assert!(generated
            .lines()
            .all(|line| { line.len() == 32 && line.chars().all(|c| c.is_ascii_hexdigit()) }));

        // Absent selection appends at the end and preserves the entire input.
        let result = run_snapshot(&snapshot(v, text, None), &options).unwrap();
        let edit = result.into_edit(v).unwrap().unwrap();
        assert_eq!(edit.range, text.len()..text.len());
        let appended = apply_edit(text, &edit);
        assert!(appended.starts_with(text));
        assert_eq!(&appended[text.len()..], edit.replacement);

        // Empty document also works.
        let result = run_snapshot(&snapshot(v, "", None), &options).unwrap();
        let edit = result.into_edit(v).unwrap().unwrap();
        assert_eq!(edit.range, 0..0);
        assert_eq!(edit.replacement.lines().count(), 2);

        // Invalid selections never produce an edit.
        for selection in [start + 1..start + 2, 0..text.len() + 1, after_marker..start] {
            assert_eq!(
                run_snapshot(&snapshot(v, text, Some(selection)), &options),
                Err(UuidError::InvalidSelection)
            );
        }
    }

    #[test]
    fn t076_copy_only_returns_text_without_changing_document_even_read_only() {
        let v = version();
        let text = "mevcut içerik\r\n";
        for read_only in [false, true] {
            let options = UuidOptions::new(4, UuidFormat::UrnUpper)
                .with_separator(UuidSeparator::Space)
                .copy_only()
                .read_only(read_only);
            let result = run_snapshot(&snapshot(v, text, Some(0..text.len())), &options).unwrap();
            assert!(result.is_copy_only());
            assert_eq!(result.edit(), None);
            assert_eq!(result.source(), v);
            assert_eq!(result.clipboard_text(), result.text());
            let values: Vec<_> = result.text().split(' ').collect();
            assert_eq!(values.len(), 4);
            for value in &values {
                assert!(value.starts_with("URN:UUID:"));
                assert!(is_valid_v4(&Uuid::parse_str(value).unwrap()));
            }
            assert_eq!(result.into_edit(v), Ok(None));
            // Copy-only tolerates an unknown selection and never proposes a range.
            let result =
                run_snapshot(&snapshot(v, text, Some(usize::MAX..usize::MAX)), &options).unwrap();
            assert!(result.edit().is_none());
        }
    }

    #[test]
    fn t076_stale_revision_and_wrong_document_are_rejected() {
        let v = version();
        let text = "x";
        let options = UuidOptions::new(1, UuidFormat::Hyphenated);
        let result = run_snapshot(&snapshot(v, text, None), &options).unwrap();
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
        assert!(result.into_edit(v).unwrap().is_some());

        // The convenience entry point uses the same snapshot path.
        let result = run_with(&snapshot(v, text, None), 2, UuidFormat::Simple, true, true).unwrap();
        assert!(result.edit().is_none());
        assert_eq!(result.text().lines().count(), 2);
        assert_eq!(
            run_with(&snapshot(v, text, None), 2, UuidFormat::Simple, false, true),
            Err(UuidError::ReadOnly)
        );
    }

    #[test]
    fn t076_option_builders_and_labels_are_explicit() {
        let default = UuidOptions::default();
        assert_eq!(default.count, 1);
        assert_eq!(default.format, UuidFormat::Hyphenated);
        assert_eq!(default.separator, UuidSeparator::Newline);
        assert!(!default.copy_only && !default.read_only);
        let options = UuidOptions::new(7, UuidFormat::Simple)
            .with_separator(UuidSeparator::Comma)
            .copy_only()
            .read_only(true);
        assert_eq!(options.count, 7);
        assert_eq!(options.format, UuidFormat::Simple);
        assert_eq!(options.separator, UuidSeparator::Comma);
        assert!(options.copy_only && options.read_only);
        assert!(UuidFormat::Simple.has_hyphens() == false);
        assert!(UuidFormat::Hyphenated.has_hyphens());
        assert!(UuidFormat::BracedUpper.is_uppercase());
        assert!(!UuidFormat::Urn.is_uppercase());
        assert_eq!(
            join_batch(&["a".into(), "b".into()], UuidSeparator::Comma),
            "a,b"
        );
    }
}
