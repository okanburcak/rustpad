use super::*;

use std::fs;
use std::io::{self, BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t053-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn journal_root(&self) -> PathBuf {
        self.0.join("profile").join("journal")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open(root: &Path) -> Journal {
    Journal::open(root, RetentionPolicy::default()).unwrap()
}

fn request<'a>(
    id: DraftId,
    source: u64,
    meta: &'a DraftMeta,
    text: &'a str,
) -> SnapshotRequest<'a> {
    SnapshotRequest {
        id,
        source_revision: source,
        meta,
        text,
    }
}

fn write(
    journal: &Journal,
    id: DraftId,
    source: u64,
    meta: &DraftMeta,
    text: &str,
) -> JournalRevision {
    match journal.snapshot(request(id, source, meta, text)).unwrap() {
        SnapshotOutcome::Written(receipt) => receipt.revision,
        other => panic!("expected a written snapshot, got {other:?}"),
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

fn draft_dir(root: &Path, id: DraftId) -> PathBuf {
    root.join(DRAFTS).join(id.to_string())
}

fn revs(values: &[u64]) -> Vec<JournalRevision> {
    values.iter().copied().map(JournalRevision).collect()
}

// ---------------------------------------------------------------------------
// Record format
// ---------------------------------------------------------------------------

#[test]
fn t053_crc_and_draft_ids() {
    assert_eq!(format::crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(format::crc32(b""), 0);
    let a = DraftId::generate();
    let b = DraftId::generate();
    assert_ne!(a, b);
    assert_eq!(a.to_string().len(), 32);
    assert_eq!(a.to_string().parse::<DraftId>(), Ok(a));
    let bad: Vec<String> = vec![
        String::new(),
        "abc".into(),
        "A".repeat(32),
        "g".repeat(32),
        format!("+{}", "0".repeat(31)),
        format!("{}/", "0".repeat(31)),
    ];
    for bad in &bad {
        assert_eq!(bad.parse::<DraftId>(), Err(InvalidDraftId), "{bad:?}");
    }
}

#[test]
fn t053_record_round_trip_and_partial_records_are_rejected() {
    let meta = DraftMeta {
        origin: Some(PathBuf::from("/tmp/örnek.json")),
        title: "örnek.json".into(),
        encoding: Some("windows-1254".into()),
        base: Some(BaseFingerprint {
            len: 42,
            modified_ns: 1_700_000_000_123_456_789,
        }),
        disk_encoding: Some("utf-8".into()),
    };
    let record = format::RecordRef {
        id: DraftId(0x1234),
        revision: JournalRevision(7),
        source_revision: 99,
        created_ms: 1_234,
        meta: &meta,
        text: "{\"İ😀\": 1}\r\n",
    };
    let bytes = format::encode(&record);
    let decoded = format::decode(&bytes).unwrap();
    assert_eq!(
        decoded,
        DraftSnapshot {
            id: DraftId(0x1234),
            revision: JournalRevision(7),
            source_revision: 99,
            created_ms: 1_234,
            meta: meta.clone(),
            text: "{\"İ😀\": 1}\r\n".into(),
        }
    );
    // Every possible torn write is rejected.
    for len in 0..bytes.len() {
        assert!(
            format::decode(&bytes[..len]).is_err(),
            "prefix {len} accepted"
        );
    }
    // Every single-bit flip is rejected.
    for i in 0..bytes.len() {
        let mut flipped = bytes.clone();
        flipped[i] ^= 0x01;
        assert!(
            format::decode(&flipped).is_err(),
            "bit flip at {i} accepted"
        );
    }
    let mut extended = bytes.clone();
    extended.extend_from_slice(b"\nEND");
    assert!(format::decode(&extended).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let raw = std::ffi::OsStr::from_bytes(b"/tmp/\xFFbad\xFE.txt");
        let odd = DraftMeta {
            origin: Some(PathBuf::from(raw)),
            ..DraftMeta::untitled("odd")
        };
        let bytes = format::encode(&format::RecordRef {
            meta: &odd,
            ..record
        });
        assert_eq!(
            format::decode(&bytes)
                .unwrap()
                .meta
                .origin
                .unwrap()
                .as_os_str(),
            raw
        );
    }
}

#[test]
fn t066_disk_encoding_is_kept_apart_from_save_encoding_and_old_records_decode() {
    // A draft with a pending "Save with Encoding" conversion records both
    // the codec of the bytes on disk and the codec of the next save.
    let converting = DraftMeta {
        encoding: Some("windows-1254".into()),
        disk_encoding: Some("utf-8".into()),
        ..DraftMeta::untitled("İstanbul.txt")
    };
    let record = format::RecordRef {
        id: DraftId(0x66),
        revision: JournalRevision(1),
        source_revision: 3,
        created_ms: 9,
        meta: &converting,
        text: "İstanbul ışık\n",
    };
    let bytes = format::encode(&record);
    let decoded = format::decode(&bytes).unwrap();
    assert_eq!(decoded.meta.encoding.as_deref(), Some("windows-1254"));
    assert_eq!(decoded.meta.disk_encoding.as_deref(), Some("utf-8"));
    for len in 0..bytes.len() {
        assert!(format::decode(&bytes[..len]).is_err(), "prefix {len}");
    }

    // Records without the field keep the earlier layout byte for byte and
    // decode with `disk_encoding == None`.
    let legacy = DraftMeta {
        disk_encoding: None,
        ..converting.clone()
    };
    let legacy_bytes = format::encode(&format::RecordRef {
        meta: &legacy,
        ..record
    });
    assert_eq!(legacy_bytes.len() + 1 + 8 + "utf-8".len(), bytes.len());
    let decoded = format::decode(&legacy_bytes).unwrap();
    assert_eq!(decoded.meta, legacy);
}

// ---------------------------------------------------------------------------
// Snapshots and recovery
// ---------------------------------------------------------------------------

#[test]
fn t053_untitled_and_dirty_buffers_are_snapshotted_privately_away_from_originals() {
    let scratch = Scratch::new("private");
    let docs = scratch.path().join("docs");
    fs::create_dir(&docs).unwrap();
    let original = docs.join("report.txt");
    fs::write(&original, b"original\n").unwrap();

    let root = scratch.journal_root();
    let named = DraftId::generate();
    let untitled = DraftId::generate();
    let named_meta = DraftMeta {
        encoding: Some("UTF-8".into()),
        ..DraftMeta::for_file(&original, "report.txt")
    };
    let untitled_meta = DraftMeta::untitled("Untitled 1");
    {
        let journal = open(&root);
        assert_eq!(
            write(&journal, named, 1, &named_meta, "original\nedited ü\n"),
            JournalRevision(1)
        );
        assert_eq!(
            write(&journal, untitled, 1, &untitled_meta, "scratch 🌊"),
            JournalRevision(1)
        );
        assert_eq!(journal.status(), JournalStatus::Healthy);
    }

    // The originals are never touched and nothing is written beside them.
    assert_eq!(names(&docs), vec!["report.txt"]);
    assert_eq!(fs::read(&original).unwrap(), b"original\n");

    let journal = open(&root);
    let recovery = journal.recover().unwrap();
    assert_eq!(recovery.drafts.len(), 2);
    assert!(recovery.unrecoverable.is_empty());
    let recovered = recovery.draft(named).unwrap();
    assert_eq!(recovered.snapshot.text, "original\nedited ü\n");
    assert_eq!(recovered.snapshot.meta, named_meta);
    assert_eq!(
        recovered.snapshot.meta.base,
        Some(BaseFingerprint::of(&original).unwrap())
    );
    let recovered = recovery.draft(untitled).unwrap();
    assert_eq!(recovered.snapshot.text, "scratch 🌊");
    assert_eq!(recovered.snapshot.meta.origin, None);
    assert_eq!(recovered.snapshot.meta.title, "Untitled 1");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&root.join(DRAFTS)), 0o700);
        assert_eq!(mode(&root.join(BACKUPS)), 0o700);
        assert_eq!(mode(&draft_dir(&root, named)), 0o700);
        assert_eq!(
            mode(&draft_dir(&root, named).join(JournalRevision(1).file_name())),
            0o600
        );
    }
}

