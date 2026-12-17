use super::*;

use std::sync::atomic::{AtomicU64, Ordering};

use rustpad_contracts::{DocumentId, Revision};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t048-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn join(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }

    fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn version(document: u64, revision: u64) -> Version {
    Version {
        document: DocumentId(document),
        revision: Revision(revision),
    }
}

/// What the app would build from a `PreviewFile`: fingerprint, identity,
/// format and one edit per occurrence of `needle` in the decoded text.
fn approve(path: &Path, needle: &str, replacement: &str) -> ApprovedFile {
    let bytes = fs::read(path).unwrap();
    let metadata = fs::metadata(path).unwrap();
    let loaded = LoadedText::from_bytes(&bytes).unwrap();
    let edits = loaded
        .text
        .match_indices(needle)
        .map(|(at, found)| FileEdit::new(at..at + found.len(), replacement).with_original(found))
        .collect();
    ApprovedFile::new(
        path,
        ContentFingerprint::of_bytes(&bytes, metadata.modified().ok()),
        loaded.format,
        edits,
    )
    .with_identity(FileIdentity::of_metadata(&metadata))
}

fn status<'a>(report: &'a ApplyReport, path: &Path) -> &'a FileStatus {
    &report
        .outcome(path)
        .expect("selected file has an outcome")
        .status
}

fn assert_no_temp_files(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(!name.ends_with(".tmp"), "temporary file left: {name}");
        if entry.file_type().unwrap().is_dir() {
            assert_no_temp_files(&entry.path());
        }
    }
}

struct Faults {
    fail_write: PathBuf,
    edit_before_commit: PathBuf,
}

impl WriteHooks for Faults {
    fn write_temp(&self, path: &Path, file: &mut File, bytes: &[u8]) -> io::Result<()> {
        if path == self.fail_write {
            file.write_all(&bytes[..bytes.len() / 2])?;
            return Err(io::Error::other("simulated: no space left on device"));
        }
        file.write_all(bytes)
    }

    fn before_commit(&self, path: &Path) {
        if path == self.edit_before_commit {
            let mut file = OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(b"external edit\n").unwrap();
        }
    }
}

