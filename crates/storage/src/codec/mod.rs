//! Text encoding and line-ending codec (T054).
//!
//! * UTF-8 (with or without BOM), UTF-16 LE/BE (with or without BOM), and
//!   explicit single-byte encodings: Windows-1254 (Turkish), ISO-8859-9
//!   (Latin-5, Turkish), Windows-1252 and ISO-8859-1.
//! * BOM detection is exact: only a leading byte-order mark selects a BOM
//!   encoding; files without one default to UTF-8. Other encodings are chosen
//!   explicitly. No heuristics silently reinterpret a file.
//! * Decoding is strict. Invalid byte sequences, odd UTF-16 lengths, unpaired
//!   surrogates and undefined single-byte code points are reported with their
//!   byte offset; no replacement characters (U+FFFD) are ever produced.
//! * Encoding a single-byte encoding is fallible. Every character that cannot
//!   be represented is reported with its UTF-8 byte offset and no bytes are
//!   returned, so a save cannot silently corrupt text.
//! * Line endings are data. Decoding keeps every `\r\n`, `\r` and `\n` byte
//!   sequence in place, including mixed endings and a missing final newline.
//!   `LineEndingSummary` reports what was found; conversion happens only when
//!   explicitly requested.
//! * `Encoding::encode_checked` refuses output that would reopen as another
//!   encoding (for example U+FEFF written without a BOM), preventing an
//!   implicit encoding change on the next save/reopen.

use std::fmt;

/// A supported text encoding. BOM-bearing and BOM-less UTF variants are
/// distinct so that an explicit choice is never silently rewritten.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Encoding {
    #[default]
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16LeBom,
    Utf16Be,
    Utf16BeBom,
    Windows1254,
    Windows1252,
    Iso8859_9,
    Iso8859_1,
}

impl Encoding {
    /// Every supported encoding, in menu order.
    pub const ALL: [Encoding; 10] = [
        Encoding::Utf8,
        Encoding::Utf8Bom,
        Encoding::Utf16Le,
        Encoding::Utf16LeBom,
        Encoding::Utf16Be,
        Encoding::Utf16BeBom,
        Encoding::Windows1254,
        Encoding::Windows1252,
        Encoding::Iso8859_9,
        Encoding::Iso8859_1,
    ];

    /// The byte-order mark written before the encoded text, if any.
    pub fn bom(self) -> &'static [u8] {
        match self {
            Encoding::Utf8Bom => &[0xEF, 0xBB, 0xBF],
            Encoding::Utf16LeBom => &[0xFF, 0xFE],
            Encoding::Utf16BeBom => &[0xFE, 0xFF],
            Encoding::Utf8
            | Encoding::Utf16Le
            | Encoding::Utf16Be
            | Encoding::Windows1254
            | Encoding::Windows1252
            | Encoding::Iso8859_9
            | Encoding::Iso8859_1 => &[],
        }
    }

    pub fn has_bom(self) -> bool {
        !self.bom().is_empty()
    }

    /// Canonical lowercase identifier used in settings and CLI arguments.
    pub fn label(self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf-8",
            Encoding::Utf8Bom => "utf-8-bom",
            Encoding::Utf16Le => "utf-16le",
            Encoding::Utf16LeBom => "utf-16le-bom",
            Encoding::Utf16Be => "utf-16be",
            Encoding::Utf16BeBom => "utf-16be-bom",
            Encoding::Windows1254 => "windows-1254",
            Encoding::Windows1252 => "windows-1252",
            Encoding::Iso8859_9 => "iso-8859-9",
            Encoding::Iso8859_1 => "iso-8859-1",
        }
    }

    /// Human-readable name for menus and error messages.
    pub fn display_name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf8Bom => "UTF-8 with BOM",
            Encoding::Utf16Le => "UTF-16 LE",
            Encoding::Utf16LeBom => "UTF-16 LE with BOM",
            Encoding::Utf16Be => "UTF-16 BE",
            Encoding::Utf16BeBom => "UTF-16 BE with BOM",
            Encoding::Windows1254 => "Windows-1254 (Turkish)",
            Encoding::Windows1252 => "Windows-1252 (Western)",
            Encoding::Iso8859_9 => "ISO-8859-9 (Latin-5 Turkish)",
            Encoding::Iso8859_1 => "ISO-8859-1 (Latin-1)",
        }
    }

    /// Parse a canonical label or a common alias (case-insensitive).
    pub fn from_label(label: &str) -> Option<Self> {
        let normalized = label.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        Some(match normalized.as_str() {
            "utf-8" | "utf8" | "unicode-1-1-utf-8" => Encoding::Utf8,
            "utf-8-bom" | "utf8-bom" | "utf-8-sig" | "utf8-sig" | "utf-8sig" | "utf8sig" => {
                Encoding::Utf8Bom
            }
            "utf-16le" | "utf16le" | "utf-16-le" | "utf16-le" => Encoding::Utf16Le,
            "utf-16le-bom" | "utf16le-bom" | "utf-16-le-bom" | "utf16-le-bom" => {
                Encoding::Utf16LeBom
            }
            "utf-16be" | "utf16be" | "utf-16-be" | "utf16-be" => Encoding::Utf16Be,
            "utf-16be-bom" | "utf16be-bom" | "utf-16-be-bom" | "utf16-be-bom" => {
                Encoding::Utf16BeBom
            }
            "windows-1254" | "windows1254" | "cp1254" | "cp-1254" | "win-1254" | "1254" => {
                Encoding::Windows1254
            }
            "windows-1252" | "windows1252" | "cp1252" | "cp-1252" | "win-1252" | "1252" => {
                Encoding::Windows1252
            }
            "iso-8859-9" | "iso8859-9" | "latin5" | "latin-5" | "l5" => Encoding::Iso8859_9,
            "iso-8859-1" | "iso8859-1" | "latin1" | "latin-1" | "l1" => Encoding::Iso8859_1,
            _ => return None,
        })
    }

    /// Return the encoding selected by a leading BOM, if there is one.
    pub fn detect_bom(bytes: &[u8]) -> Option<Self> {
        [
            Encoding::Utf8Bom,
            Encoding::Utf16LeBom,
            Encoding::Utf16BeBom,
        ]
        .into_iter()
        .find(|&encoding| bytes.starts_with(encoding.bom()))
    }

    /// Detect by BOM only. Files without a BOM are read as UTF-8.
    pub fn detect(bytes: &[u8]) -> Self {
        Self::detect_bom(bytes).unwrap_or(Encoding::Utf8)
    }

    /// Decode bytes using this encoding. BOM variants require and remove their
    /// BOM; BOM-less variants decode all bytes as data (a leading U+FEFF, if
    /// present, remains text). Invalid input is an error, never U+FFFD.
    pub fn decode(self, bytes: &[u8]) -> Result<String, CodecError> {
        match self {
            Encoding::Utf8 => decode_utf8(self, bytes, 0),
            Encoding::Utf8Bom => {
                let body = strip_bom(self, bytes)?;
                decode_utf8(self, body, self.bom().len())
            }
            Encoding::Utf16Le => decode_utf16(self, bytes, false, 0),
            Encoding::Utf16Be => decode_utf16(self, bytes, true, 0),
            Encoding::Utf16LeBom => {
                let body = strip_bom(self, bytes)?;
                decode_utf16(self, body, false, self.bom().len())
            }
            Encoding::Utf16BeBom => {
                let body = strip_bom(self, bytes)?;
                decode_utf16(self, body, true, self.bom().len())
            }
            Encoding::Windows1254
            | Encoding::Windows1252
            | Encoding::Iso8859_9
            | Encoding::Iso8859_1 => decode_single_byte(self, bytes),
        }
    }

    /// Encode text with this encoding, prepending its BOM when it has one.
    /// For single-byte encodings every unrepresentable character is reported
    /// and no partial output is returned.
    pub fn encode(self, text: &str) -> Result<Vec<u8>, CodecError> {
        match self {
            Encoding::Utf8 => Ok(text.as_bytes().to_vec()),
            Encoding::Utf8Bom => {
                let mut bytes = Vec::with_capacity(self.bom().len() + text.len());
                bytes.extend_from_slice(self.bom());
                bytes.extend_from_slice(text.as_bytes());
                Ok(bytes)
            }
            Encoding::Utf16Le => Ok(encode_utf16(self, text, false)),
            Encoding::Utf16Be => Ok(encode_utf16(self, text, true)),
            Encoding::Utf16LeBom => Ok(encode_utf16(self, text, false)),
            Encoding::Utf16BeBom => Ok(encode_utf16(self, text, true)),
            Encoding::Windows1254
            | Encoding::Windows1252
            | Encoding::Iso8859_9
            | Encoding::Iso8859_1 => encode_single_byte(self, text),
        }
    }

    /// Encode and verify both that the bytes decode back exactly and that no
    /// misleading BOM changes the detected encoding on reopen. This is the
    /// safe entry point for saving a document.
    pub fn encode_checked(self, text: &str) -> Result<Vec<u8>, CodecError> {
        let bytes = self.encode(text)?;
        match self.decode(&bytes) {
            Ok(reopened) if reopened == text => {}
            _ => return Err(CodecError::RoundTripMismatch { encoding: self }),
        }
        if let Some(detected) = Encoding::detect_bom(&bytes) {
            if detected != self {
                return Err(CodecError::BomConflict {
                    encoding: self,
                    detected,
                });
            }
        }
        Ok(bytes)
    }
}