#[cfg(unix)]
#[test]
fn t053_symlinked_or_non_directory_roots_are_refused() {
    let scratch = Scratch::new("symlink");
    let real = scratch.path().join("real");
    fs::create_dir(&real).unwrap();
    let link = scratch.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(Journal::open(&link, RetentionPolicy::default()).is_err());
    let file = scratch.path().join("file");
    fs::write(&file, b"x").unwrap();
    assert!(Journal::open(&file, RetentionPolicy::default()).is_err());
    assert!(names(&real).is_empty());

    let bad = RetentionPolicy {
        max_revisions_per_draft: 0,
        ..RetentionPolicy::default()
    };
    assert!(matches!(
        Journal::open(scratch.path().join("j"), bad),
        Err(JournalError::InvalidPolicy(_))
    ));
}

#[test]
fn t053_revision_ids_are_monotonic_and_stale_or_unchanged_requests_do_not_write() {
    let scratch = Scratch::new("revisions");
    let journal = open(&scratch.journal_root());
    let id = DraftId::generate();
    let meta = DraftMeta::untitled("Untitled");
    assert_eq!(write(&journal, id, 1, &meta, "a"), JournalRevision(1));
    assert_eq!(
        journal.snapshot(request(id, 1, &meta, "late")).unwrap(),
        SnapshotOutcome::Skipped(SkipReason::Stale)
    );
    assert_eq!(
        journal.snapshot(request(id, 0, &meta, "older")).unwrap(),
        SnapshotOutcome::Skipped(SkipReason::Stale)
    );
    let unchanged = journal.snapshot(request(id, 2, &meta, "a")).unwrap();
    assert_eq!(unchanged, SnapshotOutcome::Unchanged(JournalRevision(1)));
    assert_eq!(unchanged.confirmed_revision(), Some(JournalRevision(1)));
    // A metadata change alone is a new revision (e.g. Save As target chosen).
    let renamed = DraftMeta::untitled("Renamed");
    assert_eq!(write(&journal, id, 3, &renamed, "a"), JournalRevision(2));
    assert_eq!(write(&journal, id, 4, &renamed, "ab"), JournalRevision(3));
    assert_eq!(journal.history(id).unwrap(), revs(&[1, 2, 3]));
    let first = journal.load_revision(id, JournalRevision(1)).unwrap();
    assert_eq!((first.text.as_str(), first.source_revision), ("a", 1));
    assert!(journal.load_revision(id, JournalRevision(9)).is_err());
}

