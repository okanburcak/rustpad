//! Real filesystem storage (T009).
//!
//! * `LocalFiles` implements `FileStore`. Files without a BOM are opened as
//!   UTF-8; undecodable input is rejected and nothing is written.
//! * Saving never truncates the original in place. Bytes go to a temporary
//!   file in the same directory, which is flushed, given the original
//!   permissions and then renamed over the target. Any failure removes the
//!   temporary file and leaves the original untouched.
//! * Read-only targets are refused instead of being replaced behind the
//!   user's back. Saving through a symlink replaces the file it points to.
//! * `LocalFiles::create` writes a file that must not exist yet (no-replace).
//! * `FileState` tracks path, format and the last saved text of one document.
//!   It only becomes clean after a successful save, so a failed save keeps the
//!   document dirty.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use crate::watch::FileIdentity;
use crate::{FileFormat, FileStore, LineEnding, LoadedText, StorageError};

/// The real filesystem.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalFiles;

impl LocalFiles {
    pub fn new() -> Self {
        Self
    }

    /// Write a new file. Fails with `AlreadyExists` instead of replacing an
    /// existing file or symlink.
    pub fn create(&self, path: &Path, text: &str, format: FileFormat) -> Result<(), StorageError> {
        let bytes = encode_checked(text, format)?;
        write_new(path, &bytes, |file, bytes| file.write_all(bytes))
    }
}

impl FileStore for LocalFiles {
    fn is_local_filesystem(&self) -> bool {
        true
    }

    fn load(&self, path: &Path) -> Result<LoadedText, StorageError> {
        let meta = fs::metadata(path)?;
        if !meta.is_file() {
            return Err(not_a_file(path).into());
        }
        let bytes = fs::read(path)?;
        LoadedText::from_bytes(&bytes)
    }

    fn save(&self, path: &Path, text: &str, format: FileFormat) -> Result<(), StorageError> {
        let bytes = encode_checked(text, format)?;
        replace(path, &bytes, |file, bytes| file.write_all(bytes))
    }

    fn load_bytes(&self, path: &Path) -> Result<Vec<u8>, StorageError> {
        read_exact(path)
    }
}

/// Encode `text` and make sure reopening the bytes yields exactly the same
/// text and encoding. Rejects, for example, text that starts with U+FEFF in a
/// file saved without a BOM, which would silently change on reopen.
pub fn encode_checked(text: &str, format: FileFormat) -> Result<Vec<u8>, StorageError> {
    let bytes = format.encoding.encode(text);
    let reopened = LoadedText::from_bytes(&bytes)?;
    if reopened.format.encoding != format.encoding || reopened.text != text {
        return Err(StorageError::InvalidEncoding {
            encoding: format.encoding,
            byte_offset: 0,
        });
    }
    Ok(bytes)
}

/// Path, format and last saved text of one document. Untitled documents have
/// no path and an empty saved text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileState {
    path: Option<PathBuf>,
    format: FileFormat,
    saved_text: String,
}

impl FileState {
    pub fn untitled() -> Self {
        Self::default()
    }

    /// Load `path`. Returns the state and the text for the editor (no BOM,
    /// original line endings).
    pub fn open(store: &dyn FileStore, path: &Path) -> Result<(Self, String), StorageError> {
        let loaded = store.load(path)?;
        let state = Self {
            path: Some(path.to_path_buf()),
            format: loaded.format,
            saved_text: loaded.text.clone(),
        };
        Ok((state, loaded.text))
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn format(&self) -> FileFormat {
        self.format
    }

    pub fn saved_text(&self) -> &str {
        &self.saved_text
    }

    /// Adopt a path, saved text and legacy format after a save performed
    /// through the codec-aware application layer. No file is written here.
    pub fn adopt_saved(&mut self, path: Option<&Path>, text: &str, format: FileFormat) {
        self.path = path.map(Path::to_path_buf);
        self.format = format;
        self.saved_text = text.to_owned();
    }

    pub fn is_dirty(&self, text: &str) -> bool {
        text != self.saved_text
    }

    /// Save to the current path. Untitled documents need `save_as`. On error
    /// nothing changes, so the document stays dirty.
    pub fn save(&mut self, store: &dyn FileStore, text: &str) -> Result<(), StorageError> {
        let path = self.path.clone().ok_or_else(|| {
            StorageError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the document has no file name yet; use Save As",
            ))
        })?;
        self.save_as(store, &path, text)
    }

    /// Save to `path` and adopt it on success. The BOM/encoding is kept.
    pub fn save_as(
        &mut self,
        store: &dyn FileStore,
        path: &Path,
        text: &str,
    ) -> Result<(), StorageError> {
        let format = FileFormat {
            encoding: self.format.encoding,
            line_ending: LineEnding::detect(text),
        };
        store.save(path, text, format)?;
        self.path = Some(path.to_path_buf());
        self.format = format;
        self.saved_text = text.to_owned();
        Ok(())
    }
}

