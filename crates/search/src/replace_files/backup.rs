//! Original-byte backups for folder replacements and their restoration.
//!
//! Each apply run that writes anything creates one private directory
//! `rustpad-replace-<seconds>-<pid>-<n>` below `ApplyOptions::backup_root`.
//! It holds one verified copy of the original bytes per replaced file and a
//! `manifest.tsv` (rewritten atomically) mapping backups to their files, so
//! backups stay recoverable after a crash with [`BackupManifest::load`].
//!
//! Manifest format, one tab-separated record per line after a `#` header:
//! `1, backup file name, original length, original hash (hex), written
//! length, written hash (hex), approved path (hex bytes), resolved target
//! (hex bytes)`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{sync_dir, write_atomic, ContentFingerprint};

pub const MANIFEST_FILE: &str = "manifest.tsv";
const MANIFEST_HEADER: &str = "# rustpad folder replace backups v1";

/// One replaced file and its original-byte backup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupEntry {
    /// Approved path (row identifier).
    pub path: PathBuf,
    /// Resolved file that was replaced.
    pub target: PathBuf,
    /// Backup file holding the original bytes.
    pub backup: PathBuf,
    /// Fingerprint of the original bytes (no modification time).
    pub original: ContentFingerprint,
    /// Fingerprint of the bytes the replacement wrote.
    pub written: ContentFingerprint,
}

/// Backups of one apply run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackupManifest {
    /// `None` when nothing was backed up (no directory was created).
    pub dir: Option<PathBuf>,
    pub entries: Vec<BackupEntry>,
}

impl BackupManifest {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entry(&self, path: &Path) -> Option<&BackupEntry> {
        self.entries.iter().find(|entry| entry.path == path)
    }

    /// Read a backup directory's manifest (for recovery after a restart).
    pub fn load(dir: &Path) -> io::Result<Self> {
        let content = fs::read_to_string(dir.join(MANIFEST_FILE))?;
        let invalid = |line: usize| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid backup manifest line {line}"),
            )
        };
        let mut entries = Vec::new();
        for (index, line) in content.lines().enumerate() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() != 8 || fields[0] != "1" || fields[1].contains(['/', '\\']) {
                return Err(invalid(index + 1));
            }
            let number = |text: &str| text.parse::<u64>().map_err(|_| invalid(index + 1));
            let hash = |text: &str| u64::from_str_radix(text, 16).map_err(|_| invalid(index + 1));
            let path = |text: &str| hex_to_path(text).ok_or_else(|| invalid(index + 1));
            entries.push(BackupEntry {
                backup: dir.join(fields[1]),
                original: ContentFingerprint {
                    len: number(fields[2])?,
                    hash: hash(fields[3])?,
                    modified: None,
                },
                written: ContentFingerprint {
                    len: number(fields[4])?,
                    hash: hash(fields[5])?,
                    modified: None,
                },
                path: path(fields[6])?,
                target: path(fields[7])?,
            });
        }
        Ok(Self {
            dir: Some(dir.to_path_buf()),
            entries,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreStatus {
    /// The original bytes were written back.
    Restored,
    /// The file already holds the original bytes.
    AlreadyOriginal,
    /// The file changed after the replacement (or vanished); not touched.
    Conflict,
    BackupMissing,
    /// The backup bytes do not match the recorded original fingerprint.
    BackupCorrupt,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreOutcome {
    pub path: PathBuf,
    pub target: PathBuf,
    pub status: RestoreStatus,
}

/// Restore one file. Without `force`, only a file that still holds exactly
/// the replacement bytes is overwritten.
pub fn restore(entry: &BackupEntry, force: bool) -> RestoreOutcome {
    RestoreOutcome {
        path: entry.path.clone(),
        target: entry.target.clone(),
        status: restore_status(entry, force),
    }
}

/// Restore every entry of a manifest.
pub fn restore_all(manifest: &BackupManifest, force: bool) -> Vec<RestoreOutcome> {
    manifest
        .entries
        .iter()
        .map(|entry| restore(entry, force))
        .collect()
}

fn restore_status(entry: &BackupEntry, force: bool) -> RestoreStatus {
    let original = match fs::read(&entry.backup) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return RestoreStatus::BackupMissing
        }
        Err(error) => return RestoreStatus::Failed(error.to_string()),
    };
    if !entry.original.matches_bytes(&original) {
        return RestoreStatus::BackupCorrupt;
    }
    let metadata = match fs::metadata(&entry.target) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return RestoreStatus::Failed(error.to_string()),
    };
    let permissions = match &metadata {
        Some(metadata) if !metadata.is_file() => {
            return RestoreStatus::Failed(format!(
                "{} is not a regular file",
                entry.target.display()
            ))
        }
        Some(metadata) => {
            let current = match fs::read(&entry.target) {
                Ok(bytes) => bytes,
                Err(error) => return RestoreStatus::Failed(error.to_string()),
            };
            if current == original {
                return RestoreStatus::AlreadyOriginal;
            }
            if !force && !entry.written.matches_bytes(&current) {
                return RestoreStatus::Conflict;
            }
            Some(metadata.permissions())
        }
        None if !force => return RestoreStatus::Conflict,
        None => None,
    };
    match write_atomic(&entry.target, &original, permissions) {
        Ok(()) => RestoreStatus::Restored,
        Err(error) => RestoreStatus::Failed(error.to_string()),
    }
}