#[test]
fn t053_recovered_draft_continues_its_revision_sequence() {
    let scratch = Scratch::new("continue");
    let root = scratch.journal_root();
    let id = DraftId::generate();
    let meta = DraftMeta::untitled("Untitled");
    {
        let journal = open(&root);
        for source in 1..=3 {
            write(&journal, id, source, &meta, &format!("v{source}"));
        }
    }
    let journal = open(&root);
    let recovery = journal.recover().unwrap();
    assert_eq!(
        recovery.draft(id).unwrap().snapshot.revision,
        JournalRevision(3)
    );
    assert_eq!(recovery.draft(id).unwrap().history, revs(&[1, 2]));
    // The new process restarts editor revisions at 1 without clobbering.
    assert_eq!(
        write(&journal, id, 1, &meta, "next session"),
        JournalRevision(4)
    );
    // Writing without calling recover() first also continues the sequence.
    let other = open(&root);
    assert_eq!(
        write(&other, id, 1, &meta, "third session"),
        JournalRevision(5)
    );
    assert_eq!(journal.history(id).unwrap(), revs(&[1, 2, 3, 4, 5]));
}

#[test]
fn t053_failed_partial_write_keeps_last_confirmed_revision() {
    let scratch = Scratch::new("partial");
    let root = scratch.journal_root();
    let journal = open(&root);
    let id = DraftId::generate();
    let meta = DraftMeta::untitled("Untitled");
    write(&journal, id, 1, &meta, "first confirmed");

    for after_bytes in [0, 10, usize::MAX] {
        journal.set_write_fault(Some(WriteFault {
            after_bytes,
            disk_full: false,
            times: 1,
        }));
        let error = journal
            .snapshot(request(
                id,
                2 + after_bytes.min(1_000) as u64,
                &meta,
                "never confirmed",
            ))
            .unwrap_err();
        assert!(matches!(error, JournalError::Io { .. }), "{error:?}");
        assert!(!error.is_disk_full());
        assert!(matches!(journal.status(), JournalStatus::Failed { .. }));
        assert!(journal
            .status()
            .user_message()
            .unwrap()
            .contains("only kept in memory"));
        // No temporary file and no new revision.
        assert_eq!(
            names(&draft_dir(&root, id)),
            vec![JournalRevision(1).file_name()]
        );
        let recovery = open(&root).recover().unwrap();
        assert_eq!(recovery.draft(id).unwrap().snapshot.text, "first confirmed");
    }

    // The failed attempts did not consume a revision ID.
    assert_eq!(
        write(&journal, id, 2_000, &meta, "second"),
        JournalRevision(2)
    );
    assert_eq!(journal.status(), JournalStatus::Healthy);
}

