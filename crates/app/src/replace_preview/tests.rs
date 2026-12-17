use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rustpad_contracts::{DocumentId, Revision, Version};
use rustpad_search::{Cancellation, SearchError, SearchQuery};
use rustpad_storage::codec::Encoding as CodecEncoding;
use rustpad_storage::{Encoding, LineEnding};

use super::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "rustpad-t047-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn literal(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        case_sensitive: true,
        ..SearchQuery::default()
    }
}

fn pattern(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        case_sensitive: true,
        regex: true,
        ..SearchQuery::default()
    }
}

fn version(revision: u64) -> Version {
    Version {
        document: DocumentId::fresh(),
        revision: Revision(revision),
    }
}

fn hunk_view(file: &PreviewFile) -> Vec<(usize, usize, &str, &str)> {
    file.hunks()
        .iter()
        .map(|h| {
            (
                h.first_line,
                h.line_count,
                h.before.as_str(),
                h.after.as_str(),
            )
        })
        .collect()
}

fn snapshot(paths: &[&Path]) -> Vec<(Vec<u8>, TargetFingerprint)> {
    paths
        .iter()
        .map(|path| {
            (
                fs::read(path).unwrap(),
                TargetFingerprint::read(path).unwrap(),
            )
        })
        .collect()
}

#[test]
fn t047_literal_hunks_match_known_output() {
    let dir = TempDir::new("literal");
    let original = "alpha beta\nbeta gamma\nnone\nbeta beta\nBeta\n";
    let a = dir.write("src/a.txt", original.as_bytes());
    let request = PreviewRequest::new(literal("beta"), "BETA", vec![a.clone()]).with_root(&dir.0);
    let preview = build_preview(&request, &[], &Cancellation::default()).unwrap();

    assert_eq!(preview.files().len(), 1);
    let file = &preview.files()[0];
    assert_eq!(file.path(), a.as_path());
    assert_eq!(
        file.label(),
        Path::new("src").join("a.txt").display().to_string()
    );
    assert!(file.is_selected());
    assert_eq!(
        hunk_view(file),
        vec![
            (1, 1, "alpha beta", "alpha BETA"),
            (2, 1, "beta gamma", "BETA gamma"),
            (4, 1, "beta beta", "BETA BETA"),
        ]
    );
    assert_eq!(file.hunks()[2].edits, 2..4);
    assert_eq!(file.replacement_count(), 4);
    assert_eq!(
        preview.totals(),
        PreviewTotals {
            files: 1,
            hunks: 3,
            replacements: 4
        }
    );
    let bytes = fs::read(&a).unwrap();
    assert_eq!(
        file.proposed_text(&bytes).unwrap(),
        "alpha BETA\nBETA gamma\nnone\nBETA BETA\nBeta\n"
    );
    assert_eq!(file.proposed_text(b"something else"), None);
    assert_eq!(file.fingerprint(), TargetFingerprint::read(&a).unwrap());
    assert!(file.is_current().unwrap());
    assert_eq!(fs::read_to_string(&a).unwrap(), original);
}

#[test]
fn t047_regex_hunks_keep_encoding_and_crlf() {
    let dir = TempDir::new("regex");
    let text = "İzmir=1\r\nAnkara=22\r\n\r\nx\rİstanbul=3 Bursa=4\r\n";
    let bom = dir.write("bom.txt", &Encoding::Utf8Bom.encode(text));
    let utf16 = dir.write("wide.txt", &Encoding::Utf16LeBom.encode("Kars=36\n"));
    let request = PreviewRequest::new(
        pattern(r"(\w+)=(\d+)"),
        "$2:$1",
        vec![utf16.clone(), bom.clone()],
    );
    let preview = build_preview(&request, &[], &Cancellation::default()).unwrap();

    // Sorted by full path.
    let paths: Vec<&Path> = preview.files().iter().map(PreviewFile::path).collect();
    assert_eq!(paths, vec![bom.as_path(), utf16.as_path()]);

    let file = preview.file(&bom).unwrap();
    assert_eq!(file.format().encoding, Encoding::Utf8Bom);
    assert_eq!(file.format().line_ending, LineEnding::Mixed);
    assert_eq!(
        hunk_view(file),
        vec![
            (1, 1, "İzmir=1", "1:İzmir"),
            (2, 1, "Ankara=22", "22:Ankara"),
            (5, 1, "İstanbul=3 Bursa=4", "3:İstanbul 4:Bursa"),
        ]
    );
    assert_eq!(
        file.proposed_text(&fs::read(&bom).unwrap()).unwrap(),
        "1:İzmir\r\n22:Ankara\r\n\r\nx\r3:İstanbul 4:Bursa\r\n"
    );

    let wide = preview.file(&utf16).unwrap();
    assert_eq!(wide.format().encoding, Encoding::Utf16LeBom);
    assert_eq!(hunk_view(wide), vec![(1, 1, "Kars=36", "36:Kars")]);
    assert_eq!(
        preview.totals(),
        PreviewTotals {
            files: 2,
            hunks: 4,
            replacements: 5
        }
    );
}

