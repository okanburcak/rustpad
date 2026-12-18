//! Checksum calculation (T075).
//!
//! Computes SHA-256 and CRC-32 (IEEE 802.3 / ISO 3309) for either selected
//! UTF-8 editor text or raw file bytes. The two input modes are kept explicit
//! on every result so a UI can label them clearly:
//!
//! * [`ChecksumInputMode::EditorText`] hashes the exact UTF-8 bytes of the
//!   selected snapshot range (or the whole document when the selection is
//!   absent or collapsed). Line endings are never normalized; a `\r\n` sample
//!   hashes both the `\r` and the `\n` bytes.
//! * [`ChecksumInputMode::RawFileBytes`] hashes bytes exactly as supplied,
//!   including binary or non-UTF-8 file contents.
//!
//! Checksum calculation is entirely read-only. Nothing here returns an edit,
//! and producing or copying a digest never modifies a document, its revision,
//! selection or undo history. Display and copy helpers build plain strings in
//! memory; they do not write files or log anything.

use std::fmt;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;
use std::path::Path;

use rustpad_contracts::{CommandError, Snapshot};
use rustpad_search::walk::open_candidate_file;
use sha2::{Digest, Sha256};

/// Streaming read size used by the file/reader helpers.
pub const READ_BUFFER_BYTES: usize = 64 * 1024;

/// Supported checksum algorithms. SHA-256 is the required cryptographic
/// digest; CRC-32 is the additional fast checksum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChecksumAlgorithm {
    Sha256,
    Crc32,
}

impl ChecksumAlgorithm {
    pub const ALL: [ChecksumAlgorithm; 2] = [ChecksumAlgorithm::Sha256, ChecksumAlgorithm::Crc32];

    /// Compatibility aliases for callers using all-caps algorithm names.
    #[allow(non_upper_case_globals)]
    pub const SHA256: Self = Self::Sha256;
    #[allow(non_upper_case_globals)]
    pub const CRC32: Self = Self::Crc32;

    /// Human-readable algorithm name shown next to the digest.
    pub fn label(self) -> &'static str {
        match self {
            Self::Sha256 => "SHA-256",
            Self::Crc32 => "CRC-32",
        }
    }

    /// Stable lower-case identifier for actions and preferences.
    pub fn id(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Crc32 => "crc32",
        }
    }

    /// Hex digest length in characters.
    pub fn hex_len(self) -> usize {
        match self {
            Self::Sha256 => 64,
            Self::Crc32 => 8,
        }
    }

    /// Hash arbitrary bytes and return a lower-case hexadecimal digest.
    pub fn digest_hex(self, bytes: &[u8]) -> String {
        match self {
            Self::Sha256 => sha256_hex(bytes),
            Self::Crc32 => crc32_hex(bytes),
        }
    }
}

/// Alias for callers referring to the checksum algorithm simply as `Algorithm`.
pub type Algorithm = ChecksumAlgorithm;

/// Where the bytes being hashed came from.
///
/// This is metadata only: the same bytes always produce the same digest, but
/// the mode label lets a UI state whether the digest is for editor text or for
/// raw file contents (which may be binary).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChecksumInputMode {
    EditorText,
    RawFileBytes,
}

impl ChecksumInputMode {
    pub const ALL: [ChecksumInputMode; 2] = [
        ChecksumInputMode::EditorText,
        ChecksumInputMode::RawFileBytes,
    ];

    /// Clear label shown in results and copied summaries.
    pub fn label(self) -> &'static str {
        match self {
            Self::EditorText => "Editor text (UTF-8 bytes)",
            Self::RawFileBytes => "Raw file bytes",
        }
    }

    pub fn is_editor_text(self) -> bool {
        matches!(self, Self::EditorText)
    }

    pub fn is_raw_file_bytes(self) -> bool {
        matches!(self, Self::RawFileBytes)
    }
}

/// Alias matching the shorter tool-facing name.
pub type InputMode = ChecksumInputMode;

/// Which portion of the input a checksum covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChecksumScope {
    /// The complete supplied text or editor document.
    WholeInput,
    /// A non-empty UTF-8 byte range in the document (always on char boundaries).
    Selection(Range<usize>),
    /// Raw bytes, typically read from a file.
    RawBytes,
}