fn strip_bom(encoding: Encoding, bytes: &[u8]) -> Result<&[u8], CodecError> {
    bytes
        .strip_prefix(encoding.bom())
        .ok_or(CodecError::InvalidEncoding {
            encoding,
            byte_offset: 0,
        })
}

fn decode_utf8(encoding: Encoding, body: &[u8], base: usize) -> Result<String, CodecError> {
    std::str::from_utf8(body)
        .map(str::to_owned)
        .map_err(|error| CodecError::InvalidEncoding {
            encoding,
            byte_offset: base + error.valid_up_to(),
        })
}

fn decode_utf16(
    encoding: Encoding,
    body: &[u8],
    big_endian: bool,
    base: usize,
) -> Result<String, CodecError> {
    if body.len() & 1 != 0 {
        return Err(CodecError::InvalidEncoding {
            encoding,
            byte_offset: base + body.len() - 1,
        });
    }
    let unit_at = |index: usize| -> u16 {
        let pair = [body[index * 2], body[index * 2 + 1]];
        if big_endian {
            u16::from_be_bytes(pair)
        } else {
            u16::from_le_bytes(pair)
        }
    };
    let unit_count = body.len() / 2;
    let mut text = String::with_capacity(unit_count);
    let mut index = 0;
    while index < unit_count {
        let unit = unit_at(index);
        if (0xD800..=0xDBFF).contains(&unit) {
            if index + 1 >= unit_count {
                return Err(CodecError::InvalidEncoding {
                    encoding,
                    byte_offset: base + index * 2,
                });
            }
            let low = unit_at(index + 1);
            if !(0xDC00..=0xDFFF).contains(&low) {
                return Err(CodecError::InvalidEncoding {
                    encoding,
                    byte_offset: base + index * 2,
                });
            }
            let scalar = 0x1_0000 + (((unit as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
            let ch = char::from_u32(scalar).expect("valid surrogate pair");
            text.push(ch);
            index += 2;
        } else if (0xDC00..=0xDFFF).contains(&unit) {
            return Err(CodecError::InvalidEncoding {
                encoding,
                byte_offset: base + index * 2,
            });
        } else {
            let ch = char::from_u32(unit as u32).expect("BMP scalar");
            text.push(ch);
            index += 1;
        }
    }
    Ok(text)
}

fn encode_utf16(encoding: Encoding, text: &str, big_endian: bool) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(encoding.bom().len() + text.len() * 2);
    bytes.extend_from_slice(encoding.bom());
    for unit in text.encode_utf16() {
        let pair = if big_endian {
            unit.to_be_bytes()
        } else {
            unit.to_le_bytes()
        };
        bytes.extend_from_slice(&pair);
    }
    bytes
}

fn decode_single_byte(encoding: Encoding, bytes: &[u8]) -> Result<String, CodecError> {
    let mut text = String::with_capacity(bytes.len());
    for (byte_offset, &byte) in bytes.iter().enumerate() {
        match single_byte_char(encoding, byte) {
            Some(ch) => text.push(ch),
            None => {
                return Err(CodecError::InvalidEncoding {
                    encoding,
                    byte_offset,
                })
            }
        }
    }
    Ok(text)
}

fn encode_single_byte(encoding: Encoding, text: &str) -> Result<Vec<u8>, CodecError> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut unrepresentable = Vec::new();
    for (byte_offset, character) in text.char_indices() {
        match single_byte_byte(encoding, character) {
            Some(byte) => bytes.push(byte),
            None => unrepresentable.push(UnrepresentableChar {
                byte_offset,
                character,
            }),
        }
    }
    if !unrepresentable.is_empty() {
        return Err(CodecError::UnrepresentableCharacters {
            encoding,
            characters: unrepresentable,
        });
    }
    Ok(bytes)
}

/// Decode one byte for the single-byte encodings. `None` means the code point
/// is undefined in that encoding and must not become U+FFFD.
fn single_byte_char(encoding: Encoding, byte: u8) -> Option<char> {
    if byte < 0x80 {
        return Some(char::from(byte));
    }
    match encoding {
        Encoding::Iso8859_1 => Some(char::from(byte)),
        Encoding::Iso8859_9 => Some(match byte {
            0xD0 => 'Ğ',
            0xDD => 'İ',
            0xDE => 'Ş',
            0xF0 => 'ğ',
            0xFD => 'ı',
            0xFE => 'ş',
            _ => char::from(byte),
        }),
        Encoding::Windows1252 | Encoding::Windows1254 => {
            if byte < 0xA0 {
                // CP1254 leaves 0x8E (Ž) and 0x9E (ž) undefined, unlike CP1252.
                if encoding == Encoding::Windows1254 && matches!(byte, 0x8E | 0x9E) {
                    return None;
                }
                cp1252_high(byte - 0x80)
            } else if encoding == Encoding::Windows1254 {
                Some(match byte {
                    0xD0 => 'Ğ',
                    0xDD => 'İ',
                    0xDE => 'Ş',
                    0xF0 => 'ğ',
                    0xFD => 'ı',
                    0xFE => 'ş',
                    _ => char::from(byte),
                })
            } else {
                Some(char::from(byte))
            }
        }
        _ => None,
    }
}

/// Code points for bytes 0x80..=0x9F shared by Windows-1252 and Windows-1254.
/// Undefined positions are `None` (strict decoding rejects them).
fn cp1252_high(index: u8) -> Option<char> {
    Some(match index {
        0x00 => '\u{20AC}', // €
        0x01 => return None,
        0x02 => '\u{201A}', // ‚
        0x03 => '\u{0192}', // ƒ
        0x04 => '\u{201E}', // „
        0x05 => '\u{2026}', // …
        0x06 => '\u{2020}', // †
        0x07 => '\u{2021}', // ‡
        0x08 => '\u{02C6}', // ˆ
        0x09 => '\u{2030}', // ‰
        0x0A => '\u{0160}', // Š
        0x0B => '\u{2039}', // ‹
        0x0C => '\u{0152}', // Œ
        0x0D => return None,
        0x0E => '\u{017D}', // Ž
        0x0F => return None,
        0x10 => return None,
        0x11 => '\u{2018}', // ‘
        0x12 => '\u{2019}', // ’
        0x13 => '\u{201C}', // “
        0x14 => '\u{201D}', // ”
        0x15 => '\u{2022}', // •
        0x16 => '\u{2013}', // –
        0x17 => '\u{2014}', // —
        0x18 => '\u{02DC}', // ˜
        0x19 => '\u{2122}', // ™
        0x1A => '\u{0161}', // š
        0x1B => '\u{203A}', // ›
        0x1C => '\u{0153}', // œ
        0x1D => return None,
        0x1E => '\u{017E}', // ž
        0x1F => '\u{0178}', // Ÿ
        _ => return None,
    })
}

fn single_byte_byte(encoding: Encoding, character: char) -> Option<u8> {
    if (character as u32) < 0x80 {
        return Some(character as u8);
    }
    for byte in 0x80u16..=0xFFu16 {
        let byte = byte as u8;
        if single_byte_char(encoding, byte) == Some(character) {
            return Some(byte);
        }
    }
    None
}

/// A detected line-ending style. `Mixed` describes a text containing more than
/// one style; it is never a conversion target.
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
        LineEndingSummary::scan(text).style()
    }

    /// The sequence to insert for a new line. Mixed files get LF.
    pub fn as_str(self) -> &'static str {
        match self {
            LineEnding::Lf | LineEnding::Mixed => "\n",
            LineEnding::CrLf => "\r\n",
            LineEnding::Cr => "\r",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LineEnding::Lf => "LF",
            LineEnding::CrLf => "CRLF",
            LineEnding::Cr => "CR",
            LineEnding::Mixed => "Mixed",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        match label.trim().to_ascii_lowercase().as_str() {
            "lf" => Some(LineEnding::Lf),
            "crlf" | "cr+lf" => Some(LineEnding::CrLf),
            "cr" => Some(LineEnding::Cr),
            "mixed" => Some(LineEnding::Mixed),
            _ => None,
        }
    }

    /// Explicitly convert every line break in `text` to this style. The
    /// presence or absence of a final newline is unchanged, and `Mixed` is
    /// rejected because existing mixed endings are preserved unless a concrete
    /// target is requested.
    pub fn convert(self, text: &str) -> Result<String, CodecError> {
        if self == LineEnding::Mixed {
            return Err(CodecError::CannotConvertToMixed);
        }
        let target = self.as_str();
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut index = 0;
        while index < bytes.len() {
            let skip = match bytes[index] {
                b'\r' if bytes.get(index + 1) == Some(&b'\n') => 2,
                b'\r' | b'\n' => 1,
                _ => {
                    index += 1;
                    continue;
                }
            };
            out.push_str(&text[copied..index]);
            out.push_str(target);
            index += skip;
            copied = index;
        }
        out.push_str(&text[copied..]);
        Ok(out)
    }
}