#[test]
fn t047_multiline_match_spans_lines_in_one_hunk() {
    let edits = vec![PlannedEdit {
        range: 2..6,
        replacement: "E+TW".into(),
    }];
    let text = "one\ntwo\nthree\n";
    let hunks = build_hunks(text, &edits);
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].first_line, 1);
    assert_eq!(hunks[0].line_count, 2);
    assert_eq!(hunks[0].before, "one\ntwo");
    assert_eq!(hunks[0].after, "onE+TWo");
    assert_eq!(apply_edits(text, &edits), "onE+TWo\nthree\n");

    // A match ending with a line break does not pull in the next line.
    let edits = vec![PlannedEdit {
        range: 0..4,
        replacement: "1 ".into(),
    }];
    let hunks = build_hunks(text, &edits);
    assert_eq!(hunks[0].before, "one\n");
    assert_eq!(hunks[0].after, "1 ");
    assert_eq!(apply_edits(text, &edits), "1 two\nthree\n");

    // Through the regex engine as well.
    let dir = TempDir::new("multiline");
    let path = dir.write("m.txt", text.as_bytes());
    let request = PreviewRequest::new(pattern(r"e\ntw"), "E+TW", vec![path.clone()]);
    let preview = build_preview(&request, &[], &Cancellation::default()).unwrap();
    assert_eq!(
        hunk_view(&preview.files()[0]),
        vec![(1, 2, "one\ntwo", "onE+TWo")]
    );
}

