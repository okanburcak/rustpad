//! GTK-independent log tailing engine (T061).
//!
//! [`LogFollower`] follows a growing UTF-8 log file with bounded retention.
//! It is deliberately small and dependency-free so it can be tested without a
//! display and driven by the GTK controller in [`super::live`].
//!
//! Key properties:
//!
//! * **Bounded retention** – only the newest `max_lines` lines / `max_bytes`
//!   bytes are retained, on a valid UTF-8 boundary.
//! * **Incremental UTF-8** – a multibyte character split between two writes is
//!   held in `pending_utf8` until the remaining bytes arrive, so a partial
//!   character is never rendered as a broken glyph or replacement character.
//! * **Rotation and truncation** – a file identity change (atomic replace /
//!   rename rotation), a disappearance followed by recreation, a shrink, or a
//!   changed prefix resets the follower from the new file instead of appending
//!   stale bytes or duplicating old lines.
//! * **Cancellable and bounded reads** – new data is read in fixed-size chunks
//!   and [`LogFollower::poll_with`] checks the cancellation callback before each
//!   chunk. Consumed bytes are committed as they are read, so stopping early
//!   and polling again later neither skips nor duplicates data.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Default maximum number of retained lines.
pub const DEFAULT_MAX_LINES: usize = 5_000;
/// Default maximum number of retained bytes (1 MiB).
pub const DEFAULT_MAX_BYTES: usize = 1_000_000;
/// Number of bytes read from the file per iteration. Keeps memory and work
/// bounded even if a log grows by megabytes between polls.
pub const READ_CHUNK: usize = 64 * 1024;

const ANCHOR_LEN: usize = 64;
const VERIFY_LIMIT: u64 = 1024 * 1024;

/// Bounds on how much log text is retained in memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetainLimits {
    /// Maximum number of lines kept. Must be at least 1.
    pub max_lines: usize,
    /// Maximum number of UTF-8 bytes kept. Must be at least 1.
    pub max_bytes: usize,
}

impl RetainLimits {
    pub fn new(max_lines: usize, max_bytes: usize) -> Self {
        Self {
            max_lines: max_lines.max(1),
            max_bytes: max_bytes.max(1),
        }
    }

    fn normalized(self) -> Self {
        Self::new(self.max_lines, self.max_bytes)
    }
}

impl Default for RetainLimits {
    fn default() -> Self {
        Self {
            max_lines: DEFAULT_MAX_LINES,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

/// Why the follower replaced its retained snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowResetReason {
    /// The watched file appeared for the first time after starting while absent.
    Created,
    /// A new file took the path (atomic replace, rename rotation, or removal
    /// followed by creation).
    Rotation,
    /// The file shrank below the bytes already consumed.
    Truncation,
    /// The already-consumed prefix changed in place (for example, truncated
    /// and regrown past the old offset between polls).
    Rewritten,
}

/// Visible change produced by one poll.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FollowUpdate {
    /// Newly decoded text was appended to the retained snapshot. `retained` is
    /// the complete bounded snapshot after the append; `trimmed` is true when
    /// retention dropped old content during this update.
    Append {
        appended: String,
        retained: String,
        trimmed: bool,
    },
    /// The retained snapshot was replaced (rotation, truncation or rewrite).
    Reset {
        reason: FollowResetReason,
        text: String,
    },
}

impl FollowUpdate {
    /// Complete bounded snapshot after this update.
    pub fn text(&self) -> &str {
        match self {
            FollowUpdate::Append { retained, .. } => retained,
            FollowUpdate::Reset { text, .. } => text,
        }
    }

    /// True when the update replaces prior content instead of appending.
    pub fn is_reset(&self) -> bool {
        matches!(self, FollowUpdate::Reset { .. })
    }

    /// Newly decoded bytes, or an empty string for a reset.
    pub fn appended(&self) -> &str {
        match self {
            FollowUpdate::Append { appended, .. } => appended,
            FollowUpdate::Reset { .. } => "",
        }
    }

