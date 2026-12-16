//! The injectable final writer for confirmed folder replacements (T049).
//!
//! The shell builds a read-only [`ReplacePreview`], shows it for explicit
//! per-file confirmation and hands the *same* preview (same selected paths,
//! same fingerprints) to a [`FolderWriter`]. The writer is the only component
//! that opens target files for writing, so a dedicated folder-write
//! implementation can replace [`BackupWriter`] through
//! `install_search_with` / `SearchWiring::set_writer` without touching the UI.
//!
//! Writer contract:
//! * write only `preview.selected_files()`;
//! * re-read each file and compare it with `PreviewFile::fingerprint` (bytes,
//!   modification time and device/inode) immediately before writing; skip
//!   changed or replaced files;
//! * keep the detected encoding, BOM and line endings (`PreviewFile::format`
//!   and the original text between edits);
//! * keep a recoverable backup of the original bytes;
//! * report one accurate [`FileWriteReport`] per selected file.
//!
//! [`BackupWriter`] does not reimplement any of this: it translates the
//! preview with [`ReplacePreview::approvals`] (selected folder identity and
//! each file's approved device/inode included) and runs the T048
//! [`replace_files::apply_approved`] step. Open buffers are rechecked by the
//! wiring right before the writer is called.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rustpad_search::replace_files::{self, ApplyOptions, FileStatus, NoOpenBuffers};
use rustpad_search::Cancellation;

use crate::replace_preview::ReplacePreview;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileWriteStatus {
    /// The file was replaced; the original bytes are kept at `backup`.
    Written {
        replacements: usize,
        backup: Option<PathBuf>,
    },
    /// Not written because it is no longer safe (changed after the preview,
    /// open with unsaved edits, ...). The file is untouched.
    Skipped(String),
    /// Writing failed. The original file is untouched (writes are atomic).
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileWriteReport {
    /// Full path; the identifier of the file.
    pub path: PathBuf,
    pub status: FileWriteStatus,
}

impl FileWriteReport {
    pub fn written(&self) -> Option<usize> {
        match self.status {
            FileWriteStatus::Written { replacements, .. } => Some(replacements),
            _ => None,
        }
    }
}

/// Performs the confirmed multi-file write.
pub trait FolderWriter {
    fn write(&self, preview: &ReplacePreview) -> Vec<FileWriteReport>;
}

/// Default writer: the T048 approved-folder write (root, identity and byte
/// recheck, verified backup with manifest, atomic replace).
#[derive(Clone, Debug)]
pub struct BackupWriter {
    backup_root: PathBuf,
}

impl BackupWriter {
    /// Backups go to a fresh session folder below `backup_root`.
    pub fn new(backup_root: impl Into<PathBuf>) -> Self {
        Self {
            backup_root: backup_root.into(),
        }
    }

    /// Backups below the system temporary folder.
    pub fn in_temp_dir() -> Self {
        Self::new(std::env::temp_dir().join("rustpad-replace-backups"))
    }

    pub fn backup_root(&self) -> &Path {
        &self.backup_root
    }
}

fn report_status(status: FileStatus) -> FileWriteStatus {
    match status {
        FileStatus::Replaced {
            replacements,
            backup,
        } => FileWriteStatus::Written {
            replacements,
            backup: Some(backup),
        },
        FileStatus::Skipped(reason) => FileWriteStatus::Skipped(reason.to_string()),
        FileStatus::Failed { stage, message } => {
            FileWriteStatus::Failed(format!("{stage:?}: {message}"))
        }
        FileStatus::Cancelled => FileWriteStatus::Skipped("cancelled".into()),
    }
}

impl FolderWriter for BackupWriter {
    fn write(&self, preview: &ReplacePreview) -> Vec<FileWriteReport> {
        let mut options = ApplyOptions::new(self.backup_root.clone());
        // The preview applied its own size bound; the T048 read is bounded
        // by the approved length.
        options.max_file_size = None;
        let cancel = Cancellation::default();
        let mut statuses: HashMap<PathBuf, FileStatus> = HashMap::new();
        for approval in preview.approvals() {
            let report =
                replace_files::apply_approved(&approval, &options, &NoOpenBuffers, &cancel);
            for outcome in report.outcomes {
                statuses.insert(outcome.path, outcome.status);
            }
        }
        preview
            .selected_files()
            .map(|file| {
                let status = statuses.remove(file.path()).map_or_else(
                    || FileWriteStatus::Skipped("not part of the approval".into()),
                    report_status,
                );
                FileWriteReport {
                    path: file.path().to_path_buf(),
                    status,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replace_preview::{build_preview, PreviewRequest};
    use rustpad_search::SearchQuery;
    use rustpad_storage::Encoding;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t049-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn t049_backup_writer_preserves_format_and_skips_changed_files() {
        let scratch = Scratch::new("writer");
        let crlf = scratch.0.join("crlf.txt");
        let bom = scratch.0.join("bom.txt");
        let later = scratch.0.join("later.txt");
        let unselected = scratch.0.join("unselected.txt");
        fs::write(&crlf, "old one\r\nkeep\r\nold two\r\n").unwrap();
        fs::write(&bom, Encoding::Utf8Bom.encode("İ old ş\n")).unwrap();
        fs::write(&later, "old\n").unwrap();
        fs::write(&unselected, "old\n").unwrap();
        let query = SearchQuery {
            text: "old".into(),
            case_sensitive: true,
            ..SearchQuery::default()
        };
        let files = vec![crlf.clone(), bom.clone(), later.clone(), unselected.clone()];
        let mut preview = build_preview(
            &PreviewRequest::new(query, "new", files),
            &[],
            &Cancellation::default(),
        )
        .unwrap();
        assert!(preview.set_selected(&unselected, false));
        // Changed between preview and confirmation.
        fs::write(&later, "old!\n").unwrap();

        let writer = BackupWriter::new(scratch.0.join("backups"));
        let reports = writer.write(&preview);
        assert_eq!(reports.len(), 3, "only selected files are reported");
        assert_eq!(
            fs::read(&crlf).unwrap(),
            b"new one\r\nkeep\r\nnew two\r\n".to_vec()
        );
        assert_eq!(
            fs::read(&bom).unwrap(),
            Encoding::Utf8Bom.encode("İ new ş\n")
        );
        assert_eq!(fs::read_to_string(&later).unwrap(), "old!\n");
        assert_eq!(fs::read_to_string(&unselected).unwrap(), "old\n");
        let by_path = |path: &Path| reports.iter().find(|r| r.path == path).unwrap();
        assert_eq!(by_path(&crlf).written(), Some(2));
        assert!(matches!(
            by_path(&later).status,
            FileWriteStatus::Skipped(_)
        ));
        let FileWriteStatus::Written {
            backup: Some(backup),
            ..
        } = &by_path(&bom).status
        else {
            panic!("bom.txt written with a backup")
        };
        assert_eq!(
            fs::read(backup).unwrap(),
            Encoding::Utf8Bom.encode("İ old ş\n"),
            "backup keeps the original bytes"
        );
        let leftovers: Vec<_> = fs::read_dir(&scratch.0)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }
}