#[test]
fn t047_excludes_unsaved_conflicts_and_unsupported_encodings() {
    let dir = TempDir::new("exclude");
    let dirty = dir.write("dirty.txt", b"beta\n");
    let stale = dir.write("stale.txt", b"beta on disk\n");
    let clean = dir.write("clean.txt", b"beta clean\n");
    let invalid = dir.write("invalid.txt", b"beta \xFF\n");
    let surrogate = dir.write("surrogate.txt", &[0xFF, 0xFE, b'b', 0, 0x00, 0xD8]);
    let binary = dir.write("binary.bin", b"beta\0beta");
    let large = dir.write("large.txt", b"beta beta beta beta");
    let none = dir.write("none.txt", b"gamma\n");
    let same = dir.write("same.txt", b"BETA\n");
    let missing = dir.0.join("missing.txt");

    let dirty_version = version(7);
    let stale_version = version(2);
    let clean_version = version(4);
    let open = vec![
        OpenBuffer {
            path: dirty.clone(),
            version: dirty_version,
            dirty: true,
            text: "beta edited\n".into(),
            encoding: CodecEncoding::Utf8,
        },
        OpenBuffer {
            path: stale.clone(),
            version: stale_version,
            dirty: false,
            text: "beta in tab\n".into(),
            encoding: CodecEncoding::Utf8,
        },
        OpenBuffer {
            path: clean.clone(),
            version: clean_version,
            dirty: false,
            text: "beta clean\n".into(),
            encoding: CodecEncoding::Utf8,
        },
    ];
    let files = vec![
        dirty.clone(),
        stale.clone(),
        clean.clone(),
        invalid.clone(),
        surrogate.clone(),
        binary.clone(),
        large.clone(),
        none.clone(),
        same.clone(),
        missing.clone(),
    ];
    let all: Vec<&Path> = files[..9].iter().map(PathBuf::as_path).collect();
    let before = snapshot(&all);

    let mut query = literal("beta");
    query.case_sensitive = false;
    let request = PreviewRequest::new(query, "BETA", files.clone()).with_max_file_size(Some(16));
    let preview = build_preview(&request, &open, &Cancellation::default()).unwrap();

    let included: Vec<&Path> = preview.files().iter().map(PreviewFile::path).collect();
    assert_eq!(included, vec![clean.as_path()]);
    assert_eq!(preview.files()[0].open_version(), Some(clean_version));
    assert_eq!(preview.unchanged(), &[none.clone(), same.clone()]);

    let reason = |path: &Path| {
        preview
            .excluded()
            .iter()
            .find(|e| e.path == path)
            .map(|e| e.reason.clone())
            .unwrap_or_else(|| panic!("{} not excluded", path.display()))
    };
    assert_eq!(
        reason(&dirty),
        ExclusionReason::UnsavedChanges {
            version: dirty_version
        }
    );
    assert_eq!(
        reason(&stale),
        ExclusionReason::ChangedOnDisk {
            version: stale_version
        }
    );
    assert!(matches!(
        reason(&invalid),
        ExclusionReason::UnsupportedEncoding(_)
    ));
    assert!(matches!(
        reason(&surrogate),
        ExclusionReason::UnsupportedEncoding(_)
    ));
    assert_eq!(reason(&binary), ExclusionReason::Binary);
    assert_eq!(
        reason(&large),
        ExclusionReason::TooLarge { len: 19, limit: 16 }
    );
    assert!(matches!(reason(&missing), ExclusionReason::Unreadable(_)));
    assert_eq!(preview.excluded().len(), 7);
    for excluded in preview.excluded() {
        assert!(!excluded.reason.to_string().is_empty());
    }

    // Excluded and unchanged files are not selectable.
    let mut preview = preview;
    assert!(!preview.set_selected(&dirty, true));
    assert!(!preview.set_selected(&none, true));
    assert_eq!(preview.toggle(&invalid), None);
    assert_eq!(preview.totals().files, 1);

    preview.cancel();
    assert_eq!(snapshot(&all), before);
    assert!(!missing.exists());
}

#[test]
fn t047_deselecting_files_updates_totals() {
    let dir = TempDir::new("select");
    let a = dir.write("a.txt", b"x x\nx\n");
    let b = dir.write("b.txt", b"x\n");
    let c = dir.write("c.txt", b"y x\n\nx\n");
    let request = PreviewRequest::new(literal("x"), "z", vec![c.clone(), a.clone(), b.clone()]);
    let mut preview = build_preview(&request, &[], &Cancellation::default()).unwrap();

    let all = PreviewTotals {
        files: 3,
        hunks: 5,
        replacements: 6,
    };
    assert_eq!(preview.totals(), all);
    assert_eq!(preview.available_totals(), all);

    assert!(preview.set_selected(&a, false));
    assert_eq!(
        preview.totals(),
        PreviewTotals {
            files: 2,
            hunks: 3,
            replacements: 3
        }
    );
    assert_eq!(preview.toggle(&c), Some(false));
    assert_eq!(
        preview.totals(),
        PreviewTotals {
            files: 1,
            hunks: 1,
            replacements: 1
        }
    );
    let selected: Vec<&Path> = preview.selected_files().map(PreviewFile::path).collect();
    assert_eq!(selected, vec![b.as_path()]);
    assert_eq!(preview.available_totals(), all);

    preview.select_all(false);
    assert_eq!(preview.totals(), PreviewTotals::default());
    assert_eq!(preview.toggle(&a), Some(true));
    assert_eq!(
        preview.totals(),
        PreviewTotals {
            files: 1,
            hunks: 2,
            replacements: 3
        }
    );
    preview.select_all(true);
    assert_eq!(preview.totals(), all);
    assert!(!preview.set_selected(&dir.0.join("unknown.txt"), false));
}