    /// Reset reason, when this update is a reset.
    pub fn reason(&self) -> Option<FollowResetReason> {
        match self {
            FollowUpdate::Append { .. } => None,
            FollowUpdate::Reset { reason, .. } => Some(*reason),
        }
    }
}

/// Errors from opening or polling a followed log.
#[derive(Debug)]
pub enum FollowError {
    Io(io::Error),
    NotRegularFile(PathBuf),
}

impl fmt::Display for FollowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FollowError::Io(error) => write!(f, "{error}"),
            FollowError::NotRegularFile(path) => {
                write!(f, "{} is not a regular file", path.display())
            }
        }
    }
}

impl std::error::Error for FollowError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FollowError::Io(error) => Some(error),
            FollowError::NotRegularFile(_) => None,
        }
    }
}

impl From<io::Error> for FollowError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(unix)]
fn identity_of(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn identity_of(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

fn fnv_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn fnv(bytes: &[u8]) -> u64 {
    fnv_update(0xcbf2_9ce4_8422_2325u64, bytes)
}

fn line_count(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        let newlines = text.as_bytes().iter().filter(|&&b| b == b'\n').count();
        newlines + usize::from(!text.ends_with('\n'))
    }
}

/// Convert one byte chunk into text, holding a trailing incomplete UTF-8
/// sequence in `pending` until a later write completes it. Definitely invalid
/// bytes are replaced with U+FFFD instead of being held forever.
fn decode_into(pending: &mut Vec<u8>, bytes: &[u8], out: &mut String) {
    if pending.is_empty() {
        decode_slice(bytes, pending, out);
    } else {
        let mut combined = std::mem::take(pending);
        combined.extend_from_slice(bytes);
        decode_slice(&combined, pending, out);
    }
}

fn decode_slice(mut slice: &[u8], pending: &mut Vec<u8>, out: &mut String) {
    while !slice.is_empty() {
        match std::str::from_utf8(slice) {
            Ok(text) => {
                out.push_str(text);
                break;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                if valid > 0 {
                    let text =
                        std::str::from_utf8(&slice[..valid]).expect("valid_up_to is valid UTF-8");
                    out.push_str(text);
                }
                match error.error_len() {
                    Some(invalid_len) => {
                        out.push('\u{FFFD}');
                        slice = &slice[valid + invalid_len..];
                    }
                    None => {
                        // Incomplete but potentially valid trailing sequence.
                        pending.extend_from_slice(&slice[valid..]);
                        break;
                    }
                }
            }
        }
    }
}

/// Incremental bounded follower for one growing log file.
#[derive(Debug)]
pub struct LogFollower {
    path: PathBuf,
    limits: RetainLimits,
    retained: String,
    offset: u64,
    pending_utf8: Vec<u8>,
    anchor: Vec<u8>,
    prefix_digest: Option<u64>,
    identity: Option<(u64, u64)>,
    exists: bool,
    seen: bool,
    modified: Option<SystemTime>,
    retention_trimmed: bool,
}

impl LogFollower {
    /// Open `path` with [`RetainLimits::default`]. A missing file is allowed:
    /// the follower starts empty and reports [`FollowResetReason::Created`] when
    /// the file appears.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, FollowError> {
        Self::open_with_limits(path, RetainLimits::default())
    }

    /// Open `path` with explicit retention bounds.
    pub fn open_with_limits(
        path: impl AsRef<Path>,
        limits: RetainLimits,
    ) -> Result<Self, FollowError> {
        let path = path.as_ref().to_path_buf();
        let mut follower = Self {
            path,
            limits: limits.normalized(),
            retained: String::new(),
            offset: 0,
            pending_utf8: Vec::new(),
            anchor: Vec::new(),
            prefix_digest: None,
            identity: None,
            exists: false,
            seen: false,
            modified: None,
            retention_trimmed: false,
        };
        match fs::metadata(&follower.path) {
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(FollowError::NotRegularFile(follower.path));
                }
                follower.reset_from_meta(&meta)?;
                follower.seen = true;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(follower)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn limits(&self) -> RetainLimits {
        self.limits
    }

    /// Current bounded retained text (always valid UTF-8).
    pub fn text(&self) -> &str {
        &self.retained
    }

    /// Number of lines currently in the retained snapshot.
    pub fn retained_line_count(&self) -> usize {
        line_count(&self.retained)
    }

    /// Bytes consumed from the current file incarnation.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Incomplete UTF-8 bytes held until the next write.
    pub fn pending_utf8_len(&self) -> usize {
        self.pending_utf8.len()
    }

    /// True when retention has dropped at least one older line/byte.
    pub fn retention_trimmed(&self) -> bool {
        self.retention_trimmed
    }

    /// Check the file once. Returns `Ok(None)` when nothing visible changed.
    pub fn poll(&mut self) -> Result<Option<FollowUpdate>, FollowError> {
        self.poll_with(|| false)
    }

    /// Like [`LogFollower::poll`], checking `cancelled` before reading each
    /// bounded chunk. If cancellation interrupts a large append, the bytes read
    /// so far are committed and returned; the next poll continues after them.
    pub fn poll_with<F>(&mut self, mut cancelled: F) -> Result<Option<FollowUpdate>, FollowError>
    where
        F: FnMut() -> bool,
    {
        if cancelled() {
            return Ok(None);
        }

        let meta = match fs::metadata(&self.path) {
            Ok(meta) if meta.is_file() => Some(meta),
            Ok(_) => None,
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let Some(meta) = meta else {
            if self.exists {
                self.exists = false;
                self.identity = None;
                self.pending_utf8.clear();
                self.offset = 0;
                self.anchor.clear();
                self.prefix_digest = None;
                self.modified = None;
            }
            return Ok(None);
        };

        let len = meta.len();
        let identity = identity_of(&meta);

        if !self.exists {
            let reason = if self.seen {
                FollowResetReason::Rotation
            } else {
                FollowResetReason::Created
            };
            self.reset_from_meta(&meta)?;
            return Ok(Some(FollowUpdate::Reset {
                reason,
                text: self.retained.clone(),
            }));
        }

        if self.identity != identity {
            let reason = FollowResetReason::Rotation;
            self.reset_from_meta(&meta)?;
            return Ok(Some(FollowUpdate::Reset {
                reason,
                text: self.retained.clone(),
            }));
        }

        if len < self.offset {
            let reason = FollowResetReason::Truncation;
            self.reset_from_meta(&meta)?;
            return Ok(Some(FollowUpdate::Reset {
                reason,
                text: self.retained.clone(),
            }));
        }

        if len == self.offset {
            let modified = meta.modified().ok();
            let changed_time = modified != self.modified;
            if !self.verify_prefix(changed_time)? {
                let reason = FollowResetReason::Rewritten;
                self.reset_from_meta(&meta)?;
                return Ok(Some(FollowUpdate::Reset {
                    reason,
                    text: self.retained.clone(),
                }));
            }
            self.modified = modified;
            return Ok(None);
        }

        // The file grew. Make sure the already-consumed prefix is untouched
        // before treating the new bytes as an append.
        if !self.verify_prefix(true)? {
            let reason = FollowResetReason::Rewritten;
            self.reset_from_meta(&meta)?;
            return Ok(Some(FollowUpdate::Reset {
                reason,
                text: self.retained.clone(),
            }));
        }

        let mut remaining = len - self.offset;
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(self.offset))?;
        let mut buffer = vec![0_u8; READ_CHUNK];
        let mut appended = String::new();
        let mut trimmed = false;

        while remaining > 0 {
            if cancelled() {
                break;
            }
            let want = usize::try_from(remaining.min(READ_CHUNK as u64)).unwrap_or(READ_CHUNK);
            let read = file.read(&mut buffer[..want])?;
            if read == 0 {
                break;
            }
            let raw = &buffer[..read];
            self.offset += read as u64;
            self.anchor.extend_from_slice(raw);
            if self.anchor.len() > ANCHOR_LEN {
                let excess = self.anchor.len() - ANCHOR_LEN;
                self.anchor.drain(..excess);
            }
            if let Some(digest) = self.prefix_digest.as_mut() {
                *digest = fnv_update(*digest, raw);
            }
            let mut decoded = String::new();
            decode_into(&mut self.pending_utf8, raw, &mut decoded);
            if !decoded.is_empty() {
                appended.push_str(&decoded);
                self.retained.push_str(&decoded);
                if self.trim_retention() {
                    trimmed = true;
                }
            }
            remaining -= read as u64;
        }

        self.modified = meta.modified().ok();
        if appended.is_empty() {
            return Ok(None);
        }
        Ok(Some(FollowUpdate::Append {
            appended,
            retained: self.retained.clone(),
            trimmed,
        }))
    }

    fn reset_from_meta(&mut self, meta: &fs::Metadata) -> Result<(), FollowError> {
        let len = meta.len();
        let max_bytes = self.limits.max_bytes as u64;
        let (raw_start, mut bytes) = if len <= max_bytes {
            (0_u64, read_range(&self.path, 0, len)?)
        } else {
            let start = len - max_bytes;
            // Read a few extra bytes so the first retained character can be
            // aligned to a UTF-8 boundary instead of starting mid-scalar.
            let raw_start = start.saturating_sub(4);
            let want = len - raw_start;
            (raw_start, read_range(&self.path, raw_start, want)?)
        };

        let actual_end = raw_start + bytes.len() as u64;
        let mut skip = 0_usize;
        if raw_start > 0 {
            while skip < bytes.len() && (bytes[skip] & 0xC0) == 0x80 {
                skip += 1;
            }
        }

        self.retained.clear();
        self.pending_utf8.clear();
        let mut decoded = String::new();
        decode_into(&mut self.pending_utf8, &bytes[skip..], &mut decoded);
        self.retained.push_str(&decoded);
        let _ = self.trim_retention();

        self.offset = actual_end;
        self.anchor = if bytes.len() > ANCHOR_LEN {
            bytes[bytes.len() - ANCHOR_LEN..].to_vec()
        } else {
            bytes.clone()
        };
        self.prefix_digest = if raw_start == 0 {
            Some(fnv(&bytes))
        } else {
            None
        };
        bytes.clear();
        self.identity = identity_of(meta);
        self.modified = meta.modified().ok();
        self.exists = true;
        self.seen = true;
        Ok(())
    }

    fn verify_prefix(&self, full_check: bool) -> Result<bool, FollowError> {
        if self.offset == 0 {
            return Ok(true);
        }
        if !self.anchor.is_empty() {
            let start = self.offset - self.anchor.len() as u64;
            let got = read_range(&self.path, start, self.anchor.len() as u64)?;
            if got != self.anchor {
                return Ok(false);
            }
        }
        if let Some(expected) = self
            .prefix_digest
            .filter(|_| full_check && self.offset <= VERIFY_LIMIT)
        {
            let got = read_range(&self.path, 0, self.offset)?;
            if got.len() as u64 != self.offset || fnv(&got) != expected {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn trim_retention(&mut self) -> bool {
        let max_lines = self.limits.max_lines.max(1);
        let max_bytes = self.limits.max_bytes.max(1);
        let mut trimmed = false;

        let count = line_count(&self.retained);
        if count > max_lines {
            let excess = count - max_lines;
            let mut removed = 0_usize;
            let mut cut = 0_usize;
            for (index, &byte) in self.retained.as_bytes().iter().enumerate() {
                if byte == b'\n' {
                    removed += 1;
                    cut = index + 1;
                    if removed == excess {
                        break;
                    }
                }
            }
            if cut > 0 {
                self.retained.drain(..cut);
                trimmed = true;
            }
        }

        if self.retained.len() > max_bytes {
            let mut start = self.retained.len() - max_bytes;
            while start < self.retained.len() && !self.retained.is_char_boundary(start) {
                start += 1;
            }
            if start > 0 {
                self.retained.drain(..start);
                trimmed = true;
            }
        }

        if trimmed {
            self.retention_trimmed = true;
        }
        trimmed
    }
}

fn read_range(path: &Path, start: u64, len: u64) -> Result<Vec<u8>, FollowError> {
    let len = usize::try_from(len).map_err(|_| {
        FollowError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log read length does not fit in memory",
        ))
    })?;
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut buffer = vec![0_u8; len];
    let mut filled = 0_usize;
    while filled < buffer.len() {
        let read = file.read(&mut buffer[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    buffer.truncate(filled);
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t061-stream-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn lines(text: &str) -> Vec<&str> {
        text.lines().collect()
    }

    #[test]
    fn t061_append_rotate_and_truncate_without_duplicates_or_broken_chars() {
        let scratch = Scratch::new("acceptance");
        let path = scratch.path("app.log");
        fs::write(&path, "line one\nline two\n").unwrap();

        let mut follower = LogFollower::open(&path).unwrap();
        assert_eq!(follower.text(), "line one\nline two\n");
        assert_eq!(follower.poll().unwrap(), None);
        assert_eq!(follower.text(), "line one\nline two\n");

        // Plain append appears exactly once and repeated polls stay quiet.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"line three\n").unwrap();
        file.sync_all().unwrap();
        let update = follower.poll().unwrap().expect("append update");
        assert!(!update.is_reset());
        assert_eq!(update.appended(), "line three\n");
        assert_eq!(
            lines(follower.text()),
            ["line one", "line two", "line three"]
        );
        assert_eq!(follower.poll().unwrap(), None);
        assert_eq!(
            lines(follower.text()),
            ["line one", "line two", "line three"]
        );

        // A multibyte character split across two writes must never be shown as
        // a replacement character or a broken scalar.
        let turkish = "İstanbul 🦀\n";
        let bytes = turkish.as_bytes();
        // "İ" is C4 B0. Write only its first byte first.
        file.write_all(&bytes[..1]).unwrap();
        file.sync_all().unwrap();
        assert_eq!(follower.poll().unwrap(), None, "incomplete UTF-8 is held");
        assert!(follower.pending_utf8_len() > 0);
        assert!(!follower.text().contains('\u{FFFD}'));
        assert!(!follower.text().ends_with('İ'));

        // Write up to the middle of the emoji (4-byte scalar F0 9F 98 80).
        let emoji_at = turkish.find('🦀').unwrap();
        file.write_all(&bytes[1..emoji_at + 2]).unwrap();
        file.sync_all().unwrap();
        let partial = follower.poll().unwrap().expect("İ completes");
        assert_eq!(partial.appended(), "İstanbul ");
        assert!(!follower.text().contains('\u{FFFD}'));
        assert!(follower.text().ends_with("İstanbul "));
        assert_eq!(follower.pending_utf8_len(), 2);

        // Finish the emoji and the line.
        file.write_all(&bytes[emoji_at + 2..]).unwrap();
        file.sync_all().unwrap();
        let rest = follower.poll().unwrap().expect("emoji completes");
        assert_eq!(rest.appended(), "🦀\n");
        assert_eq!(
            lines(follower.text()),
            ["line one", "line two", "line three", "İstanbul 🦀"]
        );
        assert_eq!(follower.pending_utf8_len(), 0);
        assert!(!follower.text().contains('\u{FFFD}'));

        // Truncation replaces the stream instead of appending to old content.
        fs::write(&path, "after truncation\n").unwrap();
        let update = follower.poll().unwrap().expect("truncation reset");
        assert_eq!(update.reason(), Some(FollowResetReason::Truncation));
        assert_eq!(follower.text(), "after truncation\n");
        assert_eq!(lines(follower.text()), ["after truncation"]);
        assert_eq!(follower.poll().unwrap(), None);

        // Rotation: rename the active file aside and create a fresh log at the
        // original path. Old content must disappear; new lines appear once.
        fs::rename(&path, scratch.path("app.log.1")).unwrap();
        fs::write(&path, "rotated first\nrotated second\n").unwrap();
        let update = follower.poll().unwrap().expect("rotation reset");
        assert_eq!(update.reason(), Some(FollowResetReason::Rotation));
        assert_eq!(follower.text(), "rotated first\nrotated second\n");
        assert_eq!(lines(follower.text()), ["rotated first", "rotated second"]);

        // A transient disappearance (rename then recreate) is also a rotation.
        fs::rename(&path, scratch.path("app.log.2")).unwrap();
        assert_eq!(follower.poll().unwrap(), None);
        fs::write(&path, "recreated\n").unwrap();
        let update = follower.poll().unwrap().expect("reappearance reset");
        assert_eq!(update.reason(), Some(FollowResetReason::Rotation));
        assert_eq!(follower.text(), "recreated\n");

        // Truncate and regrow past the previous offset between polls.
        let mut append = OpenOptions::new().append(true).open(&path).unwrap();
        append.write_all(b"old tail\n").unwrap();
        append.sync_all().unwrap();
        drop(append);
        assert!(follower.poll().unwrap().is_some());
        assert_eq!(follower.text(), "recreated\nold tail\n");
        fs::write(&path, "completely different longer content\nsecond line\n").unwrap();
        let update = follower.poll().unwrap().expect("rewrite reset");
        assert!(update.is_reset());
        assert_eq!(
            follower.text(),
            "completely different longer content\nsecond line\n"
        );
        assert_eq!(
            lines(follower.text()),
            ["completely different longer content", "second line"]
        );
        assert!(!follower.text().contains("recreated"));
        assert!(!follower.text().contains('\u{FFFD}'));
    }

    #[test]
    fn t061_bounded_retention_and_cancellable_chunked_read() {
        let scratch = Scratch::new("bounded");
        let path = scratch.path("many.log");
        let initial: String = (0..20).map(|i| format!("old {i}\n")).collect();
        fs::write(&path, &initial).unwrap();

        let mut follower =
            LogFollower::open_with_limits(&path, RetainLimits::new(3, 4096)).unwrap();
        assert_eq!(lines(follower.text()), ["old 17", "old 18", "old 19"]);
        assert!(follower.retention_trimmed());

        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"new 0\nnew 1\n").unwrap();
        file.sync_all().unwrap();
        let update = follower.poll().unwrap().unwrap();
        assert!(matches!(update, FollowUpdate::Append { trimmed: true, .. }));
        assert_eq!(lines(follower.text()), ["old 19", "new 0", "new 1"]);
        assert_eq!(follower.retained_line_count(), 3);
        assert!(follower.text().len() <= 4096);

        // Byte retention keeps valid UTF-8 and never cuts a scalar in half.
        let path2 = scratch.path("bytes.log");
        fs::write(&path2, "ş\n").unwrap();
        let mut bytes_follower =
            LogFollower::open_with_limits(&path2, RetainLimits::new(100, 8)).unwrap();
        let mut file2 = OpenOptions::new().append(true).open(&path2).unwrap();
        for i in 0..50 {
            let line = format!("ş{i}\n");
            file2.write_all(line.as_bytes()).unwrap();
        }
        file2.sync_all().unwrap();
        bytes_follower.poll().unwrap().unwrap();
        assert!(bytes_follower.text().len() <= 8);
        assert!(bytes_follower.text().is_char_boundary(0));
        assert!(!bytes_follower.text().contains('\u{FFFD}'));
        assert!(bytes_follower.text().ends_with('\n'));

        // A large append is read in bounded chunks and can be cancelled part
        // way; a later poll resumes after the committed bytes without skipping
        // or duplicating lines.
        let path3 = scratch.path("cancel.log");
        fs::write(&path3, "start\n").unwrap();
        let mut concurrent =
            LogFollower::open_with_limits(&path3, RetainLimits::new(20_000, 2_000_000)).unwrap();
        let mut big = String::from("start\n");
        // Larger than one READ_CHUNK so cancellation can stop between chunks.
        for i in 0..8000 {
            big.push_str(&format!("line-{i:04} 🦀\n"));
        }
        fs::write(&path3, &big).unwrap();
        let mut checks = 0_usize;
        let partial = concurrent
            .poll_with(|| {
                checks += 1;
                checks >= 3
            })
            .unwrap()
            .expect("partial update");
        assert!(partial.appended().len() < big.len() - "start\n".len());
        assert!(concurrent.offset() < big.len() as u64);
        assert!(!concurrent.text().contains('\u{FFFD}'));
        // Finish the append.
        loop {
            match concurrent.poll().unwrap() {
                Some(_) => {}
                None => break,
            }
        }
        assert_eq!(concurrent.text(), big);
        assert_eq!(lines(concurrent.text()).len(), 8001);
        assert!(!concurrent.text().contains('\u{FFFD}'));
        assert_eq!(concurrent.poll().unwrap(), None);
    }
}
