//! Shared document and text-tool contracts, independent of GTK and storage.

use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

pub mod doubles;

/// Stable across saves and tab reordering. Never reuse an ID for another open document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DocumentId(pub u64);

impl DocumentId {
    /// Allocate a process-unique ID for a new tab or editor engine.
    pub fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        // Explicit compare-exchange loop: `fetch_update` is deprecated on new
        // toolchains and its replacement is missing on older ones.
        let mut current = NEXT.load(Ordering::Relaxed);
        loop {
            let next = current.checked_add(1).expect("document IDs exhausted");
            match NEXT.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(previous) => return Self(previous),
                Err(actual) => current = actual,
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Revision(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
    pub document: DocumentId,
    pub revision: Revision,
}

/// Half-open, zero-based UTF-8 byte offsets into a particular snapshot.
pub type Selection = Range<usize>;

/// Convert a GTK character offset, including the end iterator.
pub fn char_to_byte(text: &str, offset: usize) -> Option<usize> {
    text.char_indices()
        .map(|(byte, _)| byte)
        .chain(std::iter::once(text.len()))
        .nth(offset)
}

/// Reject offsets inside a multi-byte scalar or beyond the buffer.
pub fn byte_to_char(text: &str, offset: usize) -> Option<usize> {
    Some(text.get(..offset)?.chars().count())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub line: usize,
    pub column: usize,
    pub message: String,
}

impl Diagnostic {
    /// One-based scalar coordinates. CRLF counts as one line break.
    pub fn at(text: &str, byte: usize, message: impl Into<String>) -> Option<Self> {
        let mut line = 1;
        let mut column = 1;
        let mut after_cr = false;
        for ch in text.get(..byte)?.chars() {
            match ch {
                '\n' if after_cr => {}
                '\r' | '\n' => {
                    line += 1;
                    column = 1;
                }
                _ => column += 1,
            }
            after_cr = ch == '\r';
        }
        Some(Self {
            line,
            column,
            message: message.into(),
        })
    }

    /// Translate a diagnostic produced for `text[start..]` (a selection) into
    /// whole-document coordinates. Returns None when `start` is not a boundary.
    pub fn shifted(&self, text: &str, start: usize) -> Option<Self> {
        let origin = Self::at(text, start, "")?;
        Some(if self.line == 1 {
            Self {
                line: origin.line,
                column: origin.column + self.column - 1,
                message: self.message.clone(),
            }
        } else {
            Self {
                line: origin.line + self.line - 1,
                column: self.column,
                message: self.message.clone(),
            }
        })
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "line {}, column {}: {}",
            self.line, self.column, self.message
        )
    }
}

/// Languages with built-in editor support. Plain text is represented by `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Language {
    Json,
    Xml,
    Rust,
}

impl Language {
    pub const ALL: [Language; 3] = [Language::Json, Language::Xml, Language::Rust];

    /// The GtkSourceView language identifier.
    pub fn source_id(self) -> &'static str {
        match self {
            Language::Json => "json",
            Language::Xml => "xml",
            Language::Rust => "rust",
        }
    }

    pub fn from_source_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.source_id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            Language::Json => "JSON",
            Language::Xml => "XML",
            Language::Rust => "Rust",
        }
    }

    /// Only JSON and XML have formatting, minification and validation.
    pub fn has_tools(self) -> bool {
        matches!(self, Language::Json | Language::Xml)
    }
}

/// A tool is bound to the selected language by the caller.
/// Diagnostic coordinates are relative to the supplied input.
pub trait Formatter {
    fn pretty_print(&self, input: &str) -> Result<String, Diagnostic>;
    fn minify(&self, input: &str) -> Result<String, Diagnostic>;
    fn validate(&self, input: &str) -> Result<(), Diagnostic>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Command {
    PrettyPrint,
    Minify,
    Validate,
}

/// Static metadata used to register a command as a GTK action and shortcut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandDescriptor {
    pub command: Command,
    /// Action name without a group prefix, e.g. registered as `win.<name>`.
    pub action: &'static str,
    pub label: &'static str,
    /// GTK accelerator syntax.
    pub accelerator: &'static str,
}

impl Command {
    pub const ALL: [Command; 3] = [Command::PrettyPrint, Command::Minify, Command::Validate];