#[test]
fn t053_torn_and_corrupt_records_fall_back_and_are_preserved() {
    let scratch = Scratch::new("torn");
    let root = scratch.journal_root();
    let id = DraftId::generate();
    let meta = DraftMeta::untitled("Untitled");
    {
        let journal = open(&root);
        write(&journal, id, 1, &meta, "one");
        write(&journal, id, 2, &meta, "two");
    }
    let dir = draft_dir(&root, id);
    let encode = |revision: u64, text: &str| {
        format::encode(&format::RecordRef {
            id,
            revision: JournalRevision(revision),
            source_revision: revision,
            created_ms: 1,
            meta: &meta,
            text,
        })
    };
    // Revision 3 was torn mid-write (e.g. power loss on a filesystem that
    // reordered the rename), revision 4 was damaged on disk, and an
    // interrupted writer left a temporary file behind.
    let torn = encode(3, "three, torn");
    fs::write(
        dir.join(JournalRevision(3).file_name()),
        &torn[..torn.len() / 2],
    )
    .unwrap();
    let mut damaged = encode(4, "four, damaged");
    let middle = damaged.len() / 2;
    damaged[middle] ^= 0x40;
    fs::write(dir.join(JournalRevision(4).file_name()), &damaged).unwrap();
    // A record copied from another draft must not be accepted either.
    let foreign = format::encode(&format::RecordRef {
        id: DraftId(1),
        revision: JournalRevision(5),
        source_revision: 5,
        created_ms: 1,
        meta: &meta,
        text: "foreign",
    });
    fs::write(dir.join(JournalRevision(5).file_name()), &foreign).unwrap();
    fs::write(dir.join(".tmp-424242-0"), b"RustPadDraftV1\npartial").unwrap();
    fs::write(root.join(BACKUPS).join(".tmp-424242-1"), b"partial").unwrap();

    let journal = open(&root);
    assert!(!names(&dir).iter().any(|n| n.starts_with(".tmp-")));
    assert!(names(&root.join(BACKUPS)).is_empty());

    let recovery = journal.recover().unwrap();
    let draft = recovery.draft(id).unwrap();
    assert_eq!(draft.snapshot.text, "two");
    assert_eq!(draft.snapshot.revision, JournalRevision(2));
    assert_eq!(draft.history, revs(&[1]));
    assert_eq!(draft.quarantined.len(), 3);
    assert_eq!(
        fs::read(dir.join(format!("{:016x}{CORRUPT_SUFFIX}", 3))).unwrap(),
        &torn[..torn.len() / 2],
        "damaged bytes are preserved, not deleted"
    );

    // New writes never reuse a quarantined revision ID.
    assert_eq!(
        write(&journal, id, 10, &meta, "after recovery"),
        JournalRevision(6)
    );
    let again = open(&root).recover().unwrap();
    let draft = again.draft(id).unwrap();
    assert_eq!(draft.snapshot.text, "after recovery");
    assert_eq!(draft.quarantined.len(), 3);

    // A draft with only damaged records is reported, and its files kept.
    let lost = DraftId::generate();
    let lost_dir = draft_dir(&root, lost);
    fs::create_dir_all(&lost_dir).unwrap();
    fs::write(
        lost_dir.join(JournalRevision(1).file_name()),
        b"RustPadDraftV1\n",
    )
    .unwrap();
    let recovery = open(&root).recover().unwrap();
    assert!(recovery.draft(lost).is_none());
    assert_eq!(recovery.unrecoverable.len(), 1);
    assert_eq!(recovery.unrecoverable[0].id, lost);
    assert!(recovery.unrecoverable[0].files[0].exists());
}

// ---------------------------------------------------------------------------
// Full disks
// ---------------------------------------------------------------------------

#[test]
fn t053_full_disk_is_reported_visibly_and_never_loses_the_last_revision() {
    let scratch = Scratch::new("diskfull");
    let root = scratch.journal_root();
    let journal = open(&root);
    let id = DraftId::generate();
    let meta = DraftMeta::untitled("Untitled");
    for source in 1..=3 {
        write(&journal, id, source, &meta, &format!("v{source}"));
    }
    // Another document leaves a backup behind.
    let saved = DraftId::generate();
    write(&journal, saved, 1, &meta, "saved");
    journal.mark_saved(saved, 1).unwrap();
    assert_eq!(journal.backups().unwrap().len(), 1);

    // First attempt hits ENOSPC; backups and old history are released
    // and the retry succeeds.
    journal.set_write_fault(Some(WriteFault {
        after_bytes: 7,
        disk_full: true,
        times: 1,
    }));
    let receipt = match journal.snapshot(request(id, 4, &meta, "v4")).unwrap() {
        SnapshotOutcome::Written(receipt) => receipt,
        other => panic!("{other:?}"),
    };
    assert_eq!(receipt.revision, JournalRevision(4));
    assert!(receipt.reclaimed_bytes > 0);
    assert!(journal.backups().unwrap().is_empty());
    assert_eq!(journal.history(id).unwrap(), revs(&[3, 4]));
    assert_eq!(journal.status(), JournalStatus::Healthy);

    // The disk stays full: the error is surfaced and the status says so.
    journal.set_write_fault(Some(WriteFault {
        after_bytes: 3,
        disk_full: true,
        times: 2,
    }));
    let error = journal.snapshot(request(id, 5, &meta, "v5")).unwrap_err();
    assert!(error.is_disk_full(), "{error:?}");
    assert!(error.to_string().contains("no space left"));
    let status = journal.status();
    assert!(matches!(status, JournalStatus::DiskFull { .. }));
    assert!(status.user_message().unwrap().contains("disk is full"));
    assert_eq!(
        names(&draft_dir(&root, id)),
        vec![JournalRevision(4).file_name()]
    );

    // Nothing left to release: fail fast without deleting the last revision.
    journal.set_write_fault(Some(WriteFault {
        after_bytes: 0,
        disk_full: true,
        times: 5,
    }));
    assert!(journal
        .snapshot(request(id, 6, &meta, "v6"))
        .unwrap_err()
        .is_disk_full());
    assert_eq!(
        names(&draft_dir(&root, id)),
        vec![JournalRevision(4).file_name()]
    );
    let recovery = open(&root).recover().unwrap();
    assert_eq!(recovery.draft(id).unwrap().snapshot.text, "v4");

    // Space comes back: the next snapshot succeeds and the warning clears.
    journal.set_write_fault(None);
    assert_eq!(write(&journal, id, 7, &meta, "v7"), JournalRevision(5));
    assert_eq!(journal.status(), JournalStatus::Healthy);
    assert_eq!(journal.status().user_message(), None);
}

