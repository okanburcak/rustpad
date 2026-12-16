//! Private, crash-safe file operations for the journal.
//!
//! Every record is written to a fresh `0600` temporary file in the target
//! directory, flushed with `fsync`, renamed over its final name and then the
//! directory itself is flushed. Only after all of that succeeds is a snapshot
//! reported as confirmed. A failure at any step removes the temporary file and
//! leaves every earlier revision untouched.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const TEMP_PREFIX: &str = ".tmp-";

const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;
const EDQUOT: i32 = 122;

/// Simulated write failure. The temporary file receives `after_bytes`
/// bytes and then the write fails, like a disk that fills up mid-write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteFault {
    /// Bytes that reach the temporary file before the failure.
    pub after_bytes: usize,
    /// Fail with "no space left on device" instead of a generic I/O error.
    pub disk_full: bool,
    /// Number of consecutive record writes that fail.
    pub times: u32,
}

impl WriteFault {
    fn error(&self) -> io::Error {
        if self.disk_full {
            io::Error::from_raw_os_error(ENOSPC)
        } else {
            io::Error::other("simulated journal write failure")
        }
    }
}

/// `ENOSPC` or `EDQUOT`: the disk or the user's quota is full.
pub(crate) fn is_disk_full(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(ENOSPC) | Some(EDQUOT))
}

/// Create `path` (and missing parents) as a private `0700` directory, or
/// tighten an existing one. Symlinks and non-directories are refused.
pub(crate) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(not_a_directory(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(path)?;
            if !fs::symlink_metadata(path)?.is_dir() {
                return Err(not_a_directory(path));
            }
        }
        Err(error) => return Err(error),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::symlink_metadata(path)?;
        if meta.permissions().mode() & 0o777 != 0o700 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

fn not_a_directory(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} is not a real directory", path.display()),
    )
}

/// Write `data` to `target` with safe replacement. Returns only after the
/// file and the directory entry are durable.
pub(crate) fn write_atomic(
    target: &Path,
    data: &[u8],
    fault: &mut Option<WriteFault>,
) -> io::Result<()> {
    let dir = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "journal file has no parent"))?;
    let injected = take_fault(fault);
    let (temp, mut file) = create_temp(dir)?;
    let written = match injected {
        Some(fault) => file
            .write_all(&data[..fault.after_bytes.min(data.len())])
            .and_then(|()| Err(fault.error())),
        None => file.write_all(data),
    };
    let outcome = written.and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = outcome.and_then(|()| fs::rename(&temp, target)) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    sync_dir(dir)
}

fn take_fault(fault: &mut Option<WriteFault>) -> Option<WriteFault> {
    let active = fault.as_mut()?;
    if active.times == 0 {
        *fault = None;
        return None;
    }
    active.times -= 1;
    let taken = *active;
    if taken.times == 0 {
        *fault = None;
    }
    Some(taken)
}

fn create_temp(dir: &Path) -> io::Result<(PathBuf, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{TEMP_PREFIX}{}-{n}", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Flush a directory entry. Filesystems that cannot sync directories
/// (`EINVAL`) are accepted; every other failure is reported.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    match File::open(dir).and_then(|handle| handle.sync_all()) {
        Err(error) if error.raw_os_error() == Some(EINVAL) => Ok(()),
        other => other,
    }
}

/// Remove `path`; a missing file is not an error. Returns whether it existed.
pub(crate) fn remove_if_exists(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Remove temporary files left behind by an interrupted writer. The caller
/// must hold the profile's single-writer lease.
pub(crate) fn remove_temporaries(dir: &Path) -> io::Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let is_temp = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(TEMP_PREFIX));
        if is_temp && entry.file_type()?.is_file() && remove_if_exists(&entry.path())? {
            removed += 1;
        }
    }
    if removed > 0 {
        sync_dir(dir)?;
    }
    Ok(removed)
}