    pub fn descriptor(self) -> CommandDescriptor {
        let (action, label, accelerator) = match self {
            Command::PrettyPrint => ("pretty-print", "Format", "<Control><Alt>f"),
            Command::Minify => ("minify", "Minify", "<Control><Alt>m"),
            Command::Validate => ("validate", "Validate", "<Control><Alt>v"),
        };
        CommandDescriptor {
            command: self,
            action,
            label,
            accelerator,
        }
    }

    /// Validation never edits text.
    pub fn may_edit(self) -> bool {
        !matches!(self, Command::Validate)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandError {
    WrongDocument,
    StaleRevision,
    InvalidSelection,
    /// No formatter is registered for the selected language (or none is selected).
    UnsupportedLanguage,
    Diagnostic(Diagnostic),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommandError::WrongDocument => f.write_str("the result belongs to another document"),
            CommandError::StaleRevision => {
                f.write_str("the document changed while the command was running")
            }
            CommandError::InvalidSelection => f.write_str("the selection is not valid"),
            CommandError::UnsupportedLanguage => {
                f.write_str("select JSON or XML to use this command")
            }
            CommandError::Diagnostic(diagnostic) => fmt::Display::fmt(diagnostic, f),
        }
    }
}

impl std::error::Error for CommandError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub range: Selection,
    pub replacement: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandResult {
    source: Version,
    edit: Option<Edit>,
}

impl CommandResult {
    /// Check against the live document immediately before committing one undo action.
    /// None means leave the text, revision and undo history untouched.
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

#[derive(Clone, Debug)]
pub struct Snapshot<'a> {
    pub version: Version,
    pub text: &'a str,
    pub selection: Option<Selection>,
}

