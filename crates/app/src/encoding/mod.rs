//! Encoding and end-of-line commands (T059).
//!
//! Four user commands act on one document:
//!
//! * **Reopen with encoding** re-reads the file from disk and decodes it with
//!   an explicitly chosen encoding. The buffer is reloaded outside the undo
//!   history (it is a fresh open), so any unsaved edits are discarded. That is
//!   only done after the user confirms when the document has unsaved data.
//! * **Convert for save** keeps the text and the undo history untouched and
//!   only changes the encoding used by the next save. The conversion is
//!   rejected up front, with every unrepresentable character reported, when
//!   the current text cannot be written in the target encoding.
//! * **BOM selection** switches between the BOM and BOM-less variant of a
//!   Unicode encoding. It is a convert-for-save to the counterpart encoding.
//! * **LF / CRLF** rewrites every line break in the buffer as one undoable
//!   edit. When the buffer holds unsaved edits the user confirms first.
//!
//! Every command is two-phase: `DocumentEncoding::request` validates and
//! prepares a `PendingChange` (or a `Confirmation` wrapping one) without
//! touching anything; `DocumentEncoding::apply` re-checks that neither the
//! buffer nor the file changed in between and then performs it. Cancelling a
//! confirmation simply drops the pending change. Errors never write, never
//! alter the buffer and never touch the undo history.
//!
//! The codec itself lives in `rustpad_storage::codec`; this module never
//! decodes or encodes with replacement characters.

use std::fmt;
use std::io;
use std::path::Path;

use rustpad_contracts::{CommandError, Edit, Version};
use rustpad_editor::EditorEngine;
pub use rustpad_storage::codec::{
    check_editable_text, CodecError, DecodedText, Encoding, LineEnding, LineEndingSummary,
};

use crate::ports::{StatusKind, StatusMessage};

/// Whether `encoding` is one that automatic BOM/UTF-8 detection can produce.
/// Auto-detected documents let watcher reloads re-detect a changed BOM instead
/// of forcing the previously recorded codec onto the new bytes.
pub fn is_auto_detected_encoding(encoding: Encoding) -> bool {
    matches!(
        encoding,
        Encoding::Utf8 | Encoding::Utf8Bom | Encoding::Utf16LeBom | Encoding::Utf16BeBom
    )
}

/// The codec to remember for a path in recent/closed/reopen/folder/search
/// history. Auto-detectable UTF-8/UTF-16 BOM codecs must be re-detected from
/// the current file on reopen (a BOM may have been added or removed while the
/// file was closed), so they are stored as `None`. Explicit single-byte codecs
/// and BOM-less UTF-16 are kept because auto-detection cannot reproduce them.
pub fn remembered_encoding(encoding: Encoding) -> Option<Encoding> {
    if is_auto_detected_encoding(encoding) {
        None
    } else {
        Some(encoding)
    }
}

mod open;
pub(crate) use open::open_document_bounded;
pub use open::{legacy_format_for, open_document, parse_encoding_label, OpenedDocument};

#[cfg(test)]
mod tests;

// ---------------------------------------------------------------------------
// Commands and action names
// ---------------------------------------------------------------------------

/// A user-visible encoding or end-of-line command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EncodingCommand {
    /// Re-read the file from disk, decoding it with this encoding.
    ReopenWith(Encoding),
    /// Keep the text, write it with this encoding on the next save.
    ConvertForSave(Encoding),
    /// Select (true) or remove (false) the byte-order mark for the next save.
    SetBom(bool),
    /// Rewrite every line break in the buffer. Only `Lf` and `CrLf` are
    /// offered as commands; `Cr` is accepted for completeness.
    SetLineEnding(LineEnding),
}

/// `win.<action>` names. Every action takes a string parameter.
pub const ACTION_REOPEN: &str = "reopen-with-encoding";
pub const ACTION_CONVERT: &str = "convert-encoding";
pub const ACTION_BOM: &str = "set-bom";
pub const ACTION_LINE_ENDING: &str = "set-line-ending";
pub const ACTION_OPEN_WITH_ENCODING: &str = "open-with-encoding";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuSection {
    ReopenWithEncoding,
    ConvertForSave,
    ByteOrderMark,
    LineEndings,
}