#[test]
fn t047_cancelling_leaves_every_target_byte_unchanged() {
    let dir = TempDir::new("cancel");
    let a = dir.write("a.txt", b"beta\r\nbeta\r\n");
    let b = dir.write("b.txt", &Encoding::Utf16BeBom.encode("beta\n"));
    let c = dir.write("c.txt", b"beta \xC3\n");
    let paths = [a.as_path(), b.as_path(), c.as_path()];
    let before = snapshot(&paths);
    let request = PreviewRequest::new(
        literal("beta"),
        "gamma",
        vec![a.clone(), b.clone(), c.clone()],
    );

    // Cancelled before the build: no preview, no change.
    let cancel = Cancellation::default();
    cancel.cancel();
    assert_eq!(
        build_preview(&request, &[], &cancel).unwrap_err(),
        SearchError::Cancelled
    );
    assert_eq!(snapshot(&paths), before);

    // Built, deselected, then cancelled by the user.
    let mut preview = build_preview(&request, &[], &Cancellation::default()).unwrap();
    assert_eq!(preview.totals().files, 2);
    preview.set_selected(&a, false);
    preview.cancel();
    assert_eq!(snapshot(&paths), before);
    let names: Vec<_> = fs::read_dir(&dir.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        names.len(),
        3,
        "no backup or temp file was created: {names:?}"
    );
}

#[test]
fn t047_fingerprint_detects_later_changes() {
    let dir = TempDir::new("fingerprint");
    let a = dir.write("a.txt", b"beta\n");
    let request = PreviewRequest::new(literal("beta"), "gamma", vec![a.clone()]);
    let preview = build_preview(&request, &[], &Cancellation::default()).unwrap();
    let file = preview.file(&a).unwrap();
    assert!(file.is_current().unwrap());
    assert_eq!(file.fingerprint().len, 5);
    assert_eq!(file.fingerprint().hash, content_hash(b"beta\n"));

    // Same length, different content.
    fs::write(&a, b"BETA\n").unwrap();
    assert!(!file.is_current().unwrap());
    assert_eq!(file.proposed_text(b"BETA\n"), None);
    fs::remove_file(&a).unwrap();
    assert!(file.is_current().is_err());
}