/// One algorithm's digest for one input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChecksumDigest {
    pub algorithm: ChecksumAlgorithm,
    pub input_mode: ChecksumInputMode,
    pub byte_len: usize,
    /// Lower-case hexadecimal digest, canonical for the algorithm.
    pub hex: String,
}

impl ChecksumDigest {
    pub fn label(&self) -> &'static str {
        self.algorithm.label()
    }

    /// Alias for the hexadecimal digest value.
    pub fn value(&self) -> &str {
        &self.hex
    }

    /// Alias for the hexadecimal digest value.
    pub fn digest(&self) -> &str {
        &self.hex
    }

    /// Single display line, e.g. `SHA-256: ba78...`.
    pub fn render(&self) -> String {
        format!("{}: {}", self.label(), self.hex)
    }

    /// Text suitable for placing on the clipboard for this one digest.
    /// Returns only the hexadecimal digest, without labels or comments.
    pub fn copy_text(&self) -> &str {
        &self.hex
    }
}

/// All supported checksums for one input, together with its mode and scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChecksumReport {
    pub input_mode: ChecksumInputMode,
    pub scope: ChecksumScope,
    pub byte_len: usize,
    /// SHA-256 followed by CRC-32 (the order of [`ChecksumAlgorithm::ALL`]).
    pub digests: Vec<ChecksumDigest>,
}

impl ChecksumReport {
    /// Look up one algorithm's digest.
    pub fn digest(&self, algorithm: ChecksumAlgorithm) -> Option<&ChecksumDigest> {
        self.digests
            .iter()
            .find(|digest| digest.algorithm == algorithm)
    }

    /// SHA-256 hexadecimal digest, if present.
    pub fn sha256(&self) -> Option<&str> {
        self.digest(ChecksumAlgorithm::Sha256)
            .map(ChecksumDigest::value)
    }

    /// CRC-32 hexadecimal digest, if present.
    pub fn crc32(&self) -> Option<&str> {
        self.digest(ChecksumAlgorithm::Crc32)
            .map(ChecksumDigest::value)
    }

    /// Clear label for the input mode.
    pub fn mode_label(&self) -> &'static str {
        self.input_mode.label()
    }

    /// Clear label for the covered scope.
    pub fn scope_label(&self) -> String {
        match &self.scope {
            ChecksumScope::WholeInput => "whole input".to_owned(),
            ChecksumScope::Selection(range) => {
                format!("selection bytes {}..{}", range.start, range.end)
            }
            ChecksumScope::RawBytes => "raw bytes".to_owned(),
        }
    }

    /// Input line used above the digests in display and copied text.
    pub fn input_label(&self) -> String {
        match &self.scope {
            ChecksumScope::WholeInput => format!(
                "{} - whole input ({} bytes)",
                self.input_mode.label(),
                self.byte_len
            ),
            ChecksumScope::Selection(range) => format!(
                "{} - selection {}..{} ({} bytes)",
                self.input_mode.label(),
                range.start,
                range.end,
                self.byte_len
            ),
            ChecksumScope::RawBytes => {
                format!("{} ({} bytes)", self.input_mode.label(), self.byte_len)
            }
        }
    }

    /// Human-readable report including the input mode label and every digest.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "Input: {}", self.input_label());
        for digest in &self.digests {
            let _ = writeln!(out, "{}", digest.render());
        }
        out
    }

    /// Alias for [`ChecksumReport::render`].
    pub fn display_text(&self) -> String {
        self.render()
    }

    /// Plain text suitable for the clipboard: input mode label plus digests.
    pub fn copy_text(&self) -> String {
        self.render()
    }

    /// Copy just one algorithm's hexadecimal digest.
    pub fn copy_digest(&self, algorithm: ChecksumAlgorithm) -> Option<&str> {
        self.digest(algorithm).map(ChecksumDigest::copy_text)
    }
}

/// Failure to produce a snapshot checksum. Checksumming itself cannot fail;
/// only an invalid selection is rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChecksumError {
    InvalidSelection,
}

impl fmt::Display for ChecksumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChecksumError::InvalidSelection => f.write_str("the selection is not valid"),
        }
    }
}