impl MenuSection {
    pub fn label(self) -> &'static str {
        match self {
            MenuSection::ReopenWithEncoding => "Reopen with Encoding",
            MenuSection::ConvertForSave => "Save with Encoding",
            MenuSection::ByteOrderMark => "Byte Order Mark",
            MenuSection::LineEndings => "Line Endings",
        }
    }
}

/// One menu item: `action` is registered as `win.<action>` with a string
/// parameter of `target`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuEntry {
    pub section: MenuSection,
    pub label: String,
    pub action: &'static str,
    pub target: String,
    pub command: EncodingCommand,
}

impl EncodingCommand {
    pub fn action(self) -> &'static str {
        match self {
            EncodingCommand::ReopenWith(_) => ACTION_REOPEN,
            EncodingCommand::ConvertForSave(_) => ACTION_CONVERT,
            EncodingCommand::SetBom(_) => ACTION_BOM,
            EncodingCommand::SetLineEnding(_) => ACTION_LINE_ENDING,
        }
    }

    /// The string parameter passed with `action()`.
    pub fn target(self) -> String {
        match self {
            EncodingCommand::ReopenWith(encoding) | EncodingCommand::ConvertForSave(encoding) => {
                encoding.label().to_owned()
            }
            EncodingCommand::SetBom(true) => "on".to_owned(),
            EncodingCommand::SetBom(false) => "off".to_owned(),
            EncodingCommand::SetLineEnding(ending) => ending.label().to_ascii_lowercase(),
        }
    }

    /// Parse an action name and its string parameter.
    pub fn parse(action: &str, target: &str) -> Option<Self> {
        match action {
            ACTION_REOPEN => Encoding::from_label(target).map(EncodingCommand::ReopenWith),
            ACTION_CONVERT => Encoding::from_label(target).map(EncodingCommand::ConvertForSave),
            ACTION_BOM => match target.trim().to_ascii_lowercase().as_str() {
                "on" | "true" | "yes" | "bom" => Some(EncodingCommand::SetBom(true)),
                "off" | "false" | "no" | "none" => Some(EncodingCommand::SetBom(false)),
                _ => None,
            },
            ACTION_LINE_ENDING => match LineEnding::from_label(target)? {
                LineEnding::Mixed => None,
                ending => Some(EncodingCommand::SetLineEnding(ending)),
            },
            _ => None,
        }
    }

    pub fn label(self) -> String {
        match self {
            EncodingCommand::ReopenWith(encoding) => {
                format!("Reopen as {}", encoding.display_name())
            }
            EncodingCommand::ConvertForSave(encoding) => {
                format!("Save as {}", encoding.display_name())
            }
            EncodingCommand::SetBom(true) => "Add Byte Order Mark".to_owned(),
            EncodingCommand::SetBom(false) => "Remove Byte Order Mark".to_owned(),
            EncodingCommand::SetLineEnding(ending) => {
                format!("Convert Line Endings to {}", ending.label())
            }
        }
    }

    /// Whether the command changes what a save writes or the buffer text.
    /// Mutating commands are refused for read-only documents.
    pub fn is_mutating(self) -> bool {
        !matches!(self, EncodingCommand::ReopenWith(_))
    }
}

/// Every menu entry, grouped by section, in menu order.
pub fn menu_entries() -> Vec<MenuEntry> {
    let mut entries = Vec::new();
    let mut push = |section, command: EncodingCommand, label: String| {
        entries.push(MenuEntry {
            section,
            label,
            action: command.action(),
            target: command.target(),
            command,
        })
    };
    for encoding in Encoding::ALL {
        push(
            MenuSection::ReopenWithEncoding,
            EncodingCommand::ReopenWith(encoding),
            encoding.display_name().to_owned(),
        );
    }
    for encoding in Encoding::ALL {
        push(
            MenuSection::ConvertForSave,
            EncodingCommand::ConvertForSave(encoding),
            encoding.display_name().to_owned(),
        );
    }
    push(
        MenuSection::ByteOrderMark,
        EncodingCommand::SetBom(true),
        "With BOM".to_owned(),
    );
    push(
        MenuSection::ByteOrderMark,
        EncodingCommand::SetBom(false),
        "Without BOM".to_owned(),
    );
    for ending in [LineEnding::Lf, LineEnding::CrLf] {
        push(
            MenuSection::LineEndings,
            EncodingCommand::SetLineEnding(ending),
            match ending {
                LineEnding::CrLf => "Windows (CRLF)".to_owned(),
                _ => "Unix (LF)".to_owned(),
            },
        );
    }
    entries
}