#[test]
fn t047_fingerprints_and_bounded_reads() {
    use rustpad_search::replace_files::{
        apply_approved, ApplyOptions, FileStatus, NoOpenBuffers, SkipReason,
    };
    use std::io;
    use std::sync::mpsc;
    use std::time::Duration;

    // The byte limit is enforced while reading, not only from metadata: an
    // endless source stops one byte past the limit.
    match read_limited(io::repeat(b'x'), Some(64)) {
        Err(ReadFailure::TooLarge { len, limit }) => {
            assert_eq!((len, limit), (65, 64));
        }
        other => panic!("unbounded source must be cut off: {other:?}"),
    }
    assert_eq!(
        read_limited(&b"12345678"[..], Some(8)).unwrap(),
        b"12345678".to_vec()
    );
    assert!(matches!(
        read_limited(&b"123456789"[..], Some(8)),
        Err(ReadFailure::TooLarge { len: 9, limit: 8 })
    ));

    let dir = TempDir::new("identity");
    let outside = TempDir::new("outside");
    let a = dir.write("a.txt", b"beta one\n");
    let c = dir.write("c.txt", b"beta two\n");
    let big = dir.write("big.txt", b"beta beta beta beta\n");
    let foreign = outside.write("foreign.txt", b"beta outside\n");
    let canonical_root = fs::canonicalize(&dir.0).unwrap();

    // The fingerprint carries the device and inode of the read descriptor.
    let fingerprint = TargetFingerprint::read(&a).unwrap();
    assert_eq!(fingerprint.len, 9);
    assert_eq!(fingerprint.hash, content_hash(b"beta one\n"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(&a).unwrap();
        assert_eq!(
            fingerprint.identity,
            Some(FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        );
        assert_ne!(
            fingerprint.identity,
            TargetFingerprint::read(&c).unwrap().identity,
            "distinct files have distinct identities"
        );
    }

    let mut files = vec![a.clone(), c.clone(), big.clone(), foreign.clone()];
    #[cfg(unix)]
    let link = {
        // A symlink inside the folder whose canonical target is outside it.
        let path = dir.0.join("link.txt");
        std::os::unix::fs::symlink(&foreign, &path).unwrap();
        files.push(path.clone());
        Some(path)
    };
    #[cfg(not(unix))]
    let link: Option<PathBuf> = None;
    #[cfg(unix)]
    let fifo = {
        // A FIFO with no writer: a blocking open would hang forever.
        let path = dir.0.join("pipe.txt");
        let status = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");
        files.push(path.clone());
        Some(path)
    };
    #[cfg(not(unix))]
    let fifo: Option<PathBuf> = None;
    let before = snapshot(&[a.as_path(), c.as_path(), big.as_path(), foreign.as_path()]);

    let request = PreviewRequest::new(literal("beta"), "gamma", files)
        .with_root(&dir.0)
        .with_max_file_size(Some(16));
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(build_preview(&request, &[], &Cancellation::default()));
    });
    let preview = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("preview reads must not block on a FIFO")
        .unwrap();

    let included: Vec<&Path> = preview.files().iter().map(PreviewFile::path).collect();
    assert_eq!(included, vec![a.as_path(), c.as_path()]);
    let reason = |path: &Path| {
        preview
            .excluded()
            .iter()
            .find(|e| e.path == path)
            .map(|e| e.reason.clone())
            .unwrap_or_else(|| panic!("{} not excluded", path.display()))
    };
    assert_eq!(
        reason(&big),
        ExclusionReason::TooLarge { len: 20, limit: 16 }
    );
    let canonical_foreign = fs::canonicalize(&foreign).unwrap();
    assert_eq!(
        reason(&foreign),
        ExclusionReason::OutsideRoot {
            resolved: canonical_foreign.clone()
        }
    );
    if let Some(link) = &link {
        assert_eq!(
            reason(link),
            ExclusionReason::OutsideRoot {
                resolved: canonical_foreign.clone()
            }
        );
    }
    if let Some(fifo) = &fifo {
        assert!(matches!(reason(fifo), ExclusionReason::Unreadable(_)));
    }
    assert_eq!(
        preview.excluded().len(),
        2 + 2 * usize::from(link.is_some())
    );
    assert_eq!(preview.root(), Some(canonical_root.as_path()));
    assert_eq!(
        preview.root_identity(),
        FileIdentity::of_path(&dir.0).unwrap()
    );

    // The approved identity reaches the T048 approval unchanged.
    let file_a = preview.file(&a).unwrap();
    assert_eq!(file_a.fingerprint(), fingerprint);
    let approvals = preview.approvals();
    assert_eq!(approvals.len(), 1);
    let approval = &approvals[0];
    assert_eq!(approval.root, canonical_root);
    assert_eq!(approval.root_identity, preview.root_identity());
    assert_eq!(approval.files.len(), 2);
    let approved_a = approval.files.iter().find(|f| f.path == a).unwrap();
    assert_eq!(approved_a.identity, fingerprint.identity);
    assert_eq!(approved_a.fingerprint, fingerprint.content());
    assert_eq!(approved_a.format, file_a.format());
    assert!(approved_a.selected);
    assert_eq!(approved_a.edits.len(), 1);
    assert_eq!(approved_a.edits[0].range, 0..4);
    assert_eq!(approved_a.edits[0].replacement, "gamma");
    assert_eq!(
        snapshot(&[a.as_path(), c.as_path(), big.as_path(), foreign.as_path()]),
        before
    );

    #[cfg(unix)]
    {
        // Swap a.txt for a different inode with identical bytes: the content
        // still matches, but the identity does not, so neither the preview
        // nor the T048 writer accepts it.
        let swapped = dir.write("a.txt.new", b"beta one\n");
        fs::rename(&swapped, &a).unwrap();
        let after_swap = TargetFingerprint::read(&a).unwrap();
        assert!(after_swap.same_content(&fingerprint));
        assert_ne!(after_swap.identity, fingerprint.identity);
        assert!(!file_a.is_current().unwrap());

        let backups = TempDir::new("identity-backups");
        let report = apply_approved(
            approval,
            &ApplyOptions::new(&backups.0),
            &NoOpenBuffers,
            &Cancellation::default(),
        );
        assert_eq!(report.selected(), 2);
        let outcome_a = report.outcome(&a).unwrap();
        assert!(
            matches!(
                outcome_a.status,
                FileStatus::Skipped(SkipReason::IdentityChanged { expected, .. })
                    if expected == fingerprint.identity
            ),
            "{:?}",
            outcome_a.status
        );
        assert_eq!(fs::read(&a).unwrap(), b"beta one\n");
        assert!(matches!(
            report.outcome(&c).unwrap().status,
            FileStatus::Replaced {
                replacements: 1,
                ..
            }
        ));
        assert_eq!(fs::read(&c).unwrap(), b"gamma two\n");
        assert_eq!(fs::read(&foreign).unwrap(), b"beta outside\n");
    }
}

