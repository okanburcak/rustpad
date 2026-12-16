//! Production folder writer for confirmed replacements (T051).
//!
//! The default GTK shell translates the confirmed [`ReplacePreview`] into the
//! T048 [`rustpad_search::replace_files::ApprovalSet`]s through
//! [`ReplacePreview::approvals`]. Those approvals carry the canonical root and
//! its preview-time device/inode, each selected file's descriptor identity and
//! content fingerprint, its encoding/line endings, and the clean open-tab
//! version captured by the preview.
//!
//! `rustpad_search::replace_files::apply_approved` is then called directly with
//! a [`BufferStates`] view over the live tabs: a dirty tab skips its file
//! (`DirtyBuffer`), a clean tab whose revision changed after the preview skips
//! it (`BufferChanged`), and a clean unchanged tab is reloaded after the write.
//! No file is opened for writing by this module itself.
//!
//! Backups are kept in a private persistent state directory: by default
//! `$XDG_STATE_HOME/rustpad/replace-backups` or
//! `$HOME/.local/state/rustpad/replace-backups`, created with mode `0700` on
//! Unix. Empty or relative `XDG_STATE_HOME`/`HOME` values are ignored, as the
//! XDG Base Directory specification requires. If the private root cannot be
//! prepared, the write stops at this boundary: no file is touched and every
//! selected file is reported as failed with the reason. T048 creates each
//! per-run backup folder with mode `0700` below it and writes the recoverable
//! `manifest.tsv` there.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rustpad_search::replace_files::{self, ApplyOptions, BufferState, BufferStates, FileStatus};
use rustpad_search::Cancellation;

use crate::ports::EditorEngine;
use crate::replace_preview::ReplacePreview;
use crate::shell::Shell;

use super::tabs_for_path;
use super::writer::{FileWriteReport, FileWriteStatus};