#[test]
fn t048_concurrent_edit_and_write_failure_keep_files_intact_and_restorable() {
    let scratch = Scratch::new("accept");
    let root = scratch.join("project");
    let a = scratch.write("project/a.txt", b"old one\r\nold two\r\n");
    let b = scratch.write("project/b.txt", b"keep old\n");
    let c = scratch.write("project/c.txt", b"old c\n");
    let d = scratch.write("project/sub/d.txt", b"x old\ny\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&a, fs::Permissions::from_mode(0o640)).unwrap();
    }
    let approval = ApprovalSet::new(
        &root,
        vec![
            approve(&a, "old", "new"),
            approve(&b, "old", "new"),
            approve(&c, "old", "new"),
            approve(&d, "old", "new"),
        ],
    )
    .with_root_identity(FileIdentity::of_path(&root).unwrap());
    let options = ApplyOptions::new(scratch.join("backups"));
    let hooks = Faults {
        fail_write: b.clone(),
        edit_before_commit: c.clone(),
    };

    let report = apply_approved_with_hooks(
        &approval,
        &options,
        &NoOpenBuffers,
        &Cancellation::default(),
        &hooks,
    );

    assert!(matches!(
        status(&report, &a),
        FileStatus::Replaced {
            replacements: 2,
            ..
        }
    ));
    assert_eq!(fs::read(&a).unwrap(), b"new one\r\nnew two\r\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&a).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o640, "permissions not preserved");
    }
    assert!(matches!(
        status(&report, &b),
        FileStatus::Failed {
            stage: FailureStage::Write,
            ..
        }
    ));
    assert_eq!(
        fs::read(&b).unwrap(),
        b"keep old\n",
        "failed write corrupted b"
    );
    assert_eq!(
        status(&report, &c),
        &FileStatus::Skipped(SkipReason::ChangedBeforeCommit)
    );
    assert_eq!(
        fs::read(&c).unwrap(),
        b"old c\nexternal edit\n",
        "concurrent edit lost"
    );
    assert!(matches!(
        status(&report, &d),
        FileStatus::Replaced {
            replacements: 1,
            ..
        }
    ));
    assert_eq!(fs::read(&d).unwrap(), b"x new\ny\n");

    assert_eq!(report.selected(), 4);
    assert_eq!(report.replaced(), 2);
    assert_eq!(report.failed(), 1);
    assert_eq!(report.skipped(), 1);
    assert_eq!(report.cancelled(), 0);
    assert_eq!(report.deselected, 0);
    assert_no_temp_files(&root);

    // Only the replaced files keep backups; the manifest is recoverable.
    let backup_dir = report
        .backup_dir()
        .expect("backups were written")
        .to_path_buf();
    assert_eq!(report.backups.entries.len(), 2);
    assert!(report.backups.entry(&b).is_none());
    assert!(report.backups.entry(&c).is_none());
    let mut stored: Vec<String> = fs::read_dir(&backup_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    stored.sort();
    assert_eq!(stored, vec!["0001-a.txt", "0004-d.txt", MANIFEST_FILE]);
    let loaded = BackupManifest::load(&backup_dir).unwrap();
    assert_eq!(loaded, report.backups);

    // Re-applying the same approval never replaces a file twice.
    let again = apply_approved(
        &approval,
        &options,
        &NoOpenBuffers,
        &Cancellation::default(),
    );
    assert!(matches!(status(&again, &a), FileStatus::Skipped(_)));
    assert!(matches!(status(&again, &d), FileStatus::Skipped(_)));
    assert!(matches!(status(&again, &c), FileStatus::Skipped(_)));
    assert_eq!(fs::read(&a).unwrap(), b"new one\r\nnew two\r\n");
    assert_eq!(fs::read(&d).unwrap(), b"x new\ny\n");
    // b was untouched by the failure, so a retry can still apply it.
    assert!(matches!(status(&again, &b), FileStatus::Replaced { .. }));
    assert_eq!(fs::read(&b).unwrap(), b"keep new\n");

    // Restoring the first run brings back the original bytes once.
    let restored = restore_all(&loaded, false);
    assert!(restored
        .iter()
        .all(|outcome| outcome.status == RestoreStatus::Restored));
    assert_eq!(fs::read(&a).unwrap(), b"old one\r\nold two\r\n");
    assert_eq!(fs::read(&d).unwrap(), b"x old\ny\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&a).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o640);
    }
    assert!(restore_all(&loaded, false)
        .iter()
        .all(|outcome| outcome.status == RestoreStatus::AlreadyOriginal));
    assert_no_temp_files(&root);
}

#[test]
fn t048_external_edits_buffers_and_selection_decide_per_file_status() {
    let scratch = Scratch::new("buffers");
    let root = scratch.join("root");
    let edited = scratch.write("root/edited.txt", b"old\n");
    let dirty = scratch.write("root/dirty.txt", b"old\n");
    let stale = scratch.write("root/stale.txt", b"old\n");
    let clean = scratch.write("root/clean.txt", b"old\n");
    let unselected = scratch.write("root/unselected.txt", b"old\n");
    let approval = ApprovalSet::new(
        &root,
        vec![
            approve(&edited, "old", "new"),
            approve(&dirty, "old", "new"),
            approve(&stale, "old", "new").with_open_version(Some(version(3, 1))),
            approve(&clean, "old", "new").with_open_version(Some(version(4, 7))),
            approve(&unselected, "old", "new").with_selected(false),
        ],
    );
    // External edit after the preview.
    fs::write(&edited, b"old edited elsewhere\n").unwrap();
    let buffers = |path: &Path| match path.file_name().and_then(|name| name.to_str()) {
        Some("dirty.txt") => BufferState::Open {
            version: version(2, 5),
            dirty: true,
        },
        Some("stale.txt") => BufferState::Open {
            version: version(3, 2),
            dirty: false,
        },
        Some("clean.txt") => BufferState::Open {
            version: version(4, 7),
            dirty: false,
        },
        _ => BufferState::Closed,
    };

    let report = apply_approved(
        &approval,
        &ApplyOptions::new(scratch.join("backups")),
        &buffers,
        &Cancellation::default(),
    );

    assert_eq!(
        status(&report, &edited),
        &FileStatus::Skipped(SkipReason::ContentChanged)
    );
    assert_eq!(
        status(&report, &dirty),
        &FileStatus::Skipped(SkipReason::DirtyBuffer {
            version: version(2, 5)
        })
    );
    assert_eq!(
        status(&report, &stale),
        &FileStatus::Skipped(SkipReason::BufferChanged {
            expected: Some(version(3, 1)),
            found: version(3, 2),
        })
    );
    let outcome = report.outcome(&clean).unwrap();
    assert!(matches!(outcome.status, FileStatus::Replaced { .. }));
    assert_eq!(outcome.reload_buffer, Some(version(4, 7)));
    assert!(report.outcome(&unselected).is_none());

    assert_eq!(report.selected(), 4);
    assert_eq!(report.deselected, 1);
    assert_eq!(report.replaced(), 1);
    assert_eq!(report.skipped(), 3);
    assert_eq!(fs::read(&edited).unwrap(), b"old edited elsewhere\n");
    assert_eq!(fs::read(&dirty).unwrap(), b"old\n");
    assert_eq!(fs::read(&stale).unwrap(), b"old\n");
    assert_eq!(fs::read(&clean).unwrap(), b"new\n");
    assert_eq!(fs::read(&unselected).unwrap(), b"old\n");
}

#[test]
fn t048_multiple_open_tabs_are_checked_together() {
    let scratch = Scratch::new("multi-buffers");
    let root = scratch.join("root");
    let ok = scratch.write("root/ok.txt", b"old\n");
    let changed = scratch.write("root/changed.txt", b"old\n");
    let dirty = scratch.write("root/dirty.txt", b"old\n");
    let first = version(1, 1);
    let second = version(2, 1);
    let stale = version(2, 2);
    let approval = ApprovalSet::new(
        &root,
        vec![
            approve(&ok, "old", "new").with_open_versions([first, second]),
            approve(&changed, "old", "new").with_open_versions([first, second]),
            approve(&dirty, "old", "new").with_open_versions([first, second]),
        ],
    );
    let buffers = |path: &Path| match path.file_name().and_then(|name| name.to_str()) {
        Some("ok.txt") => BufferState::OpenMany {
            tabs: vec![(first, false), (second, false)],
        },
        Some("changed.txt") => BufferState::OpenMany {
            tabs: vec![(first, false), (stale, false)],
        },
        Some("dirty.txt") => BufferState::OpenMany {
            tabs: vec![(first, false), (second, true)],
        },
        _ => BufferState::Closed,
    };
    let report = apply_approved(
        &approval,
        &ApplyOptions::new(scratch.join("backups")),
        &buffers,
        &Cancellation::default(),
    );
    assert!(matches!(
        status(&report, &ok),
        FileStatus::Replaced {
            replacements: 1,
            ..
        }
    ));
    assert_eq!(report.outcome(&ok).unwrap().reload_buffer, Some(first));
    assert_eq!(
        status(&report, &changed),
        &FileStatus::Skipped(SkipReason::BufferChanged {
            expected: Some(first),
            found: stale,
        })
    );
    assert_eq!(
        status(&report, &dirty),
        &FileStatus::Skipped(SkipReason::DirtyBuffer { version: second })
    );
    assert_eq!(fs::read(&ok).unwrap(), b"new\n");
    assert_eq!(fs::read(&changed).unwrap(), b"old\n");
    assert_eq!(fs::read(&dirty).unwrap(), b"old\n");
}

#[cfg(unix)]
#[test]
fn t048_changed_path_identity_with_identical_text_is_rejected() {
    let scratch = Scratch::new("identity");
    let root = scratch.join("root");
    let target = scratch.write("root/f.txt", b"old\n");
    let approved = approve(&target, "old", "new");
    let mtime = fs::metadata(&target).unwrap().modified().unwrap();

    // Another inode with the same bytes and modification time takes its place.
    let swap = scratch.write("root/swap.part", b"old\n");
    File::options()
        .write(true)
        .open(&swap)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    fs::rename(&swap, &target).unwrap();
    assert_eq!(fs::metadata(&target).unwrap().modified().unwrap(), mtime);

    let options = ApplyOptions::new(scratch.join("backups"));
    let report = apply_approved(
        &ApprovalSet::new(&root, vec![approved]),
        &options,
        &NoOpenBuffers,
        &Cancellation::default(),
    );
    assert!(matches!(
        status(&report, &target),
        FileStatus::Skipped(SkipReason::IdentityChanged { .. })
    ));
    assert_eq!(fs::read(&target).unwrap(), b"old\n");
    assert!(report.backup_dir().is_none());

    // Without an approved identity or modification time nothing is written.
    let mut unverified = approve(&target, "old", "new").with_identity(None);
    unverified.fingerprint.modified = None;
    let report = apply_approved(
        &ApprovalSet::new(&root, vec![unverified]),
        &options,
        &NoOpenBuffers,
        &Cancellation::default(),
    );
    assert_eq!(
        status(&report, &target),
        &FileStatus::Skipped(SkipReason::IdentityUnverified)
    );
    assert_eq!(fs::read(&target).unwrap(), b"old\n");
}

#[test]
fn t048_utf16_bom_crlf_and_mixed_endings_are_preserved() {
    let scratch = Scratch::new("formats");
    let root = scratch.join("root");
    let le = scratch.write(
        "root/le.txt",
        &Encoding::Utf16LeBom.encode("old\r\nİ old\r\n"),
    );
    let be = scratch.write("root/be.txt", &Encoding::Utf16BeBom.encode("a old\rb\n"));
    let bom = scratch.write("root/bom.txt", &Encoding::Utf8Bom.encode("old\nx\r\nold\r"));
    let plain = scratch.write("root/plain.txt", b"old\r\n");
    let mut wrong = approve(&plain, "old", "new");
    wrong.format.encoding = Encoding::Utf16LeBom;
    let approval = ApprovalSet::new(
        &root,
        vec![
            approve(&le, "old", "new😀"),
            approve(&be, "old", "new"),
            approve(&bom, "old", "new"),
            wrong,
        ],
    );
    let report = apply_approved(
        &approval,
        &ApplyOptions::new(scratch.join("backups")),
        &NoOpenBuffers,
        &Cancellation::default(),
    );
    assert_eq!(report.replaced(), 3);
    assert_eq!(
        fs::read(&le).unwrap(),
        Encoding::Utf16LeBom.encode("new😀\r\nİ new😀\r\n")
    );
    assert_eq!(
        fs::read(&be).unwrap(),
        Encoding::Utf16BeBom.encode("a new\rb\n")
    );
    assert_eq!(
        fs::read(&bom).unwrap(),
        Encoding::Utf8Bom.encode("new\nx\r\nnew\r")
    );
    assert_eq!(
        status(&report, &plain),
        &FileStatus::Skipped(SkipReason::EncodingChanged {
            expected: Encoding::Utf16LeBom,
            found: Encoding::Utf8,
        })
    );
    assert_eq!(fs::read(&plain).unwrap(), b"old\r\n");

    let entry = report.backups.entry(&le).unwrap();
    assert_eq!(restore(entry, false).status, RestoreStatus::Restored);
    assert_eq!(
        fs::read(&le).unwrap(),
        Encoding::Utf16LeBom.encode("old\r\nİ old\r\n")
    );
}

#[cfg(unix)]
#[test]
fn t048_symlink_escape_hard_links_duplicates_and_root_swap_are_rejected() {
    use std::os::unix::fs::symlink;

    let scratch = Scratch::new("paths");
    let root = scratch.join("root");
    let outside = scratch.write("outside/out.txt", b"old\n");
    let link = scratch.join("root/link.txt");
    fs::create_dir_all(&root).unwrap();
    symlink(&outside, &link).unwrap();
    let hard = scratch.write("root/h1.txt", b"old\n");
    fs::hard_link(&hard, scratch.join("root/h2.txt")).unwrap();
    let dup = scratch.write("root/dup.txt", b"old\n");
    let alias = scratch.join("root/alias.txt");
    symlink(&dup, &alias).unwrap();
    let mut no_edits = approve(&dup, "old", "new");
    no_edits.edits.clear();

    let approval = ApprovalSet::new(
        &root,
        vec![
            approve(&link, "old", "new"),
            approve(&hard, "old", "new"),
            no_edits,
            approve(&alias, "old", "new"),
        ],
    );
    let options = ApplyOptions::new(scratch.join("backups"));
    let report = apply_approved(
        &approval,
        &options,
        &NoOpenBuffers,
        &Cancellation::default(),
    );
    assert_eq!(
        status(&report, &link),
        &FileStatus::Skipped(SkipReason::OutsideRoot)
    );
    assert_eq!(
        status(&report, &hard),
        &FileStatus::Skipped(SkipReason::HardLinked { links: 2 })
    );
    assert_eq!(
        report.outcomes[2].status,
        FileStatus::Skipped(SkipReason::NoChange)
    );
    assert_eq!(
        status(&report, &alias),
        &FileStatus::Skipped(SkipReason::Duplicate)
    );
    assert_eq!(report.selected(), 4);
    assert_eq!(report.replaced(), 0);
    assert_eq!(fs::read(&outside).unwrap(), b"old\n");
    assert_eq!(fs::read(&hard).unwrap(), b"old\n");
    assert_eq!(fs::read(&dup).unwrap(), b"old\n");
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());

    // A writable symlink inside the root is written at its target, keeping
    // the link.
    let inner = scratch.write("root/inner.txt", b"old\n");
    let inner_link = scratch.join("root/inner-link.txt");
    symlink(&inner, &inner_link).unwrap();
    let report = apply_approved(
        &ApprovalSet::new(&root, vec![approve(&inner_link, "old", "new")]),
        &options,
        &NoOpenBuffers,
        &Cancellation::default(),
    );
    assert_eq!(report.replaced(), 1);
    assert_eq!(fs::read(&inner).unwrap(), b"new\n");
    assert!(fs::symlink_metadata(&inner_link)
        .unwrap()
        .file_type()
        .is_symlink());

    // The selected root is replaced by another directory with equal files.
    let swapped_root = scratch.join("swap");
    let swapped = scratch.write("swap/s.txt", b"old\n");
    let approval = ApprovalSet::new(&swapped_root, vec![approve(&swapped, "old", "new")])
        .with_root_identity(FileIdentity::of_path(&swapped_root).unwrap());
    fs::rename(&swapped_root, scratch.join("swap-original")).unwrap();
    scratch.write("swap/s.txt", b"old\n");
    let report = apply_approved(
        &approval,
        &options,
        &NoOpenBuffers,
        &Cancellation::default(),
    );
    assert_eq!(
        status(&report, &swapped),
        &FileStatus::Skipped(SkipReason::RootChanged)
    );
    assert_eq!(fs::read(&swapped).unwrap(), b"old\n");
    assert_eq!(
        fs::read(scratch.join("swap-original/s.txt")).unwrap(),
        b"old\n"
    );
}

