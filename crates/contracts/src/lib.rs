//! Shared document and text-tool contracts, independent of GTK and storage.

use std::ops::Range;

/// Stable across saves and tab reordering. Never reuse an ID for another open document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DocumentId(pub u64);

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
}

/// A tool is bound to the selected language by the caller.
/// Diagnostic coordinates are relative to the supplied input.
pub trait Formatter {
    fn pretty_print(&self, input: &str) -> Result<String, Diagnostic>;
    fn minify(&self, input: &str) -> Result<String, Diagnostic>;
    fn validate(&self, input: &str) -> Result<(), Diagnostic>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    PrettyPrint,
    Minify,
    Validate,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandError {
    WrongDocument,
    StaleRevision,
    InvalidSelection,
    Diagnostic(Diagnostic),
}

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
}