#[test]
fn t047_all_open_tabs_for_a_path_are_checked() {
    let dir = TempDir::new("duplicate-tabs");
    let path = dir.write("f.txt", b"beta\n");
    let request = PreviewRequest::new(literal("beta"), "gamma", vec![path.clone()]);

    let clean = version(1);
    let dirty = version(2);
    let open = vec![
        OpenBuffer {
            path: path.clone(),
            version: clean,
            dirty: false,
            text: "beta\n".into(),
            encoding: CodecEncoding::Utf8,
        },
        OpenBuffer {
            path: path.clone(),
            version: dirty,
            dirty: true,
            text: "beta draft\n".into(),
            encoding: CodecEncoding::Utf8,
        },
    ];
    let preview = build_preview(&request, &open, &Cancellation::default()).unwrap();
    assert!(preview.files().is_empty());
    assert_eq!(preview.excluded().len(), 1);
    assert_eq!(preview.excluded()[0].path, path);
    assert_eq!(
        preview.excluded()[0].reason,
        ExclusionReason::UnsavedChanges { version: dirty }
    );

    let stale = version(3);
    let open = vec![
        OpenBuffer {
            path: path.clone(),
            version: clean,
            dirty: false,
            text: "beta\n".into(),
            encoding: CodecEncoding::Utf8,
        },
        OpenBuffer {
            path: path.clone(),
            version: stale,
            dirty: false,
            text: "beta in tab\n".into(),
            encoding: CodecEncoding::Utf8,
        },
    ];
    let preview = build_preview(&request, &open, &Cancellation::default()).unwrap();
    assert!(preview.files().is_empty());
    assert_eq!(
        preview.excluded()[0].reason,
        ExclusionReason::ChangedOnDisk { version: stale }
    );

    let other_clean = version(4);
    let open = vec![
        OpenBuffer {
            path: path.clone(),
            version: clean,
            dirty: false,
            text: "beta\n".into(),
            encoding: CodecEncoding::Utf8,
        },
        OpenBuffer {
            path: path.clone(),
            version: other_clean,
            dirty: false,
            text: "beta\n".into(),
            encoding: CodecEncoding::Utf8,
        },
    ];
    let preview = build_preview(&request, &open, &Cancellation::default()).unwrap();
    assert_eq!(preview.files().len(), 1);
    assert_eq!(preview.files()[0].open_version(), Some(clean));
    assert_eq!(
        preview.files()[0].open_versions().to_vec(),
        vec![clean, other_clean]
    );
    let approvals = preview.approvals();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].files[0].open_version, Some(clean));
    assert_eq!(
        approvals[0].files[0].open_versions,
        vec![clean, other_clean]
    );
}

#[test]
fn t047_walker_skips_become_preview_exclusions() {
    use rustpad_search::walk::{walk, WalkOptions};

    let dir = TempDir::new("walker-diagnostics");
    let good = dir.write("a.txt", b"beta\n");
    let binary = dir.write("blob.bin", b"beta\0data");
    let invalid = dir.write("bad.txt", b"beta \xFF\n");
    let large = dir.write("large.txt", b"beta beta beta beta");
    let cancel = Cancellation::default();
    let walked = walk(
        [dir.0.as_path()],
        &WalkOptions::default().with_max_file_size(Some(16)),
        &cancel,
    )
    .unwrap();
    let files: Vec<PathBuf> = walked.paths().map(Path::to_path_buf).collect();
    assert!(files.contains(&good));
    let request = PreviewRequest::new(literal("beta"), "gamma", files)
        .with_root(&dir.0)
        .with_max_file_size(Some(16));
    let mut preview = build_preview(&request, &[], &cancel).unwrap();
    preview.add_walk_diagnostics(&walked);

    assert_eq!(preview.files().len(), 1);
    assert_eq!(preview.files()[0].path(), good.as_path());
    let reason = |path: &Path| {
        preview
            .excluded()
            .iter()
            .find(|entry| entry.path == path)
            .map(|entry| entry.reason.clone())
    };
    assert_eq!(reason(&binary), Some(ExclusionReason::Binary));
    assert!(matches!(
        reason(&invalid),
        Some(ExclusionReason::UnsupportedEncoding(_))
    ));
    assert_eq!(
        reason(&large),
        Some(ExclusionReason::TooLarge { len: 19, limit: 16 })
    );
    assert_eq!(preview.excluded().len(), 3);
    // Re-applying the same diagnostics does not duplicate rows.
    preview.add_walk_diagnostics(&walked);
    assert_eq!(preview.excluded().len(), 3);
}