#[test]
fn t048_cancellation_marks_every_remaining_selected_file() {
    let scratch = Scratch::new("cancel");
    let root = scratch.join("root");
    let one = scratch.write("root/one.txt", b"old\n");
    let two = scratch.write("root/two.txt", b"old\n");
    let approval = ApprovalSet::new(
        &root,
        vec![approve(&one, "old", "new"), approve(&two, "old", "new")],
    );
    let cancel = Cancellation::default();
    cancel.cancel();
    let backups = scratch.join("backups");
    let report = apply_approved(
        &approval,
        &ApplyOptions::new(&backups),
        &NoOpenBuffers,
        &cancel,
    );
    assert_eq!(report.selected(), 2);
    assert_eq!(report.cancelled(), 2);
    assert_eq!(fs::read(&one).unwrap(), b"old\n");
    assert_eq!(fs::read(&two).unwrap(), b"old\n");
    assert!(report.backup_dir().is_none());
    assert!(!backups.exists());
}

#[test]
fn t048_restore_refuses_later_edits_and_detects_corrupt_backups() {
    let scratch = Scratch::new("restore");
    let root = scratch.join("root");
    #[cfg(unix)]
    let name = "root/odd\tname\n.txt";
    #[cfg(not(unix))]
    let name = "root/odd name.txt";
    let path = scratch.write(name, b"old value\n");
    let report = apply_approved(
        &ApprovalSet::new(&root, vec![approve(&path, "old", "new")]),
        &ApplyOptions::new(scratch.join("backups")),
        &NoOpenBuffers,
        &Cancellation::default(),
    );
    assert_eq!(report.replaced(), 1);
    let manifest = BackupManifest::load(report.backup_dir().unwrap()).unwrap();
    assert_eq!(manifest, report.backups);
    let entry = manifest.entry(&path).unwrap().clone();

    fs::write(&path, b"user edit\n").unwrap();
    assert_eq!(restore(&entry, false).status, RestoreStatus::Conflict);
    assert_eq!(fs::read(&path).unwrap(), b"user edit\n");
    assert_eq!(restore(&entry, true).status, RestoreStatus::Restored);
    assert_eq!(fs::read(&path).unwrap(), b"old value\n");

    fs::write(&entry.backup, b"garbage").unwrap();
    fs::write(&path, b"new value\n").unwrap();
    assert_eq!(restore(&entry, true).status, RestoreStatus::BackupCorrupt);
    assert_eq!(fs::read(&path).unwrap(), b"new value\n");
    fs::remove_file(&entry.backup).unwrap();
    assert_eq!(restore(&entry, false).status, RestoreStatus::BackupMissing);
}