/// Whether `path` is an existing file marked read-only. Missing paths are not
/// reported as read-only so a fresh Save As can create them.
pub fn is_read_only(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().readonly())
        .unwrap_or(false)
}

/// Read the exact bytes of a regular file without decoding them.
pub fn read_exact(path: &Path) -> Result<Vec<u8>, StorageError> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(not_a_file(path).into());
    }
    Ok(fs::read(path)?)
}

/// Result of reading a regular file with a byte limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoundedRead {
    /// The complete file contents, at most the requested limit in length.
    Bytes(Vec<u8>),
    /// The file was larger than the limit; contains the observed length (at
    /// least `limit + 1`, or the descriptor length when it is available).
    TooLarge(u64),
}

/// Read the exact bytes of a regular file without decoding them, refusing
/// files larger than `limit`.
///
/// The path is opened non-blocking and only the opened descriptor is inspected
/// and read, so an atomic replacement cannot mix one file's metadata with
/// another file's bytes. At most `limit + 1` bytes are ever read from the
/// descriptor, even if the file grows while it is being read.
pub fn read_exact_bounded(path: &Path, limit: u64) -> Result<BoundedRead, StorageError> {
    let (mut file, meta) = open_regular_nonblocking(path)?;
    if meta.len() > limit {
        return Ok(BoundedRead::TooLarge(meta.len()));
    }
    let max_bytes = limit.saturating_add(1);
    let initial_capacity = meta.len().min(1024 * 1024) as usize;
    let mut bytes = Vec::with_capacity(initial_capacity);
    (&mut file).take(max_bytes).read_to_end(&mut bytes)?;
    let len = bytes.len() as u64;
    if len > limit {
        return Ok(BoundedRead::TooLarge(observed_oversized_length(&file, len)));
    }
    Ok(BoundedRead::Bytes(bytes))
}

/// Descriptor metadata for a regular file, captured without reading its
/// contents. Used by pre-write checks that must refuse huge targets without
/// loading them into memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    pub modified: Option<SystemTime>,
    pub changed: Option<(i64, i64)>,
    pub identity: Option<FileIdentity>,
}

impl FileStamp {
    pub fn of_metadata(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        let (changed, identity) = {
            use std::os::unix::fs::MetadataExt;
            (
                Some((meta.ctime(), meta.ctime_nsec())),
                Some(FileIdentity {
                    device: meta.dev(),
                    inode: meta.ino(),
                }),
            )
        };
        #[cfg(not(unix))]
        let (changed, identity) = (None, None);
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            changed,
            identity,
        }
    }
}

/// Inspect `path` through a non-blocking regular-file descriptor and return
/// its metadata stamp. No file content is read.
pub fn regular_file_stamp(path: &Path) -> Result<FileStamp, StorageError> {
    let (_file, meta) = open_regular_nonblocking(path)?;
    Ok(FileStamp::of_metadata(&meta))
}

/// Open a path read-only with `O_NONBLOCK` and inspect the opened descriptor.
///
/// Checking the pathname with `metadata` before reading can race with an
/// atomic swap that replaces a regular file with a FIFO: opening the FIFO
/// without `O_NONBLOCK` would then block the UI. Inspecting the descriptor
/// after a non-blocking open closes that race; non-regular files are rejected.
pub(crate) fn open_regular_nonblocking(path: &Path) -> io::Result<(File, fs::Metadata)> {
    let file = open_nonblocking(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(not_a_file(path));
    }
    Ok((file, meta))
}