#[test]
fn t047_duplicates_and_query_errors() {
    let dir = TempDir::new("dupes");
    let a = dir.write("a.txt", b"beta\n");
    let alias = dir.0.join(".").join("a.txt");
    let request = PreviewRequest::new(literal("beta"), "gamma", vec![a.clone(), alias, a.clone()]);
    let preview = build_preview(&request, &[], &Cancellation::default()).unwrap();
    assert_eq!(preview.files().len(), 1);
    assert_eq!(preview.totals().replacements, 1);

    let empty = PreviewRequest::new(literal(""), "x", vec![a.clone()]);
    assert!(matches!(
        build_preview(&empty, &[], &Cancellation::default()),
        Err(SearchError::InvalidQuery(_))
    ));
    let bad_pattern = PreviewRequest::new(pattern("(unclosed"), "x", vec![a.clone()]);
    assert!(matches!(
        build_preview(&bad_pattern, &[], &Cancellation::default()),
        Err(SearchError::InvalidQuery(_))
    ));
    let bad_replacement = PreviewRequest::new(pattern("(b)eta"), "$9", vec![a.clone()]);
    assert!(matches!(
        build_preview(&bad_replacement, &[], &Cancellation::default()),
        Err(SearchError::InvalidReplacement(_))
    ));
    assert_eq!(fs::read(&a).unwrap(), b"beta\n");
}

#[test]
fn t066_preview_preserves_explicit_open_codec_for_ascii_file() {
    let dir = TempDir::new("explicit-codec");
    let path = dir.write("ascii.txt", b"old text\n");
    let open = vec![OpenBuffer {
        path: path.clone(),
        version: version(1),
        dirty: false,
        text: "old text\n".into(),
        encoding: CodecEncoding::Windows1254,
    }];
    let request = PreviewRequest::new(literal("old"), "ğ", vec![path.clone()]);
    let preview = build_preview(&request, &open, &Cancellation::default()).unwrap();
    let file = preview.file(&path).expect("eligible target");
    assert_eq!(file.encoding(), CodecEncoding::Windows1254);
    assert_eq!(file.format().encoding, Encoding::Utf8);
    assert_eq!(file.proposed_text(b"old text\n").unwrap(), "ğ text\n");
    let approvals = preview.approvals();
    assert_eq!(approvals.len(), 1);
    assert_eq!(
        approvals[0].files[0].codec,
        Some(CodecEncoding::Windows1254)
    );
    assert_eq!(fs::read(&path).unwrap(), b"old text\n");
}

#[test]
fn t066_preview_excludes_conflicting_open_codecs() {
    let dir = TempDir::new("codec-conflict");
    let path = dir.write("ascii.txt", b"old\n");
    let open = vec![
        OpenBuffer {
            path: path.clone(),
            version: version(1),
            dirty: false,
            text: "old\n".into(),
            encoding: CodecEncoding::Utf8,
        },
        OpenBuffer {
            path: path.clone(),
            version: version(2),
            dirty: false,
            text: "old\n".into(),
            encoding: CodecEncoding::Windows1254,
        },
    ];
    let request = PreviewRequest::new(literal("old"), "new", vec![path.clone()]);
    let preview = build_preview(&request, &open, &Cancellation::default()).unwrap();
    assert!(preview.files().is_empty());
    assert!(matches!(
        preview.excluded()[0].reason,
        ExclusionReason::UnsupportedEncoding(_)
    ));
    assert_eq!(fs::read(&path).unwrap(), b"old\n");
}