impl std::error::Error for ChecksumError {}

impl From<ChecksumError> for CommandError {
    fn from(error: ChecksumError) -> Self {
        match error {
            ChecksumError::InvalidSelection => CommandError::InvalidSelection,
        }
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// SHA-256 of arbitrary bytes, lower-case hexadecimal.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_bytes(&digest)
}

/// CRC-32 (IEEE) of arbitrary bytes, lower-case eight-digit hexadecimal.
pub fn crc32_hex(bytes: &[u8]) -> String {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(bytes);
    format!("{:08x}", hasher.finalize())
}

/// Alias for [`sha256_hex`] accepting editor text.
pub fn sha256_text(text: &str) -> String {
    sha256_hex(text.as_bytes())
}

/// Alias for [`crc32_hex`] accepting editor text.
pub fn crc32_text(text: &str) -> String {
    crc32_hex(text.as_bytes())
}

/// Compute one checksum for arbitrary bytes with an explicit input mode.
pub fn compute_bytes(
    bytes: &[u8],
    algorithm: ChecksumAlgorithm,
    mode: ChecksumInputMode,
) -> ChecksumDigest {
    ChecksumDigest {
        algorithm,
        input_mode: mode,
        byte_len: bytes.len(),
        hex: algorithm.digest_hex(bytes),
    }
}

/// Compute one checksum for editor text (its exact UTF-8 bytes, including any
/// CR/LF characters).
pub fn compute_text(text: &str, algorithm: ChecksumAlgorithm) -> ChecksumDigest {
    compute_bytes(text.as_bytes(), algorithm, ChecksumInputMode::EditorText)
}

/// Compute one checksum for raw file bytes.
pub fn compute_raw_bytes(bytes: &[u8], algorithm: ChecksumAlgorithm) -> ChecksumDigest {
    compute_bytes(bytes, algorithm, ChecksumInputMode::RawFileBytes)
}

/// Convenience alias for [`compute_text`].
pub fn checksum_text(text: &str, algorithm: ChecksumAlgorithm) -> ChecksumDigest {
    compute_text(text, algorithm)
}

/// Convenience alias for [`compute_raw_bytes`].
pub fn checksum_raw_bytes(bytes: &[u8], algorithm: ChecksumAlgorithm) -> ChecksumDigest {
    compute_raw_bytes(bytes, algorithm)
}

/// Compute both SHA-256 and CRC-32 for editor text.
pub fn compute_all_text(text: &str) -> ChecksumReport {
    report_from_bytes(
        text.as_bytes(),
        ChecksumInputMode::EditorText,
        ChecksumScope::WholeInput,
    )
}

/// Compute both SHA-256 and CRC-32 for raw file bytes.
pub fn compute_all_raw_bytes(bytes: &[u8]) -> ChecksumReport {
    report_from_bytes(
        bytes,
        ChecksumInputMode::RawFileBytes,
        ChecksumScope::RawBytes,
    )
}

/// Convenience alias for [`compute_all_raw_bytes`].
pub fn report_raw_bytes(bytes: &[u8]) -> ChecksumReport {
    compute_all_raw_bytes(bytes)
}

fn report_from_bytes(
    bytes: &[u8],
    input_mode: ChecksumInputMode,
    scope: ChecksumScope,
) -> ChecksumReport {
    let digests = ChecksumAlgorithm::ALL
        .into_iter()
        .map(|algorithm| compute_bytes(bytes, algorithm, input_mode))
        .collect();
    ChecksumReport {
        input_mode,
        scope,
        byte_len: bytes.len(),
        digests,
    }
}

fn snapshot_range(snapshot: &Snapshot<'_>) -> Result<(Range<usize>, bool), ChecksumError> {
    match &snapshot.selection {
        Some(range) if snapshot.text.get(range.clone()).is_none() => {
            Err(ChecksumError::InvalidSelection)
        }
        Some(range) if !range.is_empty() => Ok((range.clone(), true)),
        _ => Ok((0..snapshot.text.len(), false)),
    }
}

/// Compute one checksum for the selected UTF-8 snapshot text, or for the
/// whole document when there is no non-empty selection. Never returns or
/// produces an edit.
pub fn compute_snapshot(
    snapshot: &Snapshot<'_>,
    algorithm: ChecksumAlgorithm,
) -> Result<ChecksumDigest, ChecksumError> {
    let (range, _selected) = snapshot_range(snapshot)?;
    let input = &snapshot.text[range];
    Ok(compute_text(input, algorithm))
}

/// Compute SHA-256 and CRC-32 for the selected snapshot text, or for the whole
/// document when there is no non-empty selection. Never produces an edit.
pub fn report_snapshot(snapshot: &Snapshot<'_>) -> Result<ChecksumReport, ChecksumError> {
    let (range, selected) = snapshot_range(snapshot)?;
    let input = &snapshot.text[range.clone()];
    let scope = if selected {
        ChecksumScope::Selection(range)
    } else {
        ChecksumScope::WholeInput
    };
    Ok(report_from_bytes(
        input.as_bytes(),
        ChecksumInputMode::EditorText,
        scope,
    ))
}

/// Convenience alias for [`compute_snapshot`].
pub fn checksum_snapshot(
    snapshot: &Snapshot<'_>,
    algorithm: ChecksumAlgorithm,
) -> Result<ChecksumDigest, ChecksumError> {
    compute_snapshot(snapshot, algorithm)
}

/// Convenience alias for [`report_snapshot`].
pub fn checksum_report_snapshot(snapshot: &Snapshot<'_>) -> Result<ChecksumReport, ChecksumError> {
    report_snapshot(snapshot)
}

/// Stream one checksum from a reader, bounding memory to [`READ_BUFFER_BYTES`].
pub fn compute_reader<R: Read>(
    mut reader: R,
    algorithm: ChecksumAlgorithm,
    mode: ChecksumInputMode,
) -> io::Result<ChecksumDigest> {
    let mut buffer = [0u8; READ_BUFFER_BYTES];
    let mut byte_len = 0usize;
    let hex = match algorithm {
        ChecksumAlgorithm::Sha256 => {
            let mut hasher = Sha256::new();
            loop {
                let read = reader.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                byte_len += read;
                hasher.update(&buffer[..read]);
            }
            hex_bytes(&hasher.finalize())
        }
        ChecksumAlgorithm::Crc32 => {
            let mut hasher = crc32fast::Hasher::new();
            loop {
                let read = reader.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                byte_len += read;
                hasher.update(&buffer[..read]);
            }
            format!("{:08x}", hasher.finalize())
        }
    };
    Ok(ChecksumDigest {
        algorithm,
        input_mode: mode,
        byte_len,
        hex,
    })
}

/// Stream both digests for raw file bytes from a reader, bounding memory to
/// [`READ_BUFFER_BYTES`].
pub fn report_raw_reader<R: Read>(mut reader: R) -> io::Result<ChecksumReport> {
    let mut buffer = [0u8; READ_BUFFER_BYTES];
    let mut sha256 = Sha256::new();
    let mut crc32 = crc32fast::Hasher::new();
    let mut byte_len = 0usize;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        byte_len += read;
        sha256.update(&buffer[..read]);
        crc32.update(&buffer[..read]);
    }
    let sha_hex = hex_bytes(&sha256.finalize());
    let crc_hex = format!("{:08x}", crc32.finalize());
    let make = |algorithm, hex: String| ChecksumDigest {
        algorithm,
        input_mode: ChecksumInputMode::RawFileBytes,
        byte_len,
        hex,
    };
    Ok(ChecksumReport {
        input_mode: ChecksumInputMode::RawFileBytes,
        scope: ChecksumScope::RawBytes,
        byte_len,
        digests: vec![
            make(ChecksumAlgorithm::Sha256, sha_hex),
            make(ChecksumAlgorithm::Crc32, crc_hex),
        ],
    })
}

