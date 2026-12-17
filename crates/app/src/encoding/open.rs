//! Codec-aware opening of files, including explicit decoding of unopened
//! single-byte or BOM-less documents.
//!
//! Auto-detection still only recognises a leading BOM (defaulting to UTF-8),
//! so no heuristic silently reinterprets a file. An explicit encoding chosen
//! through `Shell::open_path_with_encoding` or File > Encoding > Open with
//! Encoding decodes raw bytes with that codec instead. Clean tabs record the
//! decoded encoding in the workspace state so a later launch restores them
//! with the same codec.

use std::io;
use std::path::Path;

use rustpad_storage::codec::{DecodedText, Encoding};
use rustpad_storage::files::FileState;
use rustpad_storage::{
    Encoding as LegacyEncoding, FileFormat as LegacyFileFormat, FileStore,
    LineEnding as LegacyLineEnding, StorageError,
};

/// A file read for a tab: the legacy storage state (path, saved text, BOM
/// metadata), the decoded editor text, and the actual codec encoding.
#[derive(Clone, Debug)]
pub struct OpenedDocument {
    pub state: FileState,
    pub text: String,
    pub encoding: Encoding,
    /// The exact bytes `text` was decoded from, when the store exposes them.
    /// Callers must use these (not a second read) as the save, watcher and
    /// conflict baseline so an external write between two reads is never
    /// silently absorbed.
    pub bytes: Option<Vec<u8>>,
}

/// Parse a canonical codec label or a display name (as written by recovery
/// metadata and workspace snapshots).
pub fn parse_encoding_label(label: &str) -> Option<Encoding> {
    Encoding::from_label(label).or_else(|| {
        Encoding::ALL
            .into_iter()
            .find(|encoding| encoding.display_name().eq_ignore_ascii_case(label.trim()))
    })
}

/// The legacy storage format for `encoding` and `text`. Single-byte and
/// BOM-less UTF-16 encodings have no legacy equivalent; the tab's
/// `DocumentEncoding` remains authoritative and the legacy value falls back to
/// UTF-8 only for metadata compatibility.
pub fn legacy_format_for(encoding: Encoding, text: &str) -> LegacyFileFormat {
    let legacy = match encoding {
        Encoding::Utf8Bom => LegacyEncoding::Utf8Bom,
        Encoding::Utf16LeBom => LegacyEncoding::Utf16LeBom,
        Encoding::Utf16BeBom => LegacyEncoding::Utf16BeBom,
        Encoding::Utf8
        | Encoding::Utf16Le
        | Encoding::Utf16Be
        | Encoding::Windows1254
        | Encoding::Windows1252
        | Encoding::Iso8859_9
        | Encoding::Iso8859_1 => LegacyEncoding::Utf8,
    };
    LegacyFileFormat {
        encoding: legacy,
        line_ending: LegacyLineEnding::detect(text),
    }
}

fn encoding_from_legacy(encoding: LegacyEncoding) -> Encoding {
    match encoding {
        LegacyEncoding::Utf8 => Encoding::Utf8,
        LegacyEncoding::Utf8Bom => Encoding::Utf8Bom,
        LegacyEncoding::Utf16LeBom => Encoding::Utf16LeBom,
        LegacyEncoding::Utf16BeBom => Encoding::Utf16BeBom,
    }
}

/// Read `path` with codec-aware decoding.
///
/// `encoding = None` uses BOM/UTF-8 detection. `Some(encoding)` decodes with
/// exactly that codec. Stores that do not expose exact bytes can only be used
/// for auto-detection.
pub fn open_document(
    store: &dyn FileStore,
    path: &Path,
    encoding: Option<Encoding>,
) -> Result<OpenedDocument, String> {
    match store.load_bytes(path) {
        Ok(bytes) => {
            let decoded = match encoding {
                Some(encoding) => DecodedText::decode_explicit(&bytes, encoding),
                None => DecodedText::from_bytes(&bytes),
            }
            .map_err(|error| error.to_string())?;
            let format = legacy_format_for(decoded.format.encoding, &decoded.text);
            let mut state = FileState::untitled();
            state.adopt_saved(Some(path), &decoded.text, format);
            Ok(OpenedDocument {
                state,
                text: decoded.text,
                encoding: decoded.format.encoding,
                bytes: Some(bytes),
            })
        }
        Err(StorageError::Io(error)) if error.kind() == io::ErrorKind::Unsupported => {
            if let Some(encoding) = encoding {
                return Err(format!(
                    "explicit {} decoding requires a file store that can read exact bytes",
                    encoding.display_name()
                ));
            }
            let loaded = store.load(path).map_err(|error| error.to_string())?;
            let encoding = encoding_from_legacy(loaded.format.encoding);
            let mut state = FileState::untitled();
            state.adopt_saved(Some(path), &loaded.text, loaded.format);
            Ok(OpenedDocument {
                state,
                text: loaded.text,
                encoding,
                bytes: None,
            })
        }
        Err(error) => Err(error.to_string()),
    }
}
