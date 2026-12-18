//! Storage contracts. The `files` module implements `FileStore` on the real
//! filesystem. Text handed to the editor never contains the file's BOM; the
//! BOM and encoding live in `FileFormat` and are written back on save. Line
//! endings are never converted: the text keeps every original `\r\n`, `\r`
//! and `\n`, and `LineEnding` only describes what was found.

pub mod files;

use std::fmt;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Encoding {
    #[default]
    Utf8,
    Utf8Bom,
    Utf16LeBom,
    Utf16BeBom,
}

impl Encoding {
    pub fn bom(self) -> &'static [u8] {
        match self {
            Encoding::Utf8 => &[],
            Encoding::Utf8Bom => &[0xEF, 0xBB, 0xBF],
            Encoding::Utf16LeBom => &[0xFF, 0xFE],
            Encoding::Utf16BeBom => &[0xFE, 0xFF],
        }
    }

    /// Detect by byte order mark only. Files without a BOM are read as UTF-8.
    pub fn detect(bytes: &[u8]) -> Self {
        [
            Encoding::Utf8Bom,
            Encoding::Utf16LeBom,
            Encoding::Utf16BeBom,
        ]
        .into_iter()
        .find(|e| bytes.starts_with(e.bom()))
        .unwrap_or(Encoding::Utf8)
    }

    /// Decode bytes that start with this encoding's BOM (if any). The BOM is
    /// removed from the returned text.
    pub fn decode(self, bytes: &[u8]) -> Result<String, StorageError> {
        let body = bytes
            .strip_prefix(self.bom())
            .ok_or(StorageError::InvalidEncoding {
                encoding: self,
                byte_offset: 0,
            })?;
        let offset = self.bom().len();
        let invalid = |at: usize| StorageError::InvalidEncoding {
            encoding: self,
            byte_offset: offset + at,
        };
        match self {
            Encoding::Utf8 | Encoding::Utf8Bom => std::str::from_utf8(body)
                .map(str::to_owned)
                .map_err(|e| invalid(e.valid_up_to())),
            Encoding::Utf16LeBom | Encoding::Utf16BeBom => {
                let (pairs, remainder) = body.as_chunks::<2>();
                if !remainder.is_empty() {
                    return Err(invalid(body.len() - 1));
                }
                let units = pairs.iter().map(|&pair| {
                    if self == Encoding::Utf16LeBom {
                        u16::from_le_bytes(pair)
                    } else {
                        u16::from_be_bytes(pair)
                    }
                });
                let mut text = String::with_capacity(body.len() / 2);
                let mut at = 0;
                for unit in char::decode_utf16(units) {
                    let ch = unit.map_err(|_| invalid(at))?;
                    at += ch.len_utf16() * 2;
                    text.push(ch);
                }
                Ok(text)
            }
        }
    }

    /// Encode text and prepend this encoding's BOM.
    pub fn encode(self, text: &str) -> Vec<u8> {
        let mut bytes = self.bom().to_vec();
        match self {
            Encoding::Utf8 | Encoding::Utf8Bom => bytes.extend_from_slice(text.as_bytes()),
            Encoding::Utf16LeBom => text
                .encode_utf16()
                .for_each(|u| bytes.extend_from_slice(&u.to_le_bytes())),
            Encoding::Utf16BeBom => text
                .encode_utf16()
                .for_each(|u| bytes.extend_from_slice(&u.to_be_bytes())),
        }
        bytes
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LineEnding {
    /// Also used for text without any line break.
    #[default]
    Lf,
    CrLf,
    Cr,
    Mixed,
}

impl LineEnding {
    pub fn detect(text: &str) -> Self {
        let mut found = None;
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let kind = match bytes[i] {
                b'\r' if bytes.get(i + 1) == Some(&b'\n') => {
                    i += 1;
                    LineEnding::CrLf
                }
                b'\r' => LineEnding::Cr,
                b'\n' => LineEnding::Lf,
                _ => {
                    i += 1;
                    continue;
                }
            };
            i += 1;
            match found {
                None => found = Some(kind),
                Some(previous) if previous != kind => return LineEnding::Mixed,
                Some(_) => {}
            }
        }
        found.unwrap_or_default()
    }

    /// The sequence to insert for a new line. Mixed files get LF.
    pub fn as_str(self) -> &'static str {
        match self {
            LineEnding::Lf | LineEnding::Mixed => "\n",
            LineEnding::CrLf => "\r\n",
            LineEnding::Cr => "\r",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FileFormat {
    pub encoding: Encoding,
    pub line_ending: LineEnding,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedText {
    /// Without BOM, with original line endings.
    pub text: String,
    pub format: FileFormat,
}

impl LoadedText {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, StorageError> {
        let encoding = Encoding::detect(bytes);
        let text = encoding.decode(bytes)?;
        let line_ending = LineEnding::detect(&text);
        Ok(Self {
            text,
            format: FileFormat {
                encoding,
                line_ending,
            },
        })
    }
}

#[derive(Debug)]
pub enum StorageError {
    Io(std::io::Error),
    InvalidEncoding {
        encoding: Encoding,
        byte_offset: usize,
    },
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::Io(e) => write!(f, "{e}"),
            StorageError::InvalidEncoding {
                encoding,
                byte_offset,
            } => write!(f, "invalid {encoding:?} data at byte {byte_offset}"),
        }
    }
}

impl std::error::Error for StorageError {}

impl From<std::io::Error> for StorageError {
    fn from(e: std::io::Error) -> Self {
        StorageError::Io(e)
    }
}

/// Implemented by `files` for the real filesystem. A failed save must leave
/// the existing file intact and the caller keeps the document dirty.
pub trait FileStore {
    /// Whether paths refer to real local files and can be inspected with a
    /// bounded descriptor read. Virtual stores retain their own read semantics.
    fn is_local_filesystem(&self) -> bool {
        false
    }

    fn load(&self, path: &Path) -> Result<LoadedText, StorageError>;
    fn save(&self, path: &Path, text: &str, format: FileFormat) -> Result<(), StorageError>;

    /// Read the exact bytes of a regular file without decoding them. Stores
    /// that cannot expose raw bytes keep the default error; the application
    /// then falls back to BOM/UTF-8 detection through `load`.
    fn load_bytes(&self, _path: &Path) -> Result<Vec<u8>, StorageError> {
        Err(StorageError::Io(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "this file store cannot read exact bytes",
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t007_bom_round_trip_keeps_text_and_metadata() {
        let text = "{\"city\":\"İzmir 😀\"}\r\n";
        for encoding in [
            Encoding::Utf8,
            Encoding::Utf8Bom,
            Encoding::Utf16LeBom,
            Encoding::Utf16BeBom,
        ] {
            let bytes = encoding.encode(text);
            assert!(bytes.starts_with(encoding.bom()));
            let loaded = LoadedText::from_bytes(&bytes).unwrap();
            assert_eq!(loaded.text, text, "{encoding:?}");
            assert_eq!(loaded.format.encoding, encoding);
            assert_eq!(loaded.format.line_ending, LineEnding::CrLf);
            assert_eq!(encoding.encode(&loaded.text), bytes);
        }
        assert_eq!(Encoding::Utf16LeBom.encode("A"), [0xFF, 0xFE, 0x41, 0x00]);
    }

    #[test]
    fn t007_invalid_bytes_report_offsets() {
        match LoadedText::from_bytes(b"ok\xFFno") {
            Err(StorageError::InvalidEncoding {
                encoding: Encoding::Utf8,
                byte_offset: 2,
            }) => {}
            other => panic!("{other:?}"),
        }
        // Unpaired high surrogate after one valid unit.
        match LoadedText::from_bytes(&[0xFF, 0xFE, 0x41, 0x00, 0x00, 0xD8, 0x41, 0x00]) {
            Err(StorageError::InvalidEncoding {
                encoding: Encoding::Utf16LeBom,
                byte_offset: 4,
            }) => {}
            other => panic!("{other:?}"),
        }
        assert!(LoadedText::from_bytes(&[0xFE, 0xFF, 0x00]).is_err());
    }

    #[test]
    fn t007_line_endings_are_detected_not_converted() {
        assert_eq!(LineEnding::detect("a"), LineEnding::Lf);
        assert_eq!(LineEnding::detect("a\r\nb\r\n"), LineEnding::CrLf);
        assert_eq!(LineEnding::detect("a\rb"), LineEnding::Cr);
        let mixed = "1\n2\r\n3";
        assert_eq!(LineEnding::detect(mixed), LineEnding::Mixed);
        assert_eq!(
            LoadedText::from_bytes(mixed.as_bytes()).unwrap().text,
            mixed
        );
        assert_eq!(LineEnding::CrLf.as_str(), "\r\n");
    }
}
pub mod async_open;
pub mod codec;
pub mod line_index;
pub mod watch;
pub mod windows;