fn open_regular_file(path: &Path) -> io::Result<File> {
    let file = open_candidate_file(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// Compute one checksum for a file's raw bytes without loading the whole file
/// into memory.
pub fn checksum_file(
    path: impl AsRef<Path>,
    algorithm: ChecksumAlgorithm,
) -> io::Result<ChecksumDigest> {
    let file = open_regular_file(path.as_ref())?;
    compute_reader(file, algorithm, ChecksumInputMode::RawFileBytes)
}

/// Compute SHA-256 and CRC-32 for a file's raw bytes without loading the whole
/// file into memory.
pub fn report_file(path: impl AsRef<Path>) -> io::Result<ChecksumReport> {
    let file = open_regular_file(path.as_ref())?;
    report_raw_reader(file)
}

/// Stream both raw-file digests in bounded chunks while observing
/// cancellation and reporting byte progress. Returns `Ok(None)` when
/// `cancelled` becomes true; the caller can then finish without a result.
pub fn report_file_cancellable<F, C>(
    path: impl AsRef<Path>,
    mut on_progress: F,
    cancelled: C,
) -> io::Result<Option<ChecksumReport>>
where
    F: FnMut(u64, Option<u64>),
    C: Fn() -> bool,
{
    if cancelled() {
        return Ok(None);
    }
    let mut file = open_regular_file(path.as_ref())?;
    let total = file.metadata().ok().map(|meta| meta.len());
    let mut buffer = [0u8; READ_BUFFER_BYTES];
    let mut sha256 = Sha256::new();
    let mut crc32 = crc32fast::Hasher::new();
    let mut byte_len = 0usize;
    let mut last_reported = 0u64;
    on_progress(0, total);
    loop {
        if cancelled() {
            return Ok(None);
        }
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        byte_len += read;
        sha256.update(&buffer[..read]);
        crc32.update(&buffer[..read]);
        let done = byte_len as u64;
        if done.saturating_sub(last_reported) >= 1024 * 1024 {
            last_reported = done;
            on_progress(done, total);
        }
    }
    if cancelled() {
        return Ok(None);
    }
    let done = byte_len as u64;
    on_progress(done, total);
    let sha_hex = hex_bytes(&sha256.finalize());
    let crc_hex = format!("{:08x}", crc32.finalize());
    let make = |algorithm, hex: String| ChecksumDigest {
        algorithm,
        input_mode: ChecksumInputMode::RawFileBytes,
        byte_len,
        hex,
    };
    Ok(Some(ChecksumReport {
        input_mode: ChecksumInputMode::RawFileBytes,
        scope: ChecksumScope::RawBytes,
        byte_len,
        digests: vec![
            make(ChecksumAlgorithm::Sha256, sha_hex),
            make(ChecksumAlgorithm::Crc32, crc_hex),
        ],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpad_contracts::{DocumentId, Revision, Selection, Version};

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

    #[test]
    fn t075_sha256_published_vectors() {
        // FIPS 180-4 / NIST SHA-256 example vectors.
        let cases = [
            (
                "",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
            (
                "abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu",
                "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(sha256_hex(input.as_bytes()), expected, "input {input:?}");
            let digest = compute_text(input, ChecksumAlgorithm::Sha256);
            assert_eq!(digest.hex, expected);
            assert_eq!(digest.byte_len, input.len());
            assert_eq!(digest.input_mode, ChecksumInputMode::EditorText);
            assert_eq!(digest.label(), "SHA-256");
            assert_eq!(digest.hex.len(), ChecksumAlgorithm::Sha256.hex_len());
        }
    }

    #[test]
    fn t075_crc32_published_vectors() {
        // Standard CRC-32/ISO-HDLC (IEEE) check vectors.
        let cases = [
            ("", "00000000"),
            ("123456789", "cbf43926"),
            ("The quick brown fox jumps over the lazy dog", "414fa339"),
        ];
        for (input, expected) in cases {
            assert_eq!(crc32_hex(input.as_bytes()), expected, "input {input:?}");
            let digest = compute_text(input, ChecksumAlgorithm::Crc32);
            assert_eq!(digest.hex, expected);
            assert_eq!(digest.byte_len, input.len());
            assert_eq!(digest.input_mode, ChecksumInputMode::EditorText);
            assert_eq!(digest.label(), "CRC-32");
            assert_eq!(digest.hex.len(), ChecksumAlgorithm::Crc32.hex_len());
        }
    }

    #[test]
    fn t075_crlf_sample_hashes_exact_cr_and_lf_bytes() {
        let crlf = "Başlık 😀\r\nikinci satır\r\n";
        // Expected values computed directly from the exact UTF-8 bytes with
        // CR and LF preserved (no newline normalization).
        let expected_sha = hex_bytes(&Sha256::digest(crlf.as_bytes()));
        let mut crc_hasher = crc32fast::Hasher::new();
        crc_hasher.update(crlf.as_bytes());
        let expected_crc = format!("{:08x}", crc_hasher.finalize());

        assert_eq!(sha256_hex(crlf.as_bytes()), expected_sha);
        assert_eq!(crc32_hex(crlf.as_bytes()), expected_crc);

        let report = compute_all_text(crlf);
        assert_eq!(report.sha256(), Some(expected_sha.as_str()));
        assert_eq!(report.crc32(), Some(expected_crc.as_str()));
        assert_eq!(report.byte_len, crlf.len());
        assert_eq!(report.scope, ChecksumScope::WholeInput);

        // CRLF is not the same input as LF or a lone CR.
        let lf = crlf.replace("\r\n", "\n");
        let cr_only = crlf.replace('\n', "");
        assert_ne!(sha256_hex(lf.as_bytes()), expected_sha);
        assert_ne!(crc32_hex(lf.as_bytes()), expected_crc);
        assert_ne!(sha256_hex(cr_only.as_bytes()), expected_sha);
        assert_eq!(crlf.matches("\r\n").count(), 2);

        // Editor text and raw bytes hash the same exact bytes, but carry
        // different mode labels.
        let text_digest = compute_text(crlf, ChecksumAlgorithm::Sha256);
        let raw_digest = compute_raw_bytes(crlf.as_bytes(), ChecksumAlgorithm::Sha256);
        assert_eq!(text_digest.hex, raw_digest.hex);
        assert_eq!(text_digest.input_mode, ChecksumInputMode::EditorText);
        assert_eq!(raw_digest.input_mode, ChecksumInputMode::RawFileBytes);
    }

    #[test]
    fn t075_snapshot_selection_respected_and_document_never_modified() {
        let text = "önce\r\nseçili 😀 metin\r\nsonra";
        let selected = "seçili 😀 metin";
        let start = text.find(selected).unwrap();
        let range = start..start + selected.len();
        let v = version();
        let original = text.to_owned();

        let selected_report = report_snapshot(&snapshot(v, text, Some(range.clone()))).unwrap();
        let expected_sha = sha256_hex(selected.as_bytes());
        let expected_crc = crc32_hex(selected.as_bytes());
        assert_eq!(selected_report.input_mode, ChecksumInputMode::EditorText);
        assert_eq!(
            selected_report.scope,
            ChecksumScope::Selection(range.clone())
        );
        assert_eq!(selected_report.byte_len, selected.len());
        assert_eq!(selected_report.sha256(), Some(expected_sha.as_str()));
        assert_eq!(selected_report.crc32(), Some(expected_crc.as_str()));

        // Display and copy helpers include labels and never mutate the source.
        let rendered = selected_report.render();
        assert!(rendered.contains("Editor text"));
        assert!(rendered.contains("selection"));
        assert!(rendered.contains(&expected_sha));
        assert!(rendered.contains(&expected_crc));
        assert_eq!(selected_report.display_text(), rendered);
        let copied = selected_report.copy_text();
        assert_eq!(copied, rendered);
        assert_eq!(
            selected_report.copy_digest(ChecksumAlgorithm::Sha256),
            Some(expected_sha.as_str())
        );
        let single = selected_report.digest(ChecksumAlgorithm::Crc32).unwrap();
        assert_eq!(single.copy_text(), expected_crc);
        assert_eq!(single.render(), format!("CRC-32: {expected_crc}"));
        assert_eq!(single.value(), expected_crc);
        assert_eq!(single.digest(), expected_crc);

        assert_eq!(text, original);
        assert_eq!(snapshot(v, text, Some(range.clone())).text, original);
        assert_eq!(snapshot(v, text, Some(range)).version, v);

        // Whole-document digests differ from the selected text.
        let whole_report = report_snapshot(&snapshot(v, text, None)).unwrap();
        assert_eq!(whole_report.scope, ChecksumScope::WholeInput);
        assert_eq!(whole_report.byte_len, text.len());
        assert_ne!(whole_report.sha256(), selected_report.sha256());

        // A non-empty selection containing CRLF hashes both line-ending bytes.
        let crlf_end = text.find("\r\n").unwrap() + 2;
        let crlf_range = 0..crlf_end;
        let first_line = compute_snapshot(
            &snapshot(v, text, Some(crlf_range.clone())),
            ChecksumAlgorithm::Sha256,
        )
        .unwrap();
        assert_eq!(
            first_line.hex,
            sha256_hex(&text.as_bytes()[crlf_range.clone()])
        );
        assert!(text[crlf_range].ends_with("\r\n"));
    }

    #[test]
    fn t075_collapsed_selection_targets_whole_document_and_invalid_ranges_error() {
        let text = "ş\r\nfoo";
        let v = version();
        let expected_sha = sha256_hex(text.as_bytes());
        let expected_crc = crc32_hex(text.as_bytes());
        for selection in [None, Some(0..0), Some(text.len()..text.len())] {
            let report = report_snapshot(&snapshot(v, text, selection)).unwrap();
            assert_eq!(report.scope, ChecksumScope::WholeInput);
            assert_eq!(report.sha256(), Some(expected_sha.as_str()));
            assert_eq!(report.crc32(), Some(expected_crc.as_str()));
        }

        let reversed = || {
            let start = 4usize;
            let end = 2usize;
            start..end
        };
        for selection in [1..2, 0..text.len() + 1, reversed()] {
            assert_eq!(
                report_snapshot(&snapshot(v, text, Some(selection.clone()))),
                Err(ChecksumError::InvalidSelection)
            );
            assert_eq!(
                compute_snapshot(
                    &snapshot(v, text, Some(selection)),
                    ChecksumAlgorithm::Sha256
                ),
                Err(ChecksumError::InvalidSelection)
            );
        }
        assert_eq!(
            CommandError::from(ChecksumError::InvalidSelection),
            CommandError::InvalidSelection
        );
        assert_eq!(
            ChecksumError::InvalidSelection.to_string(),
            "the selection is not valid"
        );
    }

    #[test]
    fn t075_raw_file_bytes_mode_and_labels_distinguish_binary() {
        let bytes = [0xff, 0x00, 0x0d, 0x0a, 0x80, 0xfe];
        let report = compute_all_raw_bytes(&bytes);
        assert_eq!(report.input_mode, ChecksumInputMode::RawFileBytes);
        assert_eq!(report.scope, ChecksumScope::RawBytes);
        assert_eq!(report.byte_len, bytes.len());

        let expected_sha = sha256_hex(&bytes);
        let expected_crc = crc32_hex(&bytes);
        assert_eq!(report.sha256(), Some(expected_sha.as_str()));
        assert_eq!(report.crc32(), Some(expected_crc.as_str()));
        assert_eq!(report.mode_label(), "Raw file bytes");
        assert!(report.render().contains("Raw file bytes"));
        assert!(report.render().contains(&expected_sha));
        assert!(report.render().contains(&expected_crc));
        assert_eq!(report.copy_text(), report.render());
        assert_eq!(
            report.copy_digest(ChecksumAlgorithm::Sha256),
            Some(expected_sha.as_str())
        );

        let raw = compute_raw_bytes(&bytes, ChecksumAlgorithm::Crc32);
        assert_eq!(raw.hex, expected_crc);
        assert_eq!(raw.input_mode, ChecksumInputMode::RawFileBytes);
        assert_eq!(raw.hex.len(), 8);
        assert_ne!(
            ChecksumInputMode::EditorText.label(),
            ChecksumInputMode::RawFileBytes.label()
        );
        assert!(ChecksumInputMode::EditorText.is_editor_text());
        assert!(ChecksumInputMode::RawFileBytes.is_raw_file_bytes());
        assert_eq!(
            ChecksumInputMode::ALL,
            [
                ChecksumInputMode::EditorText,
                ChecksumInputMode::RawFileBytes
            ]
        );
        assert_eq!(
            ChecksumAlgorithm::ALL,
            [ChecksumAlgorithm::Sha256, ChecksumAlgorithm::Crc32]
        );
        assert_eq!(ChecksumAlgorithm::Sha256.id(), "sha256");
        assert_eq!(ChecksumAlgorithm::Crc32.id(), "crc32");
        assert_eq!(ChecksumAlgorithm::SHA256, ChecksumAlgorithm::Sha256);
        assert_eq!(ChecksumAlgorithm::CRC32, ChecksumAlgorithm::Crc32);
    }

    #[test]
    fn t075_streaming_reader_matches_slice_and_preserves_digests() {
        let bytes: &[u8] = b"line one\r\nline two\r\n";
        for algorithm in ChecksumAlgorithm::ALL {
            let streamed = compute_reader(
                io::Cursor::new(bytes),
                algorithm,
                ChecksumInputMode::RawFileBytes,
            )
            .unwrap();
            assert_eq!(streamed, compute_raw_bytes(bytes, algorithm));
        }

        let report = report_raw_reader(io::Cursor::new(bytes)).unwrap();
        assert_eq!(report, compute_all_raw_bytes(bytes));
        assert_eq!(report.input_mode, ChecksumInputMode::RawFileBytes);
        assert_eq!(report.scope, ChecksumScope::RawBytes);

        // Empty input still produces the published empty vectors.
        let empty = report_raw_reader(io::Cursor::new(&[][..])).unwrap();
        assert_eq!(
            empty.sha256(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        assert_eq!(empty.crc32(), Some("00000000"));
    }

    #[test]
    fn t075_file_entry_points_require_regular_file() {
        use std::fs;
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t075-checksum-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();

        let bytes = b"Ba\xff\x00\r\n";
        let path = dir.join("sample.bin");
        fs::write(&path, bytes).unwrap();

        let sha = checksum_file(&path, ChecksumAlgorithm::Sha256).unwrap();
        assert_eq!(sha, compute_raw_bytes(bytes, ChecksumAlgorithm::Sha256));
        let crc = checksum_file(&path, ChecksumAlgorithm::Crc32).unwrap();
        assert_eq!(crc, compute_raw_bytes(bytes, ChecksumAlgorithm::Crc32));
        let report = report_file(&path).unwrap();
        assert_eq!(report, compute_all_raw_bytes(bytes));

        assert!(checksum_file(&dir, ChecksumAlgorithm::Sha256).is_err());
        assert!(report_file(&dir).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn t075_aliases_and_report_lookup_cover_all_modes() {
        let text = "Türkçe 😀\r\n";
        let digest = checksum_text(text, ChecksumAlgorithm::Sha256);
        assert_eq!(digest.hex, sha256_text(text));
        assert_eq!(
            checksum_raw_bytes(text.as_bytes(), ChecksumAlgorithm::Crc32).hex,
            crc32_text(text)
        );
        assert_eq!(
            digest.hex,
            ChecksumAlgorithm::Sha256.digest_hex(text.as_bytes())
        );
        assert_eq!(
            checksum_raw_bytes(text.as_bytes(), ChecksumAlgorithm::Crc32).hex,
            ChecksumAlgorithm::Crc32.digest_hex(text.as_bytes())
        );

        let report = report_raw_bytes(text.as_bytes());
        assert_eq!(report, compute_all_raw_bytes(text.as_bytes()));
        assert!(report.digest(ChecksumAlgorithm::Sha256).is_some());
        assert!(report.digest(ChecksumAlgorithm::Crc32).is_some());
        assert_eq!(report.digests.len(), 2);
        assert_eq!(report.digests[0].algorithm, ChecksumAlgorithm::Sha256);
        assert_eq!(report.digests[1].algorithm, ChecksumAlgorithm::Crc32);

        let v = version();
        let snapshot_report = checksum_report_snapshot(&snapshot(v, text, None)).unwrap();
        assert_eq!(snapshot_report, compute_all_text(text));
        let single = checksum_snapshot(&snapshot(v, text, None), ChecksumAlgorithm::Crc32).unwrap();
        assert_eq!(single, compute_text(text, ChecksumAlgorithm::Crc32));
        assert_eq!(single.input_mode, ChecksumInputMode::EditorText);
    }
}