/// Lazily created backup directory for one apply run.
pub(super) struct BackupSession {
    root: PathBuf,
    dir: Option<PathBuf>,
    committed: Vec<BackupEntry>,
    counter: usize,
}

/// Refuse backup roots that traverse an existing symbolic link: a link could
/// redirect private backups outside the intended state directory.
fn reject_symlink_components(path: &Path) -> io::Result<()> {
    let mut probe = PathBuf::new();
    for component in path.components() {
        probe.push(component.as_os_str());
        match fs::symlink_metadata(&probe) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is a symbolic link", probe.display()),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Create the private backup parent below `root`, rejecting symlinks and
/// restricting the directory to the current user on Unix.
fn ensure_private_root(root: &Path) -> io::Result<()> {
    reject_symlink_components(root)?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(root)?;
    reject_symlink_components(root)?;
    let metadata = fs::symlink_metadata(root)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a private backup directory", root.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

impl BackupSession {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            dir: None,
            committed: Vec::new(),
            counter: 0,
        }
    }

    fn ensure_dir(&mut self) -> io::Result<PathBuf> {
        if let Some(dir) = &self.dir {
            return Ok(dir.clone());
        }
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        ensure_private_root(&self.root)?;
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        loop {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = self.root.join(format!(
                "rustpad-replace-{seconds}-{}-{n}",
                std::process::id()
            ));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => {
                    self.dir = Some(dir.clone());
                    return Ok(dir);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// Write and verify a backup of `original`, then list it in the manifest
    /// as pending. Nothing is written to the target before this succeeds.
    pub(super) fn store(
        &mut self,
        path: &Path,
        target: &Path,
        original: &[u8],
        written: &[u8],
    ) -> io::Result<BackupEntry> {
        let dir = self.ensure_dir()?;
        self.counter += 1;
        let name = format!("{:04}-{}", self.counter, backup_name(target));
        let backup = dir.join(name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&backup)?;
        let outcome = file.write_all(original).and_then(|()| file.sync_all());
        drop(file);
        let verified = outcome.and_then(|()| match fs::read(&backup) {
            Ok(bytes) if bytes == original => Ok(()),
            Ok(_) => Err(io::Error::other("backup verification failed")),
            Err(error) => Err(error),
        });
        if let Err(error) = verified {
            let _ = fs::remove_file(&backup);
            return Err(error);
        }
        let entry = BackupEntry {
            path: path.to_path_buf(),
            target: target.to_path_buf(),
            backup: backup.clone(),
            original: ContentFingerprint::of_bytes(original, None),
            written: ContentFingerprint::of_bytes(written, None),
        };
        let mut listed = self.committed.clone();
        listed.push(entry.clone());
        if let Err(error) = write_manifest(&dir, &listed) {
            let _ = fs::remove_file(&backup);
            return Err(error);
        }
        sync_dir(&dir);
        Ok(entry)
    }

    pub(super) fn commit(&mut self, entry: BackupEntry) {
        self.committed.push(entry);
    }

    /// Drop a pending backup whose file was not written.
    pub(super) fn discard(&mut self, entry: &BackupEntry) {
        if let Some(dir) = &self.dir {
            let _ = write_manifest(dir, &self.committed);
        }
        let _ = fs::remove_file(&entry.backup);
    }

    pub(super) fn manifest(&self) -> BackupManifest {
        BackupManifest {
            dir: self.dir.clone(),
            entries: self.committed.clone(),
        }
    }
}

fn write_manifest(dir: &Path, entries: &[BackupEntry]) -> io::Result<()> {
    let mut text = String::from(MANIFEST_HEADER);
    text.push('\n');
    for entry in entries {
        let name = entry
            .backup
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        text.push_str(&format!(
            "1\t{name}\t{}\t{:016x}\t{}\t{:016x}\t{}\t{}\n",
            entry.original.len,
            entry.original.hash,
            entry.written.len,
            entry.written.hash,
            path_to_hex(&entry.path),
            path_to_hex(&entry.target),
        ));
    }
    write_atomic(&dir.join(MANIFEST_FILE), text.as_bytes(), None)
}

/// A file-name-safe label for the backup (ASCII alphanumerics, `.`, `-`, `_`).
fn backup_name(target: &Path) -> String {
    let name: String = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .take(80)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let name = name.trim_start_matches('.');
    if name.is_empty() {
        "file".to_owned()
    } else {
        name.to_owned()
    }
}

fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}

fn path_to_hex(path: &Path) -> String {
    path_bytes(path)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn hex_to_path(text: &str) -> Option<PathBuf> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    let bytes = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(bytes).ok().map(PathBuf::from)
    }
}