/// Counts of each line-ending style in a decoded text. Decoding never changes
/// these sequences; this summary only reports them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LineEndingSummary {
    pub lf: usize,
    pub crlf: usize,
    pub cr: usize,
    pub final_newline: bool,
}

impl LineEndingSummary {
    pub fn scan(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut summary = Self::default();
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'\r' if bytes.get(index + 1) == Some(&b'\n') => {
                    summary.crlf += 1;
                    index += 2;
                }
                b'\r' => {
                    summary.cr += 1;
                    index += 1;
                }
                b'\n' => {
                    summary.lf += 1;
                    index += 1;
                }
                _ => index += 1,
            }
        }
        summary.final_newline = matches!(bytes.last(), Some(b'\n') | Some(b'\r'));
        summary
    }

    pub fn total(self) -> usize {
        self.lf + self.crlf + self.cr
    }

    pub fn is_mixed(self) -> bool {
        [self.lf, self.crlf, self.cr]
            .into_iter()
            .filter(|&count| count > 0)
            .count()
            > 1
    }

    /// The detected style, or `Mixed` when more than one style occurs.
    pub fn style(self) -> LineEnding {
        if self.is_mixed() {
            LineEnding::Mixed
        } else if self.crlf > 0 {
            LineEnding::CrLf
        } else if self.cr > 0 {
            LineEnding::Cr
        } else {
            LineEnding::Lf
        }
    }

    /// The most frequent concrete style, or `None` for text with no break.
    pub fn dominant(self) -> Option<LineEnding> {
        let max = self.lf.max(self.crlf).max(self.cr);
        if max == 0 {
            None
        } else if self.crlf == max {
            Some(LineEnding::CrLf)
        } else if self.lf == max {
            Some(LineEnding::Lf)
        } else {
            Some(LineEnding::Cr)
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FileFormat {
    pub encoding: Encoding,
    pub line_ending: LineEnding,
}

impl FileFormat {
    pub fn detect(text: &str, encoding: Encoding) -> Self {
        Self {
            encoding,
            line_ending: LineEnding::detect(text),
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CodecError> {
        Ok(DecodedText::from_bytes(bytes)?.format)
    }

    pub fn has_bom(self) -> bool {
        self.encoding.has_bom()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UnrepresentableChar {
    /// Byte offset in the UTF-8 text passed to `encode`.
    pub byte_offset: usize,
    pub character: char,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodecError {
    InvalidEncoding {
        encoding: Encoding,
        byte_offset: usize,
    },
    UnrepresentableCharacters {
        encoding: Encoding,
        characters: Vec<UnrepresentableChar>,
    },
    RoundTripMismatch {
        encoding: Encoding,
    },
    BomConflict {
        encoding: Encoding,
        detected: Encoding,
    },
    CannotConvertToMixed,
    /// The decoded text contains U+0000. An editable GtkTextBuffer cannot hold
    /// NUL (its UTF-8 validation rejects the insert), so editable loaders must
    /// reject such text instead of dropping or substituting data. This is
    /// checked on decoded text, never on raw bytes: UTF-16 data naturally
    /// contains zero bytes that do not represent U+0000.
    NulCharacter {
        byte_offset: usize,
    },
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::InvalidEncoding {
                encoding,
                byte_offset,
            } => write!(f, "invalid {} data at byte {byte_offset}", encoding.label()),
            CodecError::UnrepresentableCharacters {
                encoding,
                characters,
            } => {
                write!(
                    f,
                    "text cannot be represented in {}: ",
                    encoding.display_name()
                )?;
                for (index, item) in characters.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    write!(
                        f,
                        "{} (U+{:04X}) at byte {}",
                        item.character, item.character as u32, item.byte_offset
                    )?;
                }
                Ok(())
            }
            CodecError::RoundTripMismatch { encoding } => write!(
                f,
                "text cannot be encoded as {} without changing on reopen",
                encoding.display_name()
            ),
            CodecError::BomConflict { encoding, detected } => write!(
                f,
                "{} output would reopen as {} because of its leading bytes",
                encoding.display_name(),
                detected.display_name()
            ),
            CodecError::CannotConvertToMixed => {
                f.write_str("mixed line endings cannot be a conversion target")
            }
            CodecError::NulCharacter { byte_offset } => write!(
                f,
                "decoded text contains a NUL character (U+0000) at byte {byte_offset}, which cannot be shown in the editable editor"
            ),
        }
    }
}

/// Reject decoded text containing U+0000 before it reaches an editable GTK
/// buffer. Only the decoded string is inspected; raw UTF-16 zero bytes are
/// normal data and decode to ordinary characters.
pub fn check_editable_text(text: &str) -> Result<(), CodecError> {
    match text.find('\0') {
        Some(byte_offset) => Err(CodecError::NulCharacter { byte_offset }),
        None => Ok(()),
    }
}

impl std::error::Error for CodecError {}

/// Text decoded from bytes, with its detected encoding and line-ending report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedText {
    /// Without BOM, with every original line ending preserved.
    pub text: String,
    pub format: FileFormat,
    pub line_endings: LineEndingSummary,
}

impl DecodedText {
    /// Decode by BOM detection, defaulting to UTF-8 when no BOM is present.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CodecError> {
        let encoding = Encoding::detect(bytes);
        Self::decode_explicit(bytes, encoding)
    }

    /// Decode with an explicitly selected encoding. BOM variants require their
    /// BOM; other encodings consume all bytes as data.
    pub fn decode_explicit(bytes: &[u8], encoding: Encoding) -> Result<Self, CodecError> {
        let text = encoding.decode(bytes)?;
        let line_endings = LineEndingSummary::scan(&text);
        let format = FileFormat {
            encoding,
            line_ending: line_endings.style(),
        };
        Ok(Self {
            text,
            format,
            line_endings,
        })
    }

    /// Encode `text` with this document's encoding, verifying the round trip.
    pub fn encode(&self, text: &str) -> Result<Vec<u8>, CodecError> {
        self.format.encoding.encode_checked(text)
    }

    /// Re-encode the decoded text exactly; unchanged input yields its bytes.
    pub fn encode_text(&self) -> Result<Vec<u8>, CodecError> {
        self.encode(&self.text)
    }
}

/// Encoded bytes together with the format they were written in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedText {
    pub bytes: Vec<u8>,
    pub format: FileFormat,
    pub line_endings: LineEndingSummary,
}

impl EncodedText {
    pub fn from_text(text: &str, encoding: Encoding) -> Result<Self, CodecError> {
        let bytes = encoding.encode_checked(text)?;
        let line_endings = LineEndingSummary::scan(text);
        let format = FileFormat {
            encoding,
            line_ending: line_endings.style(),
        };
        Ok(Self {
            bytes,
            format,
            line_endings,
        })
    }
}

/// Text converted explicitly from one encoding to another. Line endings are
/// carried over byte for byte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscodedText {
    pub text: String,
    pub bytes: Vec<u8>,
    pub format: FileFormat,
    pub line_endings: LineEndingSummary,
}