/// The BOM or BOM-less counterpart of a Unicode encoding. Single-byte
/// encodings have no BOM variant.
pub fn with_bom(encoding: Encoding, bom: bool) -> Option<Encoding> {
    use Encoding::*;
    let (plain, marked) = match encoding {
        Utf8 | Utf8Bom => (Utf8, Utf8Bom),
        Utf16Le | Utf16LeBom => (Utf16Le, Utf16LeBom),
        Utf16Be | Utf16BeBom => (Utf16Be, Utf16BeBom),
        Windows1254 | Windows1252 | Iso8859_9 | Iso8859_1 => return None,
    };
    Some(if bom { marked } else { plain })
}

// ---------------------------------------------------------------------------
// Disk access
// ---------------------------------------------------------------------------

/// Where "reopen" reads the file's current bytes. `None` means the document
/// has no file (untitled).
pub trait DiskSource {
    fn read_bytes(&self) -> Option<io::Result<Vec<u8>>>;
}

impl<P: AsRef<Path>> DiskSource for Option<P> {
    fn read_bytes(&self) -> Option<io::Result<Vec<u8>>> {
        self.as_ref().map(|path| std::fs::read(path.as_ref()))
    }
}

impl DiskSource for Path {
    fn read_bytes(&self) -> Option<io::Result<Vec<u8>>> {
        Some(std::fs::read(self))
    }
}

/// The document a command acts on.
pub struct Target<'a> {
    pub engine: &'a dyn EditorEngine,
    pub disk: &'a dyn DiskSource,
    /// The text differs from the last open or save.
    pub text_dirty: bool,
    pub read_only: bool,
}

// ---------------------------------------------------------------------------
// Errors and outcomes
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncodingCommandError {
    /// Decoding the file or encoding the text failed. Nothing changed.
    Codec(CodecError),
    /// Reopen needs a file; the document is untitled.
    NoFile,
    Io(String),
    ReadOnly,
    /// The encoding has no BOM variant (single-byte encodings).
    BomNotSupported(Encoding),
    /// The file starts with a BOM of `detected`, but the BOM-less `chosen`
    /// would keep it as a U+FEFF character that cannot be saved back.
    BomPresent {
        chosen: Encoding,
        detected: Encoding,
    },
    /// `Mixed` is not a conversion target.
    InvalidLineEnding(LineEnding),
    /// The buffer or the file changed between request and apply.
    Stale,
    Edit(CommandError),
}

impl fmt::Display for EncodingCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Codec(error) => write!(f, "{error}"),
            Self::NoFile => f.write_str("the document has no file to reopen"),
            Self::Io(error) => write!(f, "cannot read the file: {error}"),
            Self::ReadOnly => f.write_str("the document is read-only"),
            Self::BomNotSupported(encoding) => {
                write!(f, "{} has no byte order mark", encoding.display_name())
            }
            Self::BomPresent { chosen, detected } => write!(
                f,
                "the file starts with a {} byte order mark; choose {} instead of {}",
                detected.display_name(),
                detected.display_name(),
                chosen.display_name()
            ),
            Self::InvalidLineEnding(ending) => {
                write!(
                    f,
                    "{} is not a line-ending conversion target",
                    ending.label()
                )
            }
            Self::Stale => f.write_str("the document changed; the command was not applied"),
            Self::Edit(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for EncodingCommandError {}

impl From<CodecError> for EncodingCommandError {
    fn from(error: CodecError) -> Self {
        Self::Codec(error)
    }
}

/// What an applied (or cancelled) command did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Applied {
    /// The buffer was reloaded from disk outside the undo history. The
    /// caller marks the document clean.
    Reopened {
        encoding: Encoding,
        discarded_edits: bool,
    },
    /// Only the save encoding changed; text and undo history are untouched.
    /// The caller treats the document as modified until saved.
    ConvertedForSave { from: Encoding, to: Encoding },
    /// The line breaks were rewritten as exactly one undoable edit.
    LineEndingsConverted {
        to: LineEnding,
        breaks: usize,
        version: Version,
    },
    /// The command would not change anything.
    Unchanged,
    /// The user declined the confirmation; nothing changed.
    Cancelled,
}

