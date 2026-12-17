//! Self-validating on-disk record for one draft revision.
//!
//! Layout (all integers little-endian):
//!
//! ```text
//! magic        b"RustPadDraftV1\n"
//! id           u128
//! revision     u64   journal revision (file name)
//! source       u64   editor revision the text was taken from
//! created_ms   u64   wall clock, milliseconds since the Unix epoch
//! origin       u8 tag, then u64 length + raw OS path bytes when tag = 1
//! title        u64 length + UTF-8
//! encoding     u8 tag, then u64 length + UTF-8 label when tag = 1
//! base         u8 tag, then u64 length + u64 mtime (ns) when tag = 1
//! text         u64 length + UTF-8
//! [disk enc]   optional (v0.4): u8 tag, then u64 length + UTF-8 label when
//!              tag = 1. Absent in older records, which decode unchanged.
//! crc32        u32   IEEE CRC of every byte above
//! end          b"\nEND"
//! ```
//!
//! A record that was cut short, extended or altered fails to decode, so a
//! torn file can never be mistaken for a confirmed revision.

use std::path::{Path, PathBuf};

use super::{BaseFingerprint, DraftId, DraftMeta, DraftSnapshot, JournalRevision};

pub(crate) const MAGIC: &[u8] = b"RustPadDraftV1\n";
pub(crate) const END: &[u8] = b"\nEND";
const TRAILER: usize = 4 + END.len();

/// Borrowed fields of a record about to be written.
pub(crate) struct RecordRef<'a> {
    pub id: DraftId,
    pub revision: JournalRevision,
    pub source_revision: u64,
    pub created_ms: u64,
    pub meta: &'a DraftMeta,
    pub text: &'a str,
}

pub(crate) fn encode(record: &RecordRef<'_>) -> Vec<u8> {
    let meta = record.meta;
    let mut out = Vec::with_capacity(record.text.len() + meta.title.len() + 160);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&record.id.0.to_le_bytes());
    put_u64(&mut out, record.revision.0);
    put_u64(&mut out, record.source_revision);
    put_u64(&mut out, record.created_ms);
    let origin = meta.origin.as_deref().map(path_to_bytes);
    put_opt(&mut out, origin.as_deref());
    put_bytes(&mut out, meta.title.as_bytes());
    put_opt(&mut out, meta.encoding.as_deref().map(str::as_bytes));
    match meta.base {
        Some(base) => {
            out.push(1);
            put_u64(&mut out, base.len);
            put_u64(&mut out, base.modified_ns);
        }
        None => out.push(0),
    }
    put_bytes(&mut out, record.text.as_bytes());
    // Only written when known, so records without it keep the v0.3 layout.
    if let Some(disk) = meta.disk_encoding.as_deref() {
        put_opt(&mut out, Some(disk.as_bytes()));
    }
    let crc = crc32(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(END);
    out
}

pub(crate) fn decode(data: &[u8]) -> Result<DraftSnapshot, String> {
    if data.len() < MAGIC.len() + TRAILER || !data.starts_with(MAGIC) {
        return Err("missing draft header".into());
    }
    if !data.ends_with(END) {
        return Err("missing end marker (partial write)".into());
    }
    let body_end = data.len() - TRAILER;
    let mut stored = [0u8; 4];
    stored.copy_from_slice(&data[body_end..body_end + 4]);
    if crc32(&data[..body_end]) != u32::from_le_bytes(stored) {
        return Err("checksum mismatch".into());
    }
    let mut r = Reader {
        data: &data[..body_end],
        pos: MAGIC.len(),
    };
    let mut id = [0u8; 16];
    id.copy_from_slice(r.take(16)?);
    let id = DraftId(u128::from_le_bytes(id));
    let revision = JournalRevision(r.u64()?);
    let source_revision = r.u64()?;
    let created_ms = r.u64()?;
    let origin = r.opt_bytes()?.map(|bytes| path_from_bytes(&bytes));
    let title = utf8(r.bytes()?, "title")?;
    let encoding = r
        .opt_bytes()?
        .map(|bytes| utf8(bytes, "encoding"))
        .transpose()?;
    let base = match r.u8()? {
        0 => None,
        1 => Some(BaseFingerprint {
            len: r.u64()?,
            modified_ns: r.u64()?,
        }),
        tag => return Err(format!("invalid base tag {tag}")),
    };
    let text = utf8(r.bytes()?, "text")?;
    let disk_encoding = if r.pos < r.data.len() {
        r.opt_bytes()?
            .map(|bytes| utf8(bytes, "disk encoding"))
            .transpose()?
    } else {
        None
    };
    if r.pos != r.data.len() {
        return Err("trailing data in draft record".into());
    }
    Ok(DraftSnapshot {
        id,
        revision,
        source_revision,
        created_ms,
        meta: DraftMeta {
            origin,
            title,
            encoding,
            base,
            disk_encoding,
        },
        text,
    })
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

/// IEEE 802.3 CRC-32.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &byte in data {
        c = CRC_TABLE[((c ^ byte as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

/// 64-bit FNV-1a, used together with CRC-32 to detect unchanged text.
pub(crate) fn fnv1a64(data: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in data {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u64(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn put_opt(out: &mut Vec<u8>, bytes: Option<&[u8]>) {
    match bytes {
        Some(bytes) => {
            out.push(1);
            put_bytes(out, bytes);
        }
        None => out.push(0),
    }
}

fn utf8(bytes: Vec<u8>, field: &str) -> Result<String, String> {
    String::from_utf8(bytes).map_err(|_| format!("{field} is not valid UTF-8"))
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.data.len())
            .ok_or_else(|| "truncated draft record".to_string())?;
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u64(&mut self) -> Result<u64, String> {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(buf))
    }

    fn bytes(&mut self) -> Result<Vec<u8>, String> {
        let len = usize::try_from(self.u64()?).map_err(|_| "field too large".to_string())?;
        Ok(self.take(len)?.to_vec())
    }

    fn opt_bytes(&mut self) -> Result<Option<Vec<u8>>, String> {
        match self.u8()? {
            0 => Ok(None),
            1 => self.bytes().map(Some),
            tag => Err(format!("invalid optional tag {tag}")),
        }
    }
}

#[cfg(unix)]
fn path_to_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn path_to_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().into_owned().into_bytes()
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}