// ---------------------------------------------------------------------------
// Saving, retention and discarding
// ---------------------------------------------------------------------------

#[test]
fn t053_save_cleans_up_covered_revisions_and_keeps_newer_edits() {
    let scratch = Scratch::new("save");
    let docs = scratch.path().join("docs");
    fs::create_dir(&docs).unwrap();
    let original = docs.join("a.txt");
    fs::write(&original, b"").unwrap();
    let root = scratch.journal_root();
    let journal = open(&root);
    let id = DraftId::generate();
    let meta = DraftMeta::for_file(&original, "a.txt");
    write(&journal, id, 1, &meta, "a");
    write(&journal, id, 2, &meta, "ab");
    write(&journal, id, 3, &meta, "abc");

    // The save captured editor revision 2 while revision 3 was typed.
    let cleanup = journal.mark_saved(id, 2).unwrap();
    assert_eq!(cleanup.removed, 1);
    assert_eq!(cleanup.remaining, 1);
    let backup = cleanup.backup.expect("covered revision becomes a backup");
    assert_eq!(backup.revision, JournalRevision(2));
    assert_eq!(journal.history(id).unwrap(), revs(&[3]));
    assert_eq!(journal.load_backup(&backup).unwrap().text, "ab");
    assert_eq!(
        journal.snapshot(request(id, 2, &meta, "ab")).unwrap(),
        SnapshotOutcome::Skipped(SkipReason::AlreadySaved)
    );

    // Saving the newest text removes the draft entirely.
    let cleanup = journal.mark_saved(id, 3).unwrap();
    assert_eq!(cleanup.remaining, 0);
    assert!(!draft_dir(&root, id).exists());
    assert_eq!(journal.backups().unwrap().len(), 2);
    assert_eq!(journal.backups().unwrap()[0].revision, JournalRevision(3));
    assert!(open(&root).recover().unwrap().drafts.is_empty());
    // Backups live in the profile, never beside the original.
    assert_eq!(names(&docs), vec!["a.txt"]);

    // Editing after the save journals again with a fresh revision.
    assert_eq!(write(&journal, id, 4, &meta, "abcd"), JournalRevision(4));
}

#[test]
fn t053_save_after_restart_covers_recovered_revisions() {
    let scratch = Scratch::new("save-restart");
    let root = scratch.journal_root();
    let id = DraftId::generate();
    let meta = DraftMeta::untitled("Untitled");
    {
        let journal = open(&root);
        write(&journal, id, 41, &meta, "recovered text");
    }
    let journal = open(&root);
    assert!(journal.recover().unwrap().draft(id).is_some());
    // New process, editor revisions restart; the user saves right away.
    let cleanup = journal.mark_saved(id, 0).unwrap();
    assert_eq!(cleanup.remaining, 0);
    assert!(cleanup.backup.is_some());
    assert!(journal.recover().unwrap().drafts.is_empty());
}

