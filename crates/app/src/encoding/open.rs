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

use rustpad_storage::codec::{check_editable_text, DecodedText, Encoding};
use rustpad_storage::files::{read_exact_bounded, BoundedRead, FileState};
use rustpad_storage::{
    Encoding as LegacyEncoding, FileFormat as LegacyFileFormat, FileStore, StorageError,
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
///
/// This is the single shared mapping used by both the synchronous open path
/// and the asynchronous open worker (`rustpad_storage::async_open`), so the
/// two can never disagree on a codec's legacy save format.
pub fn legacy_format_for(encoding: Encoding, text: &str) -> LegacyFileFormat {
    rustpad_storage::async_open::legacy_format_for(encoding, text)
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
        Ok(bytes) => decode_opened(path, encoding, bytes),
        Err(StorageError::Io(error)) if error.kind() == io::ErrorKind::Unsupported => {
            if let Some(encoding) = encoding {
                return Err(format!(
                    "explicit {} decoding requires a file store that can read exact bytes",
                    encoding.display_name()
                ));
            }
            let loaded = store.load(path).map_err(|error| error.to_string())?;
            check_editable_text(&loaded.text).map_err(|error| error.to_string())?;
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

/// A local editable open can race with a growing file after the UI selected
/// the mode. Refuse an oversized descriptor before decoding it.
pub(crate) fn open_document_bounded(
    path: &Path,
    encoding: Option<Encoding>,
    limit: u64,
) -> Result<OpenedDocument, String> {
    match read_exact_bounded(path, limit).map_err(|error| error.to_string())? {
        BoundedRead::Bytes(bytes) => decode_opened(path, encoding, bytes),
        BoundedRead::TooLarge(size) => Err(format!(
            "the file is {size} bytes, above the {limit}-byte large-file viewer limit"
        )),
    }
}

fn decode_opened(
    path: &Path,
    encoding: Option<Encoding>,
    bytes: Vec<u8>,
) -> Result<OpenedDocument, String> {
    let decoded = match encoding {
        Some(encoding) => DecodedText::decode_explicit(&bytes, encoding),
        None => DecodedText::from_bytes(&bytes),
    }
    .map_err(|error| error.to_string())?;
    check_editable_text(&decoded.text).map_err(|error| error.to_string())?;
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