impl Applied {
    pub fn status(&self) -> StatusMessage {
        let text = match self {
            Applied::Reopened {
                encoding,
                discarded_edits,
            } => {
                if *discarded_edits {
                    format!(
                        "Reopened as {}; unsaved changes discarded",
                        encoding.display_name()
                    )
                } else {
                    format!("Reopened as {}", encoding.display_name())
                }
            }
            Applied::ConvertedForSave { from, to } => format!(
                "Will save as {} (was {})",
                to.display_name(),
                from.display_name()
            ),
            Applied::LineEndingsConverted { to, breaks, .. } => {
                format!("Converted {breaks} line breaks to {}", to.label())
            }
            Applied::Unchanged => "Encoding and line endings unchanged".to_owned(),
            Applied::Cancelled => "Cancelled; nothing changed".to_owned(),
        };
        StatusMessage {
            kind: StatusKind::Info,
            text,
        }
    }
}

pub fn error_status(error: &EncodingCommandError) -> StatusMessage {
    StatusMessage {
        kind: StatusKind::Error,
        text: error.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Pending changes and confirmation
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingKind {
    Reopen {
        encoding: Encoding,
        bytes: Vec<u8>,
        text: String,
        discards_edits: bool,
    },
    Convert {
        to: Encoding,
    },
    LineEnding {
        to: LineEnding,
        edit: Edit,
        breaks: usize,
    },
}

/// A validated change, ready to apply against the version it was prepared
/// for. Dropping it changes nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingChange {
    command: EncodingCommand,
    version: Version,
    kind: PendingKind,
}

impl PendingChange {
    pub fn command(&self) -> EncodingCommand {
        self.command
    }
}

/// A change that affects unsaved data and needs the user's consent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confirmation {
    pub title: String,
    pub message: String,
    pub accept_label: &'static str,
    change: PendingChange,
}

impl Confirmation {
    pub fn command(&self) -> EncodingCommand {
        self.change.command
    }

    pub fn accept(self) -> PendingChange {
        self.change
    }

    /// Decline: the pending change is dropped and nothing is modified.
    pub fn cancel(self) -> Applied {
        Applied::Cancelled
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Ready(PendingChange),
    NeedsConfirmation(Confirmation),
    Unchanged,
}

// ---------------------------------------------------------------------------
// Per-document encoding state
// ---------------------------------------------------------------------------

/// The encoding state of one document, shared by all of its views.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DocumentEncoding {
    /// How the file's bytes were decoded (or last written).
    decoded_as: Encoding,
    /// The encoding the next save writes.
    save_encoding: Encoding,
}

/// What the status bar shows for the active document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodingStatus {
    pub encoding: Encoding,
    /// Set when the next save converts away from the file's encoding.
    pub converting_from: Option<Encoding>,
    pub line_ending: LineEnding,
}

impl EncodingStatus {
    pub fn encoding_text(&self) -> String {
        match self.converting_from {
            Some(from) => format!(
                "{} \u{2192} {} (on save)",
                from.display_name(),
                self.encoding.display_name()
            ),
            None => self.encoding.display_name().to_owned(),
        }
    }

    pub fn line_ending_text(&self) -> &'static str {
        self.line_ending.label()
    }

    pub fn tooltip(&self) -> String {
        format!(
            "Encoding: {}; byte order mark: {}; line endings: {}",
            self.encoding.display_name(),
            if self.encoding.has_bom() { "yes" } else { "no" },
            self.line_ending.label()
        )
    }
}

impl fmt::Display for EncodingStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} | {}", self.encoding_text(), self.line_ending_text())
    }
}

impl DocumentEncoding {
    /// State for a document decoded with `encoding`.
    pub fn new(encoding: Encoding) -> Self {
        Self {
            decoded_as: encoding,
            save_encoding: encoding,
        }
    }