#[test]
fn t053_retention_limits_bound_history_and_backups() {
    let scratch = Scratch::new("retention");
    let policy = RetentionPolicy {
        max_revisions_per_draft: 3,
        max_bytes_per_draft: u64::MAX,
        max_backups: 2,
        max_backup_bytes: u64::MAX,
    };
    let journal = Journal::open(scratch.path().join("count"), policy).unwrap();
    let id = DraftId::generate();
    let meta = DraftMeta::untitled("Untitled");
    for source in 1..=6 {
        write(&journal, id, source, &meta, &format!("v{source}"));
    }
    assert_eq!(journal.history(id).unwrap(), revs(&[4, 5, 6]));
    assert_eq!(
        journal.recover().unwrap().draft(id).unwrap().snapshot.text,
        "v6"
    );

    // Backup count is bounded and the oldest backups go first.
    let mut saved = Vec::new();
    for n in 0..4 {
        let other = DraftId::generate();
        write(&journal, other, 1, &meta, &format!("saved {n}"));
        journal.mark_saved(other, 1).unwrap();
        saved.push(other);
    }
    let backups = journal.backups().unwrap();
    assert_eq!(backups.len(), 2);
    assert_eq!(backups[0].id, saved[3]);
    assert_eq!(backups[1].id, saved[2]);
    assert_eq!(journal.load_backup(&backups[1]).unwrap().text, "saved 2");

    // Byte limits: history shrinks, but the newest revision always stays.
    let policy = RetentionPolicy {
        max_revisions_per_draft: 100,
        max_bytes_per_draft: 3_000,
        max_backups: 0,
        max_backup_bytes: 0,
    };
    let journal = Journal::open(scratch.path().join("bytes"), policy).unwrap();
    for source in 1..=5 {
        write(
            &journal,
            id,
            source,
            &meta,
            &"x".repeat(1_000 + source as usize),
        );
    }
    assert_eq!(journal.history(id).unwrap(), revs(&[4, 5]));
    write(&journal, id, 6, &meta, &"y".repeat(10_000));
    assert_eq!(journal.history(id).unwrap(), revs(&[6]));
    assert_eq!(
        journal
            .recover()
            .unwrap()
            .draft(id)
            .unwrap()
            .snapshot
            .text
            .len(),
        10_000
    );
    // Backups disabled: saving just cleans up.
    let cleanup = journal.mark_saved(id, 6).unwrap();
    assert_eq!(cleanup.backup, None);
    assert_eq!(cleanup.removed, 1);
    assert!(journal.backups().unwrap().is_empty());
}

#[test]
fn t053_recovery_content_stays_until_deliberately_discarded() {
    let scratch = Scratch::new("discard");
    let root = scratch.journal_root();
    let id = DraftId::generate();
    let meta = DraftMeta::untitled("Untitled");
    write(&open(&root), id, 1, &meta, "keep me");
    for _ in 0..3 {
        let recovery = open(&root).recover().unwrap();
        assert_eq!(recovery.draft(id).unwrap().snapshot.text, "keep me");
    }
    let journal = open(&root);
    journal.discard(id).unwrap();
    assert!(!draft_dir(&root, id).exists());
    assert!(journal.recover().unwrap().drafts.is_empty());
    // A late background write cannot resurrect it.
    assert_eq!(
        journal.snapshot(request(id, 2, &meta, "late")).unwrap(),
        SnapshotOutcome::Skipped(SkipReason::Discarded)
    );
    assert!(!draft_dir(&root, id).exists());
    // Discarding something unknown is harmless.
    journal.discard(DraftId::generate()).unwrap();
}

#[test]
fn t066_edits_after_a_discard_are_journaled_again() {
    let scratch = Scratch::new("discard-resume");
    let root = scratch.journal_root();
    let id = DraftId::generate();
    let meta = DraftMeta::untitled("Untitled");
    let journal = open(&root);
    write(&journal, id, 4, &meta, "discarded text");
    journal.discard_through(id, 5).unwrap();
    assert!(!draft_dir(&root, id).exists());
    // A late write for the discarded revisions is still ignored.
    assert_eq!(
        journal.snapshot(request(id, 5, &meta, "late")).unwrap(),
        SnapshotOutcome::Skipped(SkipReason::Discarded)
    );
    assert!(!draft_dir(&root, id).exists());
    // A later edit is protected again and recoverable after a crash.
    assert!(matches!(
        journal
            .snapshot(request(id, 6, &meta, "IMPORTANT"))
            .unwrap(),
        SnapshotOutcome::Written(_)
    ));
    drop(journal);
    let recovery = open(&root).recover().unwrap();
    assert_eq!(recovery.draft(id).unwrap().snapshot.text, "IMPORTANT");
}

// ---------------------------------------------------------------------------
// Background writer
// ---------------------------------------------------------------------------