impl Snapshot<'_> {
    /// An absent selection or a valid collapsed cursor targets the full document.
    pub fn run(
        &self,
        command: Command,
        formatter: &dyn Formatter,
    ) -> Result<CommandResult, CommandError> {
        let range = match &self.selection {
            Some(range) if self.text.get(range.clone()).is_none() => {
                return Err(CommandError::InvalidSelection);
            }
            Some(range) if !range.is_empty() => range.clone(),
            _ => 0..self.text.len(),
        };
        let input = &self.text[range.clone()];
        let output = match command {
            Command::PrettyPrint => formatter.pretty_print(input).map(Some),
            Command::Minify => formatter.minify(input).map(Some),
            Command::Validate => formatter.validate(input).map(|()| None),
        }
        .map_err(CommandError::Diagnostic)?;
        Ok(CommandResult {
            source: self.version,
            edit: output
                .filter(|replacement| replacement != input)
                .map(|replacement| Edit { range, replacement }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockFormatter;

    impl Formatter for MockFormatter {
        fn pretty_print(&self, input: &str) -> Result<String, Diagnostic> {
            Ok(input.to_uppercase())
        }

        fn minify(&self, input: &str) -> Result<String, Diagnostic> {
            Ok(input.trim().to_owned())
        }

        fn validate(&self, input: &str) -> Result<(), Diagnostic> {
            match input.find('!') {
                Some(byte) => Err(Diagnostic::at(input, byte, "unexpected !").unwrap()),
                None => Ok(()),
            }
        }
    }

    fn snapshot() -> Snapshot<'static> {
        Snapshot {
            version: Version {
                document: DocumentId(7),
                revision: Revision(3),
            },
            text: "🌊é!",
            selection: Some(4..6),
        }
    }

    #[test]
    fn t001_utf8_offsets_and_diagnostics() {
        let text = "🌊é\r\n中e\u{301}";
        for (index, byte) in [0, 4, 6, 7, 8, 11, 12, 14].into_iter().enumerate() {
            assert_eq!(char_to_byte(text, index), Some(byte));
            assert_eq!(byte_to_char(text, byte), Some(index));
        }
        assert_eq!(char_to_byte(text, 8), None);
        assert_eq!(byte_to_char(text, 5), None);
        let location = Diagnostic::at(text, text.len(), "end").unwrap();
        assert_eq!((location.line, location.column), (2, 4));
        let mut doc = snapshot();
        doc.selection = Some(4..5);
        assert_eq!(
            doc.run(Command::PrettyPrint, &MockFormatter),
            Err(CommandError::InvalidSelection)
        );
    }

    #[test]
    fn t001_revision_and_identity_guard_selected_edit() {
        let doc = snapshot();
        let result = doc.run(Command::PrettyPrint, &MockFormatter).unwrap();
        let mut current = doc.version;
        current.revision = Revision(4);
        assert_eq!(
            result.clone().into_edit(current),
            Err(CommandError::StaleRevision)
        );
        current = doc.version;
        current.document = DocumentId(8);
        assert_eq!(
            result.clone().into_edit(current),
            Err(CommandError::WrongDocument)
        );
        let edit = result.into_edit(doc.version).unwrap().unwrap();
        let mut text = doc.text.to_owned();
        text.replace_range(edit.range, &edit.replacement);
        assert_eq!(text, "🌊É!");
    }

    #[test]
    fn t001_validation_and_identical_output_produce_no_edit() {
        let mut doc = snapshot();
        for command in [Command::Validate, Command::Minify] {
            let result = doc.run(command, &MockFormatter).unwrap();
            assert_eq!(result.into_edit(doc.version), Ok(None));
        }
        doc.selection = Some(4..4);
        assert_eq!(
            doc.run(Command::Validate, &MockFormatter),
            Err(CommandError::Diagnostic(Diagnostic {
                line: 1,
                column: 3,
                message: "unexpected !".into(),
            }))
        );
    }

    #[test]
    fn t007_selection_diagnostic_maps_to_document_coordinates() {
        // fixtures/core/index.json: invalid_fragment selection 8..22 fails at 2,12.
        let text = "önce\n  {\"İ😀\": 1,}\nsonra";
        let relative = Diagnostic {
            line: 1,
            column: 10,
            message: "key".into(),
        };
        let shifted = relative.shifted(text, 8).unwrap();
        assert_eq!((shifted.line, shifted.column), (2, 12));
        let later_line = Diagnostic {
            line: 2,
            column: 4,
            message: "x".into(),
        };
        assert_eq!(later_line.shifted(text, 8).unwrap().line, 3);
        assert_eq!(later_line.shifted(text, 8).unwrap().column, 4);
        assert_eq!(relative.shifted(text, 0), Some(relative.clone()));
        assert_eq!(relative.shifted(text, 1), None);
        assert_eq!(shifted.to_string(), "line 2, column 12: key");
    }

    #[test]
    fn t007_command_descriptors_and_languages_are_unique() {
        let descriptors = Command::ALL.map(Command::descriptor);
        for (i, a) in descriptors.iter().enumerate() {
            assert_eq!(Command::ALL[i], a.command);
            assert!(a.accelerator.starts_with("<Control><Alt>"));
            for b in &descriptors[i + 1..] {
                assert_ne!(a.action, b.action);
                assert_ne!(a.accelerator, b.accelerator);
            }
        }
        assert!(!Command::Validate.may_edit());
        assert!(Command::Minify.may_edit());
        for language in Language::ALL {
            assert_eq!(
                Language::from_source_id(language.source_id()),
                Some(language)
            );
        }
        assert_eq!(Language::from_source_id("c"), None);
        assert!(Language::Json.has_tools() && !Language::Rust.has_tools());
        assert_ne!(DocumentId::fresh(), DocumentId::fresh());
    }

    #[test]
    fn t007_scripted_double_records_requests_and_rejects_marker() {
        let double = doubles::ScriptedFormatter::rejecting('#');
        let mut doc = snapshot();
        doc.selection = None;
        let result = doc.run(Command::PrettyPrint, &double).unwrap();
        let edit = result.into_edit(doc.version).unwrap().unwrap();
        assert_eq!(edit.replacement, "🌊É!");
        doc.text = "a\n b #";
        assert_eq!(
            doc.run(Command::Validate, &double),
            Err(CommandError::Diagnostic(Diagnostic {
                line: 2,
                column: 4,
                message: "scripted rejection".into(),
            }))
        );
        assert_eq!(
            double.calls(),
            vec![
                (Command::PrettyPrint, "🌊é!".to_owned()),
                (Command::Validate, "a\n b #".to_owned()),
            ]
        );
    }
}