fn open_nonblocking(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        const O_NONBLOCK: i32 = 0x0004;
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        )))]
        const O_NONBLOCK: i32 = 0;

        options.custom_flags(O_NONBLOCK);
    }
    options.open(path)
}

/// Report the descriptor's current length when available, never less than the
/// size already observed during a bounded check.
pub(crate) fn observed_oversized_length(file: &File, at_least: u64) -> u64 {
    file.metadata()
        .map(|meta| meta.len())
        .unwrap_or(at_least)
        .max(at_least)
}

/// Atomically replace (or create) `path` with exact bytes, using the same
/// permission checks and temporary-file/rename guarantees as `FileStore::save`.
pub fn write_exact(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    replace(path, bytes, |file, bytes| file.write_all(bytes))
}

fn not_a_file(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} is not a regular file", path.display()),
    )
}

/// Saving through a symlink updates the file it points to and keeps the link.
fn resolve_target(path: &Path) -> PathBuf {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn check_writable(target: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if !meta.is_file() {
        return Err(not_a_file(target));
    }
    if meta.permissions().readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is read-only", target.display()),
        ));
    }
    // Opening for writing without truncation checks access for this user and
    // does not modify the file.
    OpenOptions::new().write(true).open(target).map(drop)
}

fn create_temp(dir: &Path, target: &Path, private: bool) -> io::Result<(PathBuf, File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let base = target
        .file_name()
        .filter(|n| n.len() <= 160)
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| OsString::from("file"));
    loop {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut name = OsString::from(".");
        name.push(&base);
        name.push(format!(".rustpad-{}-{n}.tmp", std::process::id()));
        let temp = dir.join(name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Existing files get their own permissions before the rename;
            // new files get the usual umask-filtered default.
            options.mode(if private { 0o600 } else { 0o666 });
        }
        #[cfg(not(unix))]
        let _ = private;
        match options.open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

fn sync_dir(dir: &Path) {
    // Best effort: the rename already succeeded, some filesystems refuse this.
    let _ = File::open(dir).and_then(|handle| handle.sync_all());
}

/// Atomically replace (or create) `path` with bytes written by `fill`.
pub fn replace<W>(path: &Path, bytes: &[u8], fill: W) -> Result<(), StorageError>
where
    W: FnOnce(&mut File, &[u8]) -> io::Result<()>,
{
    let target = resolve_target(path);
    let existing = match fs::metadata(&target) {
        Ok(meta) => Some(meta),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if let Some(meta) = &existing {
        check_writable(&target, meta)?;
    }
    let dir = parent_dir(&target);
    let (temp, mut file) = create_temp(dir, &target, existing.is_some())?;
    let outcome = fill(&mut file, bytes)
        .and_then(|()| match &existing {
            Some(meta) => file.set_permissions(meta.permissions()),
            None => Ok(()),
        })
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = outcome.and_then(|()| fs::rename(&temp, &target)) {
        let _ = fs::remove_file(&temp);
        return Err(e.into());
    }
    sync_dir(dir);
    Ok(())
}

/// Create `path` with bytes written by `fill`, never replacing anything.
fn write_new<W>(path: &Path, bytes: &[u8], fill: W) -> Result<(), StorageError>
where
    W: FnOnce(&mut File, &[u8]) -> io::Result<()>,
{
    if fs::symlink_metadata(path).is_ok() {
        let message = format!("{} already exists", path.display());
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, message).into());
    }
    let dir = parent_dir(path);
    let (temp, mut file) = create_temp(dir, path, false)?;
    let outcome = fill(&mut file, bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = outcome {
        let _ = fs::remove_file(&temp);
        return Err(e.into());
    }
    // A hard link publishes the complete file and fails if `path` appeared.
    let linked = fs::hard_link(&temp, path);
    let _ = fs::remove_file(&temp);
    match linked {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e.into()),
        // Filesystems without hard links: exclusive create, written directly.
        Err(_) => {
            let mut direct = OpenOptions::new().write(true).create_new(true).open(path)?;
            if let Err(e) = direct.write_all(bytes).and_then(|()| direct.sync_all()) {
                drop(direct);
                let _ = fs::remove_file(path);
                return Err(e.into());
            }
        }
    }
    sync_dir(dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Encoding;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t009-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        fn entries(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Uses the real replacement path but the writer fails part-way, like a
    /// full disk.
    struct FailingWrites {
        after: usize,
    }

    impl FileStore for FailingWrites {
        fn load(&self, path: &Path) -> Result<LoadedText, StorageError> {
            LocalFiles.load(path)
        }

        fn save(&self, path: &Path, text: &str, format: FileFormat) -> Result<(), StorageError> {
            let bytes = encode_checked(text, format)?;
            replace(path, &bytes, |file, bytes| {
                file.write_all(&bytes[..self.after.min(bytes.len())])?;
                Err(io::Error::other("simulated: no space left on device"))
            })
        }
    }

    #[test]
    fn t009_unchanged_files_round_trip_byte_for_byte() {
        let scratch = Scratch::new("roundtrip");
        let cases: Vec<(&str, Vec<u8>, Encoding, LineEnding)> = vec![
            (
                "lf",
                b"{\"a\": 1}\n\"b\"\n".to_vec(),
                Encoding::Utf8,
                LineEnding::Lf,
            ),
            (
                "crlf",
                b"line 1\r\nline 2\r\n".to_vec(),
                Encoding::Utf8,
                LineEnding::CrLf,
            ),
            (
                "bom",
                b"\xEF\xBB\xBF<\xC3\xB6/>\r\n".to_vec(),
                Encoding::Utf8Bom,
                LineEnding::CrLf,
            ),
            (
                "no_final_newline",
                b"a\nb".to_vec(),
                Encoding::Utf8,
                LineEnding::Lf,
            ),
            ("cr", b"a\rb\r".to_vec(), Encoding::Utf8, LineEnding::Cr),
            (
                "mixed",
                b"a\rb\nc\r\nd".to_vec(),
                Encoding::Utf8,
                LineEnding::Mixed,
            ),
            ("empty", Vec::new(), Encoding::Utf8, LineEnding::Lf),
            (
                "bom_only",
                b"\xEF\xBB\xBF".to_vec(),
                Encoding::Utf8Bom,
                LineEnding::Lf,
            ),
            (
                "utf16",
                Encoding::Utf16LeBom.encode("İ😀\r\nx"),
                Encoding::Utf16LeBom,
                LineEnding::CrLf,
            ),
        ];
        for (name, raw, encoding, ending) in cases {
            let path = scratch.path(name);
            fs::write(&path, &raw).unwrap();
            let (mut state, text) = FileState::open(&LocalFiles, &path).unwrap();
            assert!(
                !text.starts_with('\u{FEFF}'),
                "{name}: BOM leaked into text"
            );
            assert_eq!(state.format().encoding, encoding, "{name}");
            assert_eq!(state.format().line_ending, ending, "{name}");
            assert!(!state.is_dirty(&text));
            state.save(&LocalFiles, &text).unwrap();
            assert_eq!(fs::read(&path).unwrap(), raw, "{name}: bytes changed");
            assert!(!state.is_dirty(&text));
        }
        // An edit keeps the BOM and every original line ending.
        let path = scratch.path("bom");
        let (mut state, mut text) = FileState::open(&LocalFiles, &path).unwrap();
        text.insert_str(0, "<a/>\r\n");
        assert!(state.is_dirty(&text));
        state.save(&LocalFiles, &text).unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            b"\xEF\xBB\xBF<a/>\r\n<\xC3\xB6/>\r\n".to_vec()
        );
        assert!(!state.is_dirty(&text));
        // No temporary files are left behind.
        assert!(scratch.entries().iter().all(|n| !n.ends_with(".tmp")));
    }

    #[test]
    fn t009_failed_write_keeps_original_and_document_dirty() {
        let scratch = Scratch::new("failed");
        let path = scratch.path("data.json");
        let original = b"\xEF\xBB\xBF{\r\n  \"keep\": true\r\n}".to_vec();
        fs::write(&path, &original).unwrap();
        let (mut state, text) = FileState::open(&LocalFiles, &path).unwrap();
        let edited = text.replace("true", "false");
        assert!(state.is_dirty(&edited));

        for after in [0, 5, usize::MAX] {
            let err = state
                .save(&FailingWrites { after }, &edited)
                .expect_err("simulated failure must surface");
            assert!(matches!(err, StorageError::Io(_)), "{err:?}");
            assert_eq!(fs::read(&path).unwrap(), original, "original damaged");
            assert!(state.is_dirty(&edited), "failed save marked clean");
            assert_eq!(scratch.entries(), vec!["data.json".to_owned()]);
        }

        // A failed Save As neither creates the file nor adopts the path.
        let other = scratch.path("other.json");
        let failing = FailingWrites { after: 3 };
        assert!(state.save_as(&failing, &other, &edited).is_err());
        assert!(!other.exists());
        assert_eq!(state.path(), Some(path.as_path()));

        state.save(&LocalFiles, &edited).unwrap();
        assert!(!state.is_dirty(&edited));
        assert_eq!(
            fs::read(&path).unwrap(),
            b"\xEF\xBB\xBF{\r\n  \"keep\": false\r\n}".to_vec()
        );
    }

    #[test]
    fn t009_undecodable_input_is_rejected_without_writing() {
        let scratch = Scratch::new("invalid");
        let path = scratch.path("bad.txt");
        fs::write(&path, b"ok\xFFno").unwrap();
        match FileState::open(&LocalFiles, &path) {
            Err(StorageError::InvalidEncoding {
                encoding: Encoding::Utf8,
                byte_offset: 2,
            }) => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read(&path).unwrap(), b"ok\xFFno");
        assert!(LocalFiles.load(&scratch.0).is_err(), "directory opened");

        // Text that would reopen differently (U+FEFF without a BOM) is refused.
        let good = scratch.path("good.txt");
        fs::write(&good, b"plain\n").unwrap();
        let utf8 = FileFormat::default();
        assert!(matches!(
            LocalFiles.save(&good, "\u{FEFF}plain\n", utf8),
            Err(StorageError::InvalidEncoding { .. })
        ));
        assert_eq!(fs::read(&good).unwrap(), b"plain\n");
        let fresh = scratch.path("fresh.txt");
        assert!(LocalFiles.save(&fresh, "\u{FEFF}x", utf8).is_err());
        assert!(LocalFiles.create(&fresh, "\u{FEFF}x", utf8).is_err());
        assert!(!fresh.exists());
        assert_eq!(scratch.entries(), vec!["bad.txt", "good.txt"]);
    }

    #[test]
    fn t009_new_files_save_as_and_untitled_documents() {
        let scratch = Scratch::new("saveas");
        let mut state = FileState::untitled();
        assert!(!state.is_dirty(""));
        let text = "<a>\r\n  <b>Türkçe</b>\r\n</a>";
        assert!(state.is_dirty(text));
        assert!(
            state.save(&LocalFiles, text).is_err(),
            "untitled has no path"
        );
        assert!(state.is_dirty(text));
        assert_eq!(state.path(), None);

        let first = scratch.path("doc.xml");
        state.save_as(&LocalFiles, &first, text).unwrap();
        assert_eq!(fs::read(&first).unwrap(), text.as_bytes());
        assert_eq!(state.path(), Some(first.as_path()));
        assert_eq!(state.format().line_ending, LineEnding::CrLf);
        assert!(!state.is_dirty(text));

        let copy = scratch.path("copy.xml");
        state.save_as(&LocalFiles, &copy, "<c/>").unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"<c/>");
        assert_eq!(fs::read(&first).unwrap(), text.as_bytes());
        assert_eq!(state.path(), Some(copy.as_path()));

        // create() never replaces an existing file.
        let format = FileFormat {
            encoding: Encoding::Utf8Bom,
            line_ending: LineEnding::Lf,
        };
        let err = LocalFiles.create(&first, "x", format).unwrap_err();
        assert!(matches!(&err, StorageError::Io(e) if e.kind() == io::ErrorKind::AlreadyExists));
        assert_eq!(fs::read(&first).unwrap(), text.as_bytes());
        let created = scratch.path("new.json");
        LocalFiles.create(&created, "{}\n", format).unwrap();
        assert_eq!(fs::read(&created).unwrap(), b"\xEF\xBB\xBF{}\n");
        assert_eq!(scratch.entries(), vec!["copy.xml", "doc.xml", "new.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn t009_permissions_symlinks_and_read_only_targets() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let scratch = Scratch::new("perms");
        let path = scratch.path("secret.txt");
        fs::write(&path, b"v1\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        LocalFiles
            .save(&path, "v2\n", FileFormat::default())
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"v2\n");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o640);

        // Saving through a symlink updates the target and keeps the link.
        let link = scratch.path("link.txt");
        symlink(&path, &link).unwrap();
        let (mut state, text) = FileState::open(&LocalFiles, &link).unwrap();
        state.save(&LocalFiles, &format!("{text}v3\n")).unwrap();
        let link_meta = fs::symlink_metadata(&link).unwrap();
        assert!(link_meta.file_type().is_symlink());
        assert_eq!(fs::read(&path).unwrap(), b"v2\nv3\n");

        // Read-only files are refused, left intact, and stay dirty.
        let locked = scratch.path("locked.txt");
        fs::write(&locked, b"locked\n").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o444)).unwrap();
        let (mut state, _) = FileState::open(&LocalFiles, &locked).unwrap();
        match state.save(&LocalFiles, "changed\n") {
            Err(StorageError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::PermissionDenied),
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read(&locked).unwrap(), b"locked\n");
        assert!(state.is_dirty("changed\n"));
        let mode = fs::metadata(&locked).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o444);
        assert!(scratch.entries().iter().all(|n| !n.ends_with(".tmp")));
    }

    #[test]
    fn t009_bounded_read_handles_limits_empty_missing_and_replacement() {
        let scratch = Scratch::new("bounded");
        let path = scratch.path("data.bin");
        let content = b"0123456789";
        fs::write(&path, content).unwrap();

        assert_eq!(
            read_exact_bounded(&path, content.len() as u64).unwrap(),
            BoundedRead::Bytes(content.to_vec())
        );
        assert_eq!(
            read_exact_bounded(&path, content.len() as u64 - 1).unwrap(),
            BoundedRead::TooLarge(content.len() as u64)
        );
        assert_eq!(
            read_exact_bounded(&path, 0).unwrap(),
            BoundedRead::TooLarge(content.len() as u64)
        );
        assert_eq!(
            read_exact_bounded(&path, u64::MAX).unwrap(),
            BoundedRead::Bytes(content.to_vec())
        );

        let empty = scratch.path("empty.bin");
        fs::write(&empty, b"").unwrap();
        assert_eq!(
            read_exact_bounded(&empty, 0).unwrap(),
            BoundedRead::Bytes(Vec::new())
        );

        let missing = scratch.path("missing.bin");
        match read_exact_bounded(&missing, 10) {
            Err(StorageError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::NotFound),
            other => panic!("{other:?}"),
        }
        assert!(read_exact_bounded(&scratch.0, 10).is_err(), "directory");

        // Replacing the path by rename before the read returns the new file's
        // descriptor contents, not a mix with the old file.
        let replacement = scratch.path("data.bin.tmp");
        fs::write(&replacement, b"new").unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(
            read_exact_bounded(&path, 3).unwrap(),
            BoundedRead::Bytes(b"new".to_vec())
        );
        assert_eq!(
            read_exact_bounded(&path, 2).unwrap(),
            BoundedRead::TooLarge(3)
        );
    }

    #[cfg(unix)]
    #[test]
    fn t009_bounded_read_rejects_fifo_without_blocking() {
        let scratch = Scratch::new("bounded-fifo");
        let fifo = scratch.path("stream.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");
        match read_exact_bounded(&fifo, 64) {
            Err(StorageError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::InvalidInput),
            other => panic!("{other:?}"),
        }
    }
}
