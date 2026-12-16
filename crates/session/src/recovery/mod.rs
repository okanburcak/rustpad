//! Recovery helpers shared by the session wiring.
//!
//! Workspace state records tabs and view state, while the journal holds draft
//! text. When recovery content is exported or a recovery artifact is written,
//! it goes through the product storage layer so the target is replaced
//! atomically and a failed write cannot damage an existing file.

use std::io::Write;
use std::path::Path;

use rustpad_storage::files::replace;
use rustpad_storage::StorageError;

pub mod launch;

pub use launch::{
    apply_choice, check_disk, conflict_copy_path, draft_id_for, export_conflict_copy,
    import_legacy, join, key_source, offer, restore_tabs, tab_key_of, ChoiceOutcome, DiskState,
    RecoveredTab, RecoveryCandidate, RecoveryChoice, RecoveryKind, RecoveryOffer, TabContent,
};

/// Atomically write recovery bytes to `path` through the product storage
/// layer. The write is all-or-nothing: on failure the previous file is intact
/// and the error is returned to the caller.
pub fn write_recovery_copy(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    replace(path, bytes, |file, bytes| file.write_all(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn t053_recovery_copy_replaces_file_atomically() {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t053-recovery-copy-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("recovered.txt");
        fs::write(&target, b"previous content").unwrap();

        write_recovery_copy(&target, b"new recovered bytes").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new recovered bytes");
        // The replacement leaves no temporary file next to the target.
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("recovered.txt")]);

        // Refusing a directory target does not disturb the existing copy.
        assert!(write_recovery_copy(&dir, b"nope").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"new recovered bytes");
        let _ = fs::remove_dir_all(&dir);
    }
}