#[test]
fn t048_edits_that_no_longer_fit_are_skipped() {
    let scratch = Scratch::new("edits");
    let root = scratch.join("root");
    let path = scratch.write("root/e.txt", "İold\n".as_bytes());
    let base = approve(&path, "old", "new");
    let cases = [
        vec![FileEdit::new(2..5, "x").with_original("zzz")],
        vec![FileEdit::new(1..3, "x")],
        vec![FileEdit::new(0..40, "x")],
        vec![FileEdit::new(2..4, "x"), FileEdit::new(3..5, "y")],
    ];
    let options = ApplyOptions::new(scratch.join("backups"));
    for edits in cases {
        let mut approved = base.clone();
        approved.edits = edits;
        let report = apply_approved(
            &ApprovalSet::new(&root, vec![approved]),
            &options,
            &NoOpenBuffers,
            &Cancellation::default(),
        );
        assert_eq!(
            status(&report, &path),
            &FileStatus::Skipped(SkipReason::EditMismatch)
        );
    }
    let mut same = base.clone();
    same.edits = vec![FileEdit::new(2..5, "old")];
    let report = apply_approved(
        &ApprovalSet::new(&root, vec![same]),
        &options,
        &NoOpenBuffers,
        &Cancellation::default(),
    );
    assert_eq!(
        status(&report, &path),
        &FileStatus::Skipped(SkipReason::NoChange)
    );
    assert_eq!(fs::read(&path).unwrap(), "İold\n".as_bytes());
    assert!(!scratch.join("backups").exists());
}