    /// State for a document whose file bytes were decoded with `decoded_as`
    /// while the next save converts to `save_encoding` (an unsaved "Save
    /// with Encoding" conversion, for example restored from the journal).
    pub fn converting(decoded_as: Encoding, save_encoding: Encoding) -> Self {
        Self {
            decoded_as,
            save_encoding,
        }
    }

    /// Decode freshly read bytes (BOM detection, UTF-8 default).
    pub fn open(bytes: &[u8]) -> Result<(Self, String), EncodingCommandError> {
        let decoded = DecodedText::from_bytes(bytes)?;
        check_editable_text(&decoded.text)?;
        Ok((Self::new(decoded.format.encoding), decoded.text))
    }

    pub fn decoded_as(&self) -> Encoding {
        self.decoded_as
    }

    pub fn save_encoding(&self) -> Encoding {
        self.save_encoding
    }

    /// The next save writes a different encoding than the file has. The
    /// document counts as modified while this holds.
    pub fn format_dirty(&self) -> bool {
        self.decoded_as != self.save_encoding
    }

    pub fn status(&self, text: &str) -> EncodingStatus {
        EncodingStatus {
            encoding: self.save_encoding,
            converting_from: self.format_dirty().then_some(self.decoded_as),
            line_ending: LineEndingSummary::scan(text).style(),
        }
    }

    /// Bytes for a save. Fails with no output when the text cannot be
    /// written in the save encoding (for example a character typed after a
    /// conversion to Windows-1254). Unchanged text in an unchanged encoding
    /// yields the original bytes.
    pub fn encode_for_save(&self, text: &str) -> Result<Vec<u8>, EncodingCommandError> {
        Ok(self.save_encoding.encode_checked(text)?)
    }

    /// Call after the bytes from `encode_for_save` were written.
    pub fn mark_saved(&mut self) {
        self.decoded_as = self.save_encoding;
    }

    /// Validate `command` and prepare it without changing anything.
    pub fn request(
        &self,
        command: EncodingCommand,
        target: &Target<'_>,
    ) -> Result<Request, EncodingCommandError> {
        if target.read_only && command.is_mutating() {
            return Err(EncodingCommandError::ReadOnly);
        }
        let version = target.engine.version();
        let pending = |kind| PendingChange {
            command,
            version,
            kind,
        };
        match command {
            EncodingCommand::ReopenWith(encoding) => {
                let bytes = read_disk(target.disk)?;
                let text = decode_for_reopen(&bytes, encoding)?;
                let discards_edits = target.text_dirty || self.format_dirty();
                let change = pending(PendingKind::Reopen {
                    encoding,
                    bytes,
                    text,
                    discards_edits,
                });
                if discards_edits {
                    Ok(Request::NeedsConfirmation(Confirmation {
                        title: "Discard unsaved changes?".to_owned(),
                        message: format!(
                            "Reopening as {} reloads the file from disk. Unsaved \
                             changes are discarded and cannot be undone.",
                            encoding.display_name()
                        ),
                        accept_label: "Discard and Reopen",
                        change,
                    }))
                } else {
                    Ok(Request::Ready(change))
                }
            }
            EncodingCommand::ConvertForSave(to) => self.request_convert(command, to, target),
            EncodingCommand::SetBom(bom) => {
                let to = with_bom(self.save_encoding, bom)
                    .ok_or(EncodingCommandError::BomNotSupported(self.save_encoding))?;
                self.request_convert(command, to, target)
            }
            EncodingCommand::SetLineEnding(to) => {
                if to == LineEnding::Mixed {
                    return Err(EncodingCommandError::InvalidLineEnding(to));
                }
                let text = target.engine.text();
                let converted = to.convert(&text)?;
                if converted == text {
                    return Ok(Request::Unchanged);
                }
                let breaks = LineEndingSummary::scan(&text).total();
                let change = pending(PendingKind::LineEnding {
                    to,
                    edit: minimal_edit(&text, &converted),
                    breaks,
                });
                if target.text_dirty {
                    Ok(Request::NeedsConfirmation(Confirmation {
                        title: "Convert line endings?".to_owned(),
                        message: format!(
                            "All {breaks} line breaks, including those in unsaved \
                             changes, are rewritten as {}. Undo restores them.",
                            to.label()
                        ),
                        accept_label: "Convert",
                        change,
                    }))
                } else {
                    Ok(Request::Ready(change))
                }
            }
        }
    }