pub fn detect_encoding(bytes: &[u8]) -> Encoding {
    Encoding::detect(bytes)
}

pub fn detect_bom(bytes: &[u8]) -> Option<Encoding> {
    Encoding::detect_bom(bytes)
}

pub fn decode(bytes: &[u8]) -> Result<DecodedText, CodecError> {
    DecodedText::from_bytes(bytes)
}

pub fn encode(text: &str, encoding: Encoding) -> Result<EncodedText, CodecError> {
    EncodedText::from_text(text, encoding)
}

/// Explicitly decode `bytes` as `from` and re-encode the same text as `to`.
/// Unrepresentable characters abort the conversion with no output.
pub fn transcode(bytes: &[u8], from: Encoding, to: Encoding) -> Result<TranscodedText, CodecError> {
    let decoded = DecodedText::decode_explicit(bytes, from)?;
    let encoded = EncodedText::from_text(&decoded.text, to)?;
    Ok(TranscodedText {
        text: decoded.text,
        bytes: encoded.bytes,
        format: encoded.format,
        line_endings: decoded.line_endings,
    })
}

pub fn convert_line_endings(text: &str, target: LineEnding) -> Result<String, CodecError> {
    target.convert(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TURKISH_FIXTURE: &str = include_str!("../../../../fixtures/core/turkish_01.txt");
    const LF_FIXTURE: &str = include_str!("../../../../fixtures/core/lf_01.txt");
    const CRLF_FIXTURE: &str = include_str!("../../../../fixtures/core/crlf_01.txt");
    const MIXED_FIXTURE: &str = include_str!("../../../../fixtures/core/mixed_endings_01.txt");

    #[test]
    fn t054_bom_detection_and_utf_round_trips_preserve_exact_bytes() {
        let text = "Türkçe İzmir ğüşıöç 😀\r\nikinci satır\nüçüncü satır";
        for encoding in [
            Encoding::Utf8,
            Encoding::Utf8Bom,
            Encoding::Utf16Le,
            Encoding::Utf16LeBom,
            Encoding::Utf16Be,
            Encoding::Utf16BeBom,
        ] {
            let bytes = encoding.encode_checked(text).unwrap();
            assert_eq!(encoding.decode(&bytes).unwrap(), text, "{encoding:?}");
            assert_eq!(encoding.encode(text).unwrap(), bytes, "{encoding:?}");
            if encoding.has_bom() {
                assert!(bytes.starts_with(encoding.bom()), "{encoding:?}");
                let auto = DecodedText::from_bytes(&bytes).unwrap();
                assert_eq!(auto.format.encoding, encoding);
                assert_eq!(auto.text, text);
                assert_eq!(auto.encode_text().unwrap(), bytes);
            } else {
                // BOM-less variants are explicit choices, never auto-detected
                // as UTF-16 or as a BOM variant.
                let explicit = DecodedText::decode_explicit(&bytes, encoding).unwrap();
                assert_eq!(explicit.text, text);
                assert_eq!(explicit.encode_text().unwrap(), bytes);
            }
        }

        assert_eq!(Encoding::detect(b"\xEF\xBB\xBFhello"), Encoding::Utf8Bom);
        assert_eq!(
            Encoding::detect(&[0xFF, 0xFE, b'A', 0]),
            Encoding::Utf16LeBom
        );
        assert_eq!(
            Encoding::detect(&[0xFE, 0xFF, 0, b'A']),
            Encoding::Utf16BeBom
        );
        assert_eq!(Encoding::detect(b"plain"), Encoding::Utf8);
        assert_eq!(Encoding::detect(b""), Encoding::Utf8);
        assert_eq!(Encoding::detect_bom(b"plain"), None);
        assert_eq!(Encoding::Utf8Bom.encode("").unwrap(), [0xEF, 0xBB, 0xBF]);
        assert_eq!(Encoding::Utf16LeBom.encode("").unwrap(), [0xFF, 0xFE]);
        assert_eq!(Encoding::Utf16BeBom.encode("").unwrap(), [0xFE, 0xFF]);
        let bom_only = DecodedText::from_bytes(&[0xEF, 0xBB, 0xBF]).unwrap();
        assert_eq!(bom_only.text, "");
        assert_eq!(bom_only.format.encoding, Encoding::Utf8Bom);
    }

    #[test]
    fn t054_windows_1254_turkish_round_trip_preserves_bytes_and_endings() {
        let text = "Türkçe Ğğ İı Şş Çç Öö Üü €—\r\nsıcak ılık İstanbul\n";
        let expected = [
            b'T', 0xFC, b'r', b'k', 0xE7, b'e', b' ', 0xD0, 0xF0, b' ', 0xDD, 0xFD, b' ', 0xDE,
            0xFE, b' ', 0xC7, 0xE7, b' ', 0xD6, 0xF6, b' ', 0xDC, 0xFC, b' ', 0x80, 0x97, b'\r',
            b'\n', b's', 0xFD, b'c', b'a', b'k', b' ', 0xFD, b'l', 0xFD, b'k', b' ', 0xDD, b's',
            b't', b'a', b'n', b'b', b'u', b'l', b'\n',
        ];
        let bytes = Encoding::Windows1254.encode(text).unwrap();
        assert_eq!(bytes, expected);
        assert_eq!(Encoding::Windows1254.decode(&bytes).unwrap(), text);
        assert_eq!(
            Encoding::Windows1254.encode_checked(text).unwrap(),
            expected
        );
        let decoded = DecodedText::decode_explicit(&bytes, Encoding::Windows1254).unwrap();
        assert_eq!(decoded.text, text);
        assert_eq!(decoded.format.line_ending, LineEnding::Mixed);
        assert_eq!(decoded.line_endings.crlf, 1);
        assert_eq!(decoded.line_endings.lf, 1);
        assert!(decoded.line_endings.final_newline);
        assert_eq!(decoded.encode_text().unwrap(), expected);

        // The real Turkish fixture is representable in Windows-1254 and is
        // returned byte-for-byte without changing any line ending.
        let fixture_bytes = Encoding::Windows1254.encode(TURKISH_FIXTURE).unwrap();
        assert!(
            fixture_bytes.contains(&0xDD),
            "İ must use Windows-1254 0xDD"
        );
        assert!(
            fixture_bytes.contains(&0xFD),
            "ı must use Windows-1254 0xFD"
        );
        assert!(
            fixture_bytes.contains(&0xD0),
            "Ğ must use Windows-1254 0xD0"
        );
        let fixture = DecodedText::decode_explicit(&fixture_bytes, Encoding::Windows1254).unwrap();
        assert_eq!(fixture.text, TURKISH_FIXTURE);
        assert_eq!(fixture.line_endings.lf, 12);
        assert_eq!(fixture.line_endings.crlf, 0);
        assert!(!fixture.line_endings.final_newline);
        assert_eq!(fixture.encode_text().unwrap(), fixture_bytes);

        // Explicit decoding never strips a foreign BOM: these bytes are the
        // three Windows-1254 characters ï»¿ when Windows-1254 is chosen.
        assert_eq!(
            Encoding::Windows1254.decode(&[0xEF, 0xBB, 0xBF]).unwrap(),
            "ï»¿"
        );
        assert_eq!(Encoding::Windows1254.label(), "windows-1254");
        assert_eq!(
            Encoding::from_label(" CP1254 "),
            Some(Encoding::Windows1254)
        );
        assert_eq!(
            Encoding::from_label("utf16-le-bom"),
            Some(Encoding::Utf16LeBom)
        );
        assert_eq!(Encoding::from_label("UTF-8-SIG"), Some(Encoding::Utf8Bom));
        assert_eq!(Encoding::from_label("latin5"), Some(Encoding::Iso8859_9));
        assert_eq!(Encoding::from_label("nonsense"), None);
    }

    #[test]
    fn t054_explicit_additional_encodings_and_unrepresentable_reporting() {
        // Windows-1252 and ISO-8859-9 are explicit alternatives with their own
        // byte maps, and ISO-8859-1 is the Latin-1 identity map.
        let western = "Café € “quoted” — naïve";
        let western_bytes = Encoding::Windows1252.encode(western).unwrap();
        assert_eq!(
            western_bytes,
            [
                b'C', b'a', b'f', 0xE9, b' ', 0x80, b' ', 0x93, b'q', b'u', b'o', b't', b'e', b'd',
                0x94, b' ', 0x97, b' ', b'n', b'a', 0xEF, b'v', b'e',
            ]
        );
        assert_eq!(
            Encoding::Windows1252.decode(&western_bytes).unwrap(),
            western
        );

        let turkish_bytes = Encoding::Iso8859_9.encode("ĞğİıŞş Türkçe").unwrap();
        assert_eq!(
            turkish_bytes,
            [0xD0, 0xF0, 0xDD, 0xFD, 0xDE, 0xFE, b' ', b'T', 0xFC, b'r', b'k', 0xE7, b'e',]
        );
        assert_eq!(
            Encoding::Iso8859_9.decode(&turkish_bytes).unwrap(),
            "ĞğİıŞş Türkçe"
        );
        // ISO-8859-9 keeps C1 controls while Windows-1254 maps them to
        // punctuation and rejects its five undefined bytes.
        assert_eq!(
            Encoding::Iso8859_9.decode(&[0x80, 0x81]).unwrap(),
            "\u{0080}\u{0081}"
        );
        for byte in [0x81u8, 0x8D, 0x8F, 0x90, 0x9D] {
            assert!(matches!(
                Encoding::Windows1254.decode(&[b'a', byte]),
                Err(CodecError::InvalidEncoding {
                    encoding: Encoding::Windows1254,
                    byte_offset: 1
                })
            ));
            assert!(matches!(
                Encoding::Windows1252.decode(&[byte]),
                Err(CodecError::InvalidEncoding {
                    encoding: Encoding::Windows1252,
                    byte_offset: 0
                })
            ));
        }
        // 0x8E and 0x9E are defined in Windows-1252 (Ž/ž) but are undefined
        // in Windows-1254: strict decoding rejects them and Ž/ž cannot be
        // encoded into Windows-1254.
        for byte in [0x8Eu8, 0x9E] {
            assert!(matches!(
                Encoding::Windows1254.decode(&[byte]),
                Err(CodecError::InvalidEncoding {
                    encoding: Encoding::Windows1254,
                    byte_offset: 0
                })
            ));
        }
        assert_eq!(Encoding::Windows1252.decode(&[0x8E, 0x9E]).unwrap(), "Žž");
        assert_eq!(Encoding::Windows1252.encode("Žž").unwrap(), [0x8E, 0x9E]);
        match Encoding::Windows1254.encode("Žž") {
            Err(CodecError::UnrepresentableCharacters {
                encoding: Encoding::Windows1254,
                characters,
            }) => assert_eq!(
                characters,
                vec![
                    UnrepresentableChar {
                        byte_offset: 0,
                        character: 'Ž',
                    },
                    UnrepresentableChar {
                        byte_offset: 'Ž'.len_utf8(),
                        character: 'ž',
                    },
                ]
            ),
            other => panic!("Ž/ž must be unrepresentable in Windows-1254: {other:?}"),
        }
        assert_eq!(Encoding::Windows1254.decode(&[0x8A, 0x9A]).unwrap(), "Šš");
        assert_eq!(Encoding::Iso8859_1.decode(&[0xE7, 0xFC]).unwrap(), "çü");
        assert_eq!(Encoding::Iso8859_1.encode("çü").unwrap(), [0xE7, 0xFC]);
        assert_eq!(Encoding::Windows1254.decode(&[0xFE]).unwrap(), "ş");
        assert_eq!(Encoding::Windows1252.decode(&[0xFE]).unwrap(), "þ");

        // Unrepresentable characters are all reported with UTF-8 offsets and
        // no output (and therefore no U+FFFD) is produced.
        let emoji_text = "Türkçe 😀 ğ";
        match Encoding::Windows1254.encode(emoji_text) {
            Err(CodecError::UnrepresentableCharacters {
                encoding: Encoding::Windows1254,
                characters,
            }) => {
                assert_eq!(
                    characters,
                    vec![UnrepresentableChar {
                        byte_offset: emoji_text.find('😀').unwrap(),
                        character: '😀',
                    }]
                );
                let message = CodecError::UnrepresentableCharacters {
                    encoding: Encoding::Windows1254,
                    characters,
                }
                .to_string();
                assert!(message.contains("U+1F600"), "{message}");
                assert!(message.contains("byte 9"), "{message}");
            }
            other => panic!("unexpected result: {other:?}"),
        }
        let multiple = "ağİ😀";
        match Encoding::Iso8859_1.encode(multiple) {
            Err(CodecError::UnrepresentableCharacters {
                encoding: Encoding::Iso8859_1,
                characters,
            }) => {
                assert_eq!(
                    characters,
                    vec![
                        UnrepresentableChar {
                            byte_offset: 1,
                            character: 'ğ'
                        },
                        UnrepresentableChar {
                            byte_offset: 3,
                            character: 'İ'
                        },
                        UnrepresentableChar {
                            byte_offset: 5,
                            character: '😀'
                        },
                    ]
                );
            }
            other => panic!("unexpected result: {other:?}"),
        }
        assert!(matches!(
            Encoding::Windows1254.encode("ok \u{FFFD}"),
            Err(CodecError::UnrepresentableCharacters { .. })
        ));
        assert!(Encoding::Windows1254.encode("€").is_ok());
        assert!(matches!(
            Encoding::Iso8859_9.encode("€"),
            Err(CodecError::UnrepresentableCharacters { .. })
        ));

        // Explicit conversion to a single-byte encoding fails as a whole when
        // even one character is unrepresentable.
        let converted = transcode(
            "Türkçe 😀\n".as_bytes(),
            Encoding::Utf8,
            Encoding::Windows1254,
        );
        assert!(matches!(
            converted,
            Err(CodecError::UnrepresentableCharacters { .. })
        ));
        let ok = transcode(
            "Türkçe İstanbul\n".as_bytes(),
            Encoding::Utf8,
            Encoding::Windows1254,
        )
        .unwrap();
        assert_eq!(ok.text, "Türkçe İstanbul\n");
        assert_eq!(ok.format.encoding, Encoding::Windows1254);
        assert_eq!(ok.format.line_ending, LineEnding::Lf);
        assert_eq!(
            Encoding::Windows1254.decode(&ok.bytes).unwrap(),
            "Türkçe İstanbul\n"
        );
    }

    #[test]
    fn t054_mixed_endings_and_missing_final_newline_round_trip() {
        let mixed = LineEndingSummary::scan(MIXED_FIXTURE);
        assert_eq!(mixed.lf, 3);
        assert_eq!(mixed.crlf, 2);
        assert_eq!(mixed.cr, 0);
        assert!(mixed.is_mixed());
        assert!(!mixed.final_newline);
        assert_eq!(mixed.style(), LineEnding::Mixed);
        assert_eq!(LineEnding::detect(MIXED_FIXTURE), LineEnding::Mixed);

        let crlf = LineEndingSummary::scan(CRLF_FIXTURE);
        assert_eq!(crlf.crlf, 4);
        assert_eq!(crlf.lf, 0);
        assert_eq!(crlf.cr, 0);
        assert!(!crlf.final_newline);
        assert_eq!(crlf.style(), LineEnding::CrLf);

        let lf = LineEndingSummary::scan(LF_FIXTURE);
        assert_eq!(lf.lf, 4);
        assert_eq!(lf.crlf, 0);
        assert_eq!(lf.cr, 0);
        assert!(!lf.final_newline);
        assert_eq!(lf.style(), LineEnding::Lf);

        for (name, text, expected) in [
            ("turkish", TURKISH_FIXTURE, LineEnding::Lf),
            ("lf", LF_FIXTURE, LineEnding::Lf),
            ("crlf", CRLF_FIXTURE, LineEnding::CrLf),
            ("mixed", MIXED_FIXTURE, LineEnding::Mixed),
            ("no_final_lf", "a\nb", LineEnding::Lf),
            ("no_final_crlf", "a\r\nb", LineEnding::CrLf),
            ("cr", "a\rb\r", LineEnding::Cr),
            ("empty", "", LineEnding::Lf),
        ] {
            for encoding in [
                Encoding::Utf8,
                Encoding::Utf8Bom,
                Encoding::Utf16Le,
                Encoding::Utf16LeBom,
                Encoding::Utf16Be,
                Encoding::Utf16BeBom,
            ] {
                let bytes = encoding.encode_checked(text).unwrap();
                let decoded = if encoding.has_bom() {
                    DecodedText::from_bytes(&bytes).unwrap()
                } else {
                    DecodedText::decode_explicit(&bytes, encoding).unwrap()
                };
                assert_eq!(decoded.text, text, "{name}/{encoding:?}");
                assert_eq!(decoded.format.encoding, encoding, "{name}");
                assert_eq!(decoded.format.line_ending, expected, "{name}");
                assert_eq!(decoded.encode_text().unwrap(), bytes, "{name}/{encoding:?}");
            }
        }

        // ASCII-only fixtures and the Turkish fixture in Turkish single-byte
        // encodings keep all endings and the missing final newline too.
        for (name, text, expected) in [
            ("lf", LF_FIXTURE, LineEnding::Lf),
            ("crlf", CRLF_FIXTURE, LineEnding::CrLf),
            ("mixed", MIXED_FIXTURE, LineEnding::Mixed),
            ("no_final", "a\r\nb\nc", LineEnding::Mixed),
        ] {
            for encoding in [
                Encoding::Windows1254,
                Encoding::Windows1252,
                Encoding::Iso8859_9,
                Encoding::Iso8859_1,
            ] {
                let bytes = encoding.encode_checked(text).unwrap();
                let decoded = DecodedText::decode_explicit(&bytes, encoding).unwrap();
                assert_eq!(decoded.text, text, "{name}/{encoding:?}");
                assert_eq!(decoded.format.line_ending, expected, "{name}/{encoding:?}");
                assert_eq!(decoded.encode_text().unwrap(), bytes);
            }
        }
        let bytes = Encoding::Windows1254
            .encode_checked(TURKISH_FIXTURE)
            .unwrap();
        let decoded = DecodedText::decode_explicit(&bytes, Encoding::Windows1254).unwrap();
        assert_eq!(decoded.text, TURKISH_FIXTURE);
        assert_eq!(decoded.format.line_ending, LineEnding::Lf);
        assert!(!decoded.line_endings.final_newline);
        assert_eq!(decoded.encode_text().unwrap(), bytes);

        // ISO-8859-9 covers the Turkish letters too, but its 0x80..0x9F range
        // is C1 control data, so the fixture's em dash must be replaced before
        // it can be represented without silent substitution.
        let without_dash = TURKISH_FIXTURE.replace('\u{2014}', "-");
        let iso_bytes = Encoding::Iso8859_9.encode_checked(&without_dash).unwrap();
        let iso_decoded = DecodedText::decode_explicit(&iso_bytes, Encoding::Iso8859_9).unwrap();
        assert_eq!(iso_decoded.text, without_dash);
        assert_eq!(iso_decoded.format.line_ending, LineEnding::Lf);
        assert!(!iso_decoded.line_endings.final_newline);
        assert_eq!(iso_decoded.encode_text().unwrap(), iso_bytes);

        // Explicit conversion changes only the requested target sequence and
        // never adds or removes a final newline. Mixed remains preserved by
        // default and is rejected as a conversion target.
        let unconverted = DecodedText::from_bytes(MIXED_FIXTURE.as_bytes()).unwrap();
        assert_eq!(unconverted.text, MIXED_FIXTURE);
        assert_eq!(unconverted.format.line_ending, LineEnding::Mixed);
        assert_eq!(unconverted.encode_text().unwrap(), MIXED_FIXTURE.as_bytes());
        let to_crlf = convert_line_endings(MIXED_FIXTURE, LineEnding::CrLf).unwrap();
        assert_eq!(LineEnding::detect(&to_crlf), LineEnding::CrLf);
        assert!(
            !to_crlf.ends_with("\r\n"),
            "final newline must not be added"
        );
        assert_eq!(
            convert_line_endings(&to_crlf, LineEnding::Lf).unwrap(),
            MIXED_FIXTURE.replace("\r\n", "\n")
        );
        assert_eq!(
            convert_line_endings("a\rb\r", LineEnding::CrLf).unwrap(),
            "a\r\nb\r\n"
        );
        assert_eq!(
            convert_line_endings("a\r\nb\r\n", LineEnding::Cr).unwrap(),
            "a\rb\r"
        );
        assert_eq!(
            convert_line_endings("one\ntwo", LineEnding::CrLf).unwrap(),
            "one\r\ntwo"
        );
        assert_eq!(
            convert_line_endings(MIXED_FIXTURE, LineEnding::Mixed),
            Err(CodecError::CannotConvertToMixed)
        );
        assert_eq!(LineEnding::from_label("crlf"), Some(LineEnding::CrLf));
        assert_eq!(LineEnding::Mixed.as_str(), "\n");
        assert_eq!(LineEnding::CrLf.as_str(), "\r\n");
    }

    #[test]
    fn t054_malformed_input_and_ambiguous_bom_are_rejected_without_replacement() {
        assert_eq!(
            Encoding::Utf8.decode(b"ok\xFFno"),
            Err(CodecError::InvalidEncoding {
                encoding: Encoding::Utf8,
                byte_offset: 2
            })
        );
        assert_eq!(
            Encoding::Utf8Bom.decode(b"\xEF\xBB\xBFx\xFF"),
            Err(CodecError::InvalidEncoding {
                encoding: Encoding::Utf8Bom,
                byte_offset: 4
            })
        );
        assert_eq!(
            Encoding::Utf8Bom.decode(b"no bom"),
            Err(CodecError::InvalidEncoding {
                encoding: Encoding::Utf8Bom,
                byte_offset: 0
            })
        );
        assert_eq!(
            Encoding::Utf16LeBom.decode(&[0xFF, 0xFE, 0x41, 0x00, 0x00, 0xD8, 0x41, 0x00]),
            Err(CodecError::InvalidEncoding {
                encoding: Encoding::Utf16LeBom,
                byte_offset: 4
            })
        );
        assert_eq!(
            Encoding::Utf16LeBom.decode(&[0xFF, 0xFE, 0x00, 0xDC]),
            Err(CodecError::InvalidEncoding {
                encoding: Encoding::Utf16LeBom,
                byte_offset: 2
            })
        );
        assert_eq!(
            Encoding::Utf16BeBom.decode(&[0xFE, 0xFF, 0x00]),
            Err(CodecError::InvalidEncoding {
                encoding: Encoding::Utf16BeBom,
                byte_offset: 2
            })
        );
        assert_eq!(
            Encoding::Utf16Le.decode(&[0x41]),
            Err(CodecError::InvalidEncoding {
                encoding: Encoding::Utf16Le,
                byte_offset: 0
            })
        );
        assert_eq!(
            Encoding::Utf16Be.decode(&[0xD8, 0x00]),
            Err(CodecError::InvalidEncoding {
                encoding: Encoding::Utf16Be,
                byte_offset: 0
            })
        );
        assert_eq!(
            Encoding::Utf16BeBom.decode(&[0xFE, 0xFF, 0xD8, 0x00]),
            Err(CodecError::InvalidEncoding {
                encoding: Encoding::Utf16BeBom,
                byte_offset: 2
            })
        );

        // No malformed decode returns U+FFFD as a replacement character.
        let malformed: &[(&[u8], Encoding)] = &[
            (b"bad\xC3".as_slice(), Encoding::Utf8),
            (&[0xFF, 0xFE, 0x00, 0xD8][..], Encoding::Utf16LeBom),
            (&[0xA0, 0x81][..], Encoding::Windows1254),
        ];
        for (bytes, encoding) in malformed {
            assert!(encoding.decode(bytes).is_err(), "{encoding:?}");
        }

        // Saving must not silently create a BOM (or a different encoding) on
        // reopen. `encode_checked` returns an error and no bytes.
        assert_eq!(
            Encoding::Utf8.encode_checked("\u{FEFF}plain\n"),
            Err(CodecError::BomConflict {
                encoding: Encoding::Utf8,
                detected: Encoding::Utf8Bom
            })
        );
        assert_eq!(
            Encoding::Utf8.encode("\u{FEFF}plain\n").unwrap(),
            b"\xEF\xBB\xBFplain\n"
        );
        assert_eq!(
            Encoding::Utf16Le.encode_checked("\u{FEFF}A"),
            Err(CodecError::BomConflict {
                encoding: Encoding::Utf16Le,
                detected: Encoding::Utf16LeBom
            })
        );
        // A Windows-1254 document whose bytes begin with the UTF-8 BOM would
        // reopen as UTF-8 BOM, so it is rejected rather than saved silently.
        assert_eq!(
            Encoding::Windows1254.encode_checked("ï»¿data"),
            Err(CodecError::BomConflict {
                encoding: Encoding::Windows1254,
                detected: Encoding::Utf8Bom
            })
        );
        // A real BOM-bearing UTF-8 document can hold a literal U+FEFF after
        // its BOM and still round-trip exactly.
        let doubled = Encoding::Utf8Bom.encode_checked("\u{FEFF}x").unwrap();
        assert_eq!(doubled, [0xEF, 0xBB, 0xBF, 0xEF, 0xBB, 0xBF, b'x']);
        let reopened = DecodedText::from_bytes(&doubled).unwrap();
        assert_eq!(reopened.text, "\u{FEFF}x");
        assert_eq!(reopened.format.encoding, Encoding::Utf8Bom);
        assert_eq!(reopened.encode_text().unwrap(), doubled);

        // Explicit format decoding is available without any BOM inference.
        let format = FileFormat::from_bytes(&[0xFF, 0xFE, b'A', 0, b'\r', 0, b'\n', 0]).unwrap();
        assert_eq!(format.encoding, Encoding::Utf16LeBom);
        assert_eq!(format.line_ending, LineEnding::CrLf);
        assert!(format.has_bom());
        let encoded = EncodedText::from_text("A\r\n", Encoding::Utf16LeBom).unwrap();
        assert_eq!(encoded.bytes, [0xFF, 0xFE, b'A', 0, b'\r', 0, b'\n', 0]);
        assert_eq!(encoded.format.line_ending, LineEnding::CrLf);
        assert!(encoded.line_endings.final_newline);
    }
}