#[cfg(unix)]
#[test]
fn t048_read_only_targets_are_unchanged() {
    use std::os::unix::fs::PermissionsExt;

    struct LockBeforeCommit;
    impl WriteHooks for LockBeforeCommit {
        fn before_commit(&self, path: &Path) {
            fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
        }
    }

    let scratch = Scratch::new("readonly");
    let root = scratch.join("project");
    let locked = scratch.write("project/locked.txt", b"old already locked\n");
    let newly_locked = scratch.write("project/newly-locked.txt", b"old then locked\n");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o444)).unwrap();
    let approval = ApprovalSet::new(
        &root,
        vec![
            approve(&locked, "old", "new"),
            approve(&newly_locked, "old", "new"),
        ],
    )
    .with_root_identity(FileIdentity::of_path(&root).unwrap());
    let report = apply_approved_with_hooks(
        &approval,
        &ApplyOptions::new(scratch.join("backups")),
        &NoOpenBuffers,
        &Cancellation::default(),
        &LockBeforeCommit,
    );

    assert_eq!(report.failed(), 2);
    assert_eq!(report.replaced(), 0);
    assert!(report.backups.entries.is_empty());
    assert_eq!(fs::read(&locked).unwrap(), b"old already locked\n");
    assert_eq!(fs::read(&newly_locked).unwrap(), b"old then locked\n");
    assert_no_temp_files(&root);
}