/// Default persistent, private parent directory for replacement backups.
pub fn default_backup_root() -> PathBuf {
    state_backup_root(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
}

/// An environment value usable as a base directory: non-empty and absolute.
/// The XDG Base Directory specification requires relative values to be
/// ignored; following them would make the backup location depend on the
/// process working directory.
fn absolute_dir(value: Option<OsString>) -> Option<PathBuf> {
    value
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Resolve the backup parent from XDG/HOME values without touching the
/// filesystem. Empty and relative values are ignored.
fn state_backup_root(xdg_state_home: Option<OsString>, home: Option<OsString>) -> PathBuf {
    if let Some(xdg) = absolute_dir(xdg_state_home) {
        return xdg.join("rustpad").join("replace-backups");
    }
    if let Some(home) = absolute_dir(home) {
        return home
            .join(".local")
            .join("state")
            .join("rustpad")
            .join("replace-backups");
    }
    std::env::temp_dir()
        .join(format!("rustpad-{}-state", std::process::id()))
        .join("replace-backups")
}

/// Refuse a backup path that traverses an existing symbolic link. Following a
/// link could redirect private backups (and the mode change below) outside
/// the state directory.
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

/// Create the backup parent and restrict it to the current user on Unix.
fn prepare_private_root(root: &Path) -> io::Result<()> {
    reject_symlink_components(root)?;
    fs::create_dir_all(root)?;
    // Recheck after creation so a symlinked ancestor cannot be used to place
    // backups outside the prescribed state path.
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

/// Outcome of one confirmed folder preview write.
pub struct RealWriteResult {
    /// One report per selected preview file, in preview order.
    pub reports: Vec<FileWriteReport>,
    /// Backup directory created by T048 when at least one file was replaced.
    pub backup_dir: Option<PathBuf>,
}

/// Live tab state keyed by canonical path, queried by T048 before reading and
/// again immediately before the atomic rename.
struct TabBuffers<'a> {
    shell: &'a Shell,
}

impl BufferStates for TabBuffers<'_> {
    fn state(&self, path: &Path) -> BufferState {
        let tabs = tabs_for_path(self.shell, path);
        match tabs.as_slice() {
            [] => BufferState::Closed,
            [tab] => BufferState::Open {
                version: tab.engine().version(),
                dirty: tab.is_dirty() || tab.is_read_only(),
            },
            _ => BufferState::OpenMany {
                tabs: tabs
                    .iter()
                    .map(|tab| (tab.engine().version(), tab.is_dirty() || tab.is_read_only()))
                    .collect(),
            },
        }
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

/// Apply `preview` through the real T048 implementation using the actual
/// preview identities and the current open-tab revisions/dirty flags.
pub fn apply_preview(
    shell: &Shell,
    preview: &ReplacePreview,
    backup_root: &Path,
) -> RealWriteResult {
    apply_preview_with(&TabBuffers { shell }, preview, backup_root)
}

/// [`apply_preview`] over any live buffer view.
///
/// The private backup root is prepared first. If that fails (unwritable,
/// symlinked, not a directory, or not ours to restrict), no target file is
/// read for writing: every selected file is reported as failed with the
/// reason, and no backup directory is reported.
fn apply_preview_with(
    buffers: &dyn BufferStates,
    preview: &ReplacePreview,
    backup_root: &Path,
) -> RealWriteResult {
    if let Err(error) = prepare_private_root(backup_root) {
        let reason = format!(
            "backup directory {} is unavailable: {error}",
            backup_root.display()
        );
        let reports = preview
            .selected_files()
            .map(|file| FileWriteReport {
                path: file.path().to_path_buf(),
                status: FileWriteStatus::Failed(reason.clone()),
            })
            .collect();
        return RealWriteResult {
            reports,
            backup_dir: None,
        };
    }
    let mut options = ApplyOptions::new(backup_root.to_path_buf());
    // The preview already applied its own size bound; T048 bounds reads by
    // the approved fingerprint length.
    options.max_file_size = None;
    let cancel = Cancellation::default();
    let mut statuses: HashMap<PathBuf, FileStatus> = HashMap::new();
    let mut backup_dir = None;

    for approval in preview.approvals() {
        let report = replace_files::apply_approved(&approval, &options, buffers, &cancel);
        if let Some(dir) = report.backup_dir().filter(|_| !report.backups.is_empty()) {
            backup_dir = Some(dir.to_path_buf());
        }
        for outcome in report.outcomes {
            statuses.insert(outcome.path, outcome.status);
        }
    }

    let reports = preview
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
        .collect();

    RealWriteResult {
        reports,
        backup_dir,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn t051_state_backup_root_prefers_xdg_then_home() {
        assert_eq!(
            state_backup_root(
                Some(OsString::from("/var/state")),
                Some(OsString::from("/home/u")),
            ),
            PathBuf::from("/var/state/rustpad/replace-backups")
        );
        assert_eq!(
            state_backup_root(Some(OsString::from("")), Some(OsString::from("/home/u"))),
            PathBuf::from("/home/u/.local/state/rustpad/replace-backups")
        );
        assert_eq!(
            state_backup_root(None, Some(OsString::from("/home/u"))),
            PathBuf::from("/home/u/.local/state/rustpad/replace-backups")
        );
    }

    #[test]
    fn t051_state_backup_root_ignores_relative_values() {
        assert_eq!(
            state_backup_root(
                Some(OsString::from("relative/state")),
                Some(OsString::from("/home/u")),
            ),
            PathBuf::from("/home/u/.local/state/rustpad/replace-backups"),
            "a relative XDG_STATE_HOME is ignored"
        );
        let fallback = state_backup_root(
            Some(OsString::from("state")),
            Some(OsString::from("home/u")),
        );
        assert!(fallback.is_absolute(), "{}", fallback.display());
        assert!(fallback.starts_with(std::env::temp_dir()));
        assert!(fallback.ends_with("replace-backups"));
        assert!(!fallback.starts_with("home"));
        assert!(!fallback.starts_with("state"));
    }

    #[test]
    fn t051_unavailable_backup_root_stops_before_any_write() {
        use crate::replace_preview::{build_preview, PreviewRequest};
        use rustpad_search::replace_files::BufferState;
        use rustpad_search::SearchQuery;

        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        static N: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "rustpad-t051-badroot-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("work")).unwrap();
        let _scratch = Scratch(base.clone());
        let target = base.join("work").join("a.txt");
        fs::write(&target, "old value\n").unwrap();
        // A regular file where the backup directory should be.
        let blocker = base.join("not-a-dir");
        fs::write(&blocker, "x").unwrap();

        let query = SearchQuery {
            text: "old".into(),
            case_sensitive: true,
            ..SearchQuery::default()
        };
        let request =
            PreviewRequest::new(query, "new", vec![target.clone()]).with_root(base.join("work"));
        let preview = build_preview(&request, &[], &Cancellation::default()).unwrap();
        assert_eq!(preview.selected_files().count(), 1);

        let closed = |_: &Path| BufferState::Closed;
        let result = apply_preview_with(&closed, &preview, &blocker.join("replace-backups"));
        assert!(result.backup_dir.is_none());
        assert_eq!(result.reports.len(), 1);
        assert_eq!(result.reports[0].path, target);
        match &result.reports[0].status {
            FileWriteStatus::Failed(reason) => {
                assert!(reason.contains("backup directory"), "{reason}")
            }
            other => panic!("expected a failure, got {other:?}"),
        }
        assert_eq!(fs::read_to_string(&target).unwrap(), "old value\n");
        assert_eq!(fs::read_to_string(&blocker).unwrap(), "x");
    }

    #[test]
    fn t051_private_backup_root_rejects_symlink() {
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        static N: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "rustpad-t051-symlink-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let _scratch = Scratch(base.clone());

        let outside = base.join("outside");
        fs::create_dir_all(&outside).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink(&outside, base.join("replace-backups")).unwrap();
            let error = prepare_private_root(&base.join("replace-backups")).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            let mode = fs::metadata(&outside).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755, "the symlink target is never chmodded");
            assert!(!outside.join("rustpad-replace").exists());

            // A nested state path below a symlinked directory is refused too.
            fs::create_dir_all(base.join("state")).unwrap();
            std::os::unix::fs::symlink(&outside, base.join("state").join("linked")).unwrap();
            let nested = base
                .join("state")
                .join("linked")
                .join("rustpad")
                .join("replace-backups");
            let error = prepare_private_root(&nested).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(!outside.join("rustpad").exists());
        }
        #[cfg(not(unix))]
        {
            let _ = outside;
        }
    }

    #[test]
    fn t051_private_backup_root_is_created_owner_only() {
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        static N: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "rustpad-t051-state-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&base);
        let _scratch = Scratch(base.clone());
        let root = base.join("nested").join("replace-backups");
        prepare_private_root(&root).unwrap();
        assert!(root.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&root).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
    }
}