#[test]
fn t053_background_writer_coalesces_confirms_and_flushes_on_drop() {
    let scratch = Scratch::new("writer");
    let root = scratch.journal_root();
    let journal = Arc::new(open(&root));
    let id = DraftId::generate();
    let meta = DraftMeta::untitled("Untitled");
    let pending = |source: u64| PendingSnapshot {
        id,
        source_revision: source,
        meta: meta.clone(),
        text: format!("v{source}"),
    };
    let (writer, events) =
        JournalWriter::spawn(Arc::clone(&journal), Duration::from_millis(50)).unwrap();
    for source in 1..=100 {
        writer.submit(pending(source));
    }
    writer.submit(pending(7)); // older than what is queued: ignored
    writer.flush();
    assert_eq!(writer.pending(), 0);
    let events: Vec<WriterEvent> = events.try_iter().collect();
    let written = events
        .iter()
        .filter(|e| matches!(e, WriterEvent::Confirmed { written: true, .. }))
        .count();
    assert!(
        (1..100).contains(&written),
        "typing bursts are coalesced: {written}"
    );
    let last_confirmed = events.iter().rev().find_map(|event| match event {
        WriterEvent::Confirmed {
            source_revision, ..
        } => Some(*source_revision),
        _ => None,
    });
    assert_eq!(last_confirmed, Some(100));
    assert!(!events
        .iter()
        .any(|e| matches!(e, WriterEvent::Failed { .. })));
    assert_eq!(
        journal.recover().unwrap().draft(id).unwrap().snapshot.text,
        "v100"
    );

    // Cancelled work is not written.
    writer.submit(pending(101));
    writer.cancel(id);
    writer.flush();
    assert_eq!(
        journal.recover().unwrap().draft(id).unwrap().snapshot.text,
        "v100"
    );

    // Failures reach the UI as events.
    journal.set_write_fault(Some(WriteFault {
        after_bytes: 1,
        disk_full: true,
        times: 10,
    }));
    writer.submit(pending(102));
    writer.flush();
    journal.set_write_fault(None);

    // Pending work is written before the worker exits.
    writer.submit(pending(103));
    drop(writer);
    assert_eq!(
        journal.recover().unwrap().draft(id).unwrap().snapshot.text,
        "v103"
    );
}