#[test]
fn t066_approved_explicit_codec_writes_selected_encoding_bytes() {
    use rustpad_storage::codec::Encoding as CodecEncoding;

    let scratch = Scratch::new("explicit-codec");
    let root = scratch.join("root");
    let path = scratch.write("root/ascii.txt", b"old text\n");
    let bytes = fs::read(&path).unwrap();
    let metadata = fs::metadata(&path).unwrap();
    let approved = ApprovedFile::new(
        &path,
        ContentFingerprint::of_bytes(&bytes, metadata.modified().ok()),
        FileFormat {
            encoding: Encoding::Utf8,
            line_ending: LineEnding::Lf,
        },
        vec![FileEdit::new(0..3, "ğ").with_original("old")],
    )
    .with_identity(FileIdentity::of_metadata(&metadata))
    .with_codec_encoding(Some(CodecEncoding::Windows1254));
    let report = apply_approved(
        &ApprovalSet::new(&root, vec![approved]),
        &ApplyOptions::new(scratch.join("backups")),
        &NoOpenBuffers,
        &Cancellation::default(),
    );
    assert_eq!(report.replaced(), 1);
    assert_eq!(
        fs::read(&path).unwrap(),
        CodecEncoding::Windows1254
            .encode_checked("ğ text\n")
            .unwrap()
    );
    assert_eq!(
        fs::read(&path).unwrap(),
        [0xF0, b' ', b't', b'e', b'x', b't', b'\n']
    );
}