    fn request_convert(
        &self,
        command: EncodingCommand,
        to: Encoding,
        target: &Target<'_>,
    ) -> Result<Request, EncodingCommandError> {
        if to == self.save_encoding {
            return Ok(Request::Unchanged);
        }
        // Reject unrepresentable text now, reporting every character.
        to.encode_checked(&target.engine.text())?;
        Ok(Request::Ready(PendingChange {
            command,
            version: target.engine.version(),
            kind: PendingKind::Convert { to },
        }))
    }

    /// Apply a prepared change. Refuses with `Stale` when the buffer (or, for
    /// reopen, the file) changed after the request.
    pub fn apply(
        &mut self,
        change: PendingChange,
        target: &Target<'_>,
    ) -> Result<Applied, EncodingCommandError> {
        if target.read_only && change.command.is_mutating() {
            return Err(EncodingCommandError::ReadOnly);
        }
        if target.engine.version() != change.version {
            return Err(EncodingCommandError::Stale);
        }
        match change.kind {
            PendingKind::Reopen {
                encoding,
                bytes,
                text,
                discards_edits,
            } => {
                if read_disk(target.disk)? != bytes {
                    return Err(EncodingCommandError::Stale);
                }
                check_editable_text(&text)?;
                target.engine.load(&text);
                *self = Self::new(encoding);
                Ok(Applied::Reopened {
                    encoding,
                    discarded_edits: discards_edits,
                })
            }
            PendingKind::Convert { to } => {
                let from = self.save_encoding;
                self.save_encoding = to;
                Ok(Applied::ConvertedForSave { from, to })
            }
            PendingKind::LineEnding { to, edit, breaks } => {
                let version = target
                    .engine
                    .replace(change.version, &edit)
                    .map_err(EncodingCommandError::Edit)?;
                Ok(Applied::LineEndingsConverted {
                    to,
                    breaks,
                    version,
                })
            }
        }
    }

    /// Request and apply in one step, asking `confirm` when needed.
    pub fn run(
        &mut self,
        command: EncodingCommand,
        target: &Target<'_>,
        confirm: impl FnOnce(&Confirmation) -> bool,
    ) -> Result<Applied, EncodingCommandError> {
        match self.request(command, target)? {
            Request::Unchanged => Ok(Applied::Unchanged),
            Request::Ready(change) => self.apply(change, target),
            Request::NeedsConfirmation(confirmation) => {
                if confirm(&confirmation) {
                    self.apply(confirmation.accept(), target)
                } else {
                    Ok(confirmation.cancel())
                }
            }
        }
    }
}

fn read_disk(disk: &dyn DiskSource) -> Result<Vec<u8>, EncodingCommandError> {
    disk.read_bytes()
        .ok_or(EncodingCommandError::NoFile)?
        .map_err(|error| EncodingCommandError::Io(error.to_string()))
}

fn decode_for_reopen(bytes: &[u8], encoding: Encoding) -> Result<String, EncodingCommandError> {
    if !encoding.has_bom() {
        if let Some(detected) = Encoding::detect_bom(bytes) {
            if with_bom(encoding, true) == Some(detected) {
                return Err(EncodingCommandError::BomPresent {
                    chosen: encoding,
                    detected,
                });
            }
        }
    }
    let text = encoding.decode(bytes)?;
    check_editable_text(&text)?;
    Ok(text)
}

/// The smallest single edit turning `old` into `new`, on char boundaries.
pub(crate) fn minimal_edit(old: &str, new: &str) -> Edit {
    let (a, b) = (old.as_bytes(), new.as_bytes());
    let mut prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    while !(old.is_char_boundary(prefix) && new.is_char_boundary(prefix)) {
        prefix -= 1;
    }
    let max_suffix = (a.len() - prefix).min(b.len() - prefix);
    let mut suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take(max_suffix)
        .take_while(|(x, y)| x == y)
        .count();
    while !(old.is_char_boundary(a.len() - suffix) && new.is_char_boundary(b.len() - suffix)) {
        suffix -= 1;
    }
    Edit {
        range: prefix..a.len() - suffix,
        replacement: new[prefix..b.len() - suffix].to_owned(),
    }
}