#[test]
fn t053_background_writer_reports_disk_full() {
    let scratch = Scratch::new("writer-full");
    let journal = Arc::new(open(&scratch.journal_root()));
    let (writer, events) = JournalWriter::spawn(Arc::clone(&journal), Duration::ZERO).unwrap();
    journal.set_write_fault(Some(WriteFault {
        after_bytes: 1,
        disk_full: true,
        times: 10,
    }));
    let id = DraftId::generate();
    writer.submit(PendingSnapshot {
        id,
        source_revision: 1,
        meta: DraftMeta::untitled("Untitled"),
        text: "x".into(),
    });
    writer.flush();
    match events.try_recv().unwrap() {
        WriterEvent::Failed {
            id: failed,
            disk_full,
            message,
            ..
        } => {
            assert_eq!(failed, id);
            assert!(disk_full);
            assert!(message.contains("no space left"));
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(journal.status(), JournalStatus::DiskFull { .. }));
}

// ---------------------------------------------------------------------------
// Forced termination
// ---------------------------------------------------------------------------

const CHILD_ROOT_ENV: &str = "RUSTPAD_T053_CHILD_JOURNAL";
const CHILD_ID_ENV: &str = "RUSTPAD_T053_CHILD_DRAFT";
const CHILD_TEST: &str = "journal::tests::t053_child_snapshot_writer";
const CONFIRMED: &str = "T053-CONFIRMED ";

fn child_text(source: u64) -> String {
    // Large enough that a kill frequently lands in the middle of a write.
    format!("revision {source} ünïcödé 🌊\n").repeat(4_000)
}

/// Helper process for the kill test; does nothing when run normally.
#[test]
fn t053_child_snapshot_writer() {
    let (Some(root), Some(id)) = (
        std::env::var_os(CHILD_ROOT_ENV),
        std::env::var_os(CHILD_ID_ENV),
    ) else {
        return;
    };
    let id: DraftId = id.to_str().unwrap().parse().unwrap();
    let journal = Journal::open(PathBuf::from(root), RetentionPolicy::default()).unwrap();
    let meta = DraftMeta::untitled("Untitled");
    let mut out = io::stdout();
    for source in 1..=100_000u64 {
        let outcome = journal
            .snapshot(request(id, source, &meta, &child_text(source)))
            .unwrap();
        let revision = outcome.confirmed_revision().unwrap();
        // Printed only after the snapshot is confirmed durable.
        writeln!(out, "{CONFIRMED}{source} {}", revision.0).unwrap();
        out.flush().unwrap();
    }
}

#[test]
fn t053_killed_process_keeps_last_confirmed_revision() {
    let scratch = Scratch::new("kill");
    let root = scratch.journal_root();
    let id = DraftId::generate();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([CHILD_TEST, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_ROOT_ENV, &root)
        .env(CHILD_ID_ENV, id.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let mut confirmed: Option<(u64, u64)> = None;
    for line in stdout.lines() {
        let line = line.unwrap();
        let Some(rest) = line.strip_prefix(CONFIRMED) else {
            continue;
        };
        let (source, revision) = rest.split_once(' ').unwrap();
        let confirmation = (source.parse().unwrap(), revision.parse().unwrap());
        confirmed = Some(confirmation);
        if confirmation.0 >= 5 {
            // SIGKILL right after the confirmation; the child keeps writing.
            child.kill().unwrap();
            break;
        }
    }
    let status = child.wait().unwrap();
    let (confirmed_source, confirmed_revision) =
        confirmed.expect("the child confirmed at least one snapshot");
    assert!(confirmed_source >= 5, "child stopped early: {status:?}");
    assert!(!status.success(), "the child must be killed, not finish");
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(9));
    }

    let journal = open(&root);
    let dir = draft_dir(&root, id);
    assert!(
        !names(&dir).iter().any(|n| n.starts_with(".tmp-")),
        "interrupted temporaries are swept on open"
    );
    let recovery = journal.recover().unwrap();
    assert!(recovery.unrecoverable.is_empty());
    let draft = recovery.draft(id).expect("the confirmed draft survives");
    let snapshot = &draft.snapshot;
    assert!(
        snapshot.revision.0 >= confirmed_revision,
        "recovered {:?}, confirmed {confirmed_revision}",
        snapshot.revision
    );
    // Whatever was recovered is a complete revision, byte for byte.
    assert_eq!(snapshot.text, child_text(snapshot.source_revision));
    assert_eq!(snapshot.revision.0, snapshot.source_revision);
    assert!(draft.quarantined.is_empty());
    assert!(draft.history.len() < RetentionPolicy::default().max_revisions_per_draft);
    // And the journal keeps working after the crash.
    let next = write(
        &journal,
        id,
        1,
        &DraftMeta::untitled("Untitled"),
        "after crash",
    );
    assert!(next > snapshot.revision);
}

#[test]
fn t066_metadata_only_updates_at_same_revision_are_journaled() {
    let scratch = Scratch::new("metadata-only");
    let root = scratch.journal_root();
    let journal = open(&root);
    let id = DraftId::generate();
    let meta = DraftMeta::untitled("notes");
    assert_eq!(write(&journal, id, 1, &meta, "body"), JournalRevision(1));

    // Encoding and disk-encoding metadata change without advancing the
    // editor revision; the new revision must still be durably journaled.
    let mut converted = meta.clone();
    converted.encoding = Some("windows-1254".into());
    converted.disk_encoding = Some("utf-8".into());
    assert_eq!(
        write(&journal, id, 1, &converted, "body"),
        JournalRevision(2)
    );

    // Conflict base / rename metadata changes behave the same way.
    let mut rebased = converted.clone();
    rebased.base = Some(BaseFingerprint {
        len: 9,
        modified_ns: 99,
    });
    assert_eq!(write(&journal, id, 1, &rebased, "body"), JournalRevision(3));

    // A text change at the same revision is still stale.
    assert_eq!(
        journal.snapshot(request(id, 1, &rebased, "other")).unwrap(),
        SnapshotOutcome::Skipped(SkipReason::Stale)
    );

    // Saving records what was written; an unchanged resubmission is skipped,
    // while a later metadata-only change at the saved revision is journaled.
    journal
        .mark_saved_snapshot(id, 1, &rebased, "body")
        .unwrap();
    assert_eq!(
        journal.snapshot(request(id, 1, &rebased, "body")).unwrap(),
        SnapshotOutcome::Skipped(SkipReason::AlreadySaved)
    );
    let mut after_save = rebased.clone();
    after_save.encoding = Some("utf-8".into());
    let receipt = match journal
        .snapshot(request(id, 1, &after_save, "body"))
        .unwrap()
    {
        SnapshotOutcome::Written(receipt) => receipt,
        other => panic!("expected a written metadata update, got {other:?}"),
    };
    assert!(receipt.revision > JournalRevision(3));

    let recovered = open(&root).recover().unwrap();
    let draft = recovered.draft(id).unwrap();
    assert_eq!(draft.snapshot.meta, after_save);
    assert_eq!(draft.snapshot.text, "body");
}

#[test]
fn t066_background_writer_replaces_same_revision_metadata_update() {
    let scratch = Scratch::new("writer-metadata");
    let journal = Arc::new(open(&scratch.journal_root()));
    let (writer, events) =
        JournalWriter::spawn(Arc::clone(&journal), Duration::from_millis(80)).unwrap();
    let id = DraftId::generate();
    let meta_a = DraftMeta::untitled("A");
    let mut meta_b = meta_a.clone();
    meta_b.encoding = Some("windows-1254".into());
    writer.submit(PendingSnapshot {
        id,
        source_revision: 1,
        meta: meta_a,
        text: "same".into(),
    });
    writer.submit(PendingSnapshot {
        id,
        source_revision: 1,
        meta: meta_b.clone(),
        text: "same".into(),
    });
    writer.flush();

    let recovered = journal.recover().unwrap();
    let draft = recovered.draft(id).unwrap();
    assert_eq!(draft.snapshot.meta, meta_b);
    assert_eq!(draft.snapshot.text, "same");
    let mut confirmed_meta = None;
    while let Ok(event) = events.try_recv() {
        if let WriterEvent::Confirmed { meta, .. } = event {
            confirmed_meta = Some(meta);
        }
    }
    assert_eq!(confirmed_meta, Some(meta_b));
}
