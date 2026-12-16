//! T064: crash recovery and file races.
//!
//! These integration tests drive the real journal, workspace store, recovery
//! join, storage replacement, conflict recheck, log follower and encoding
//! commands against temporary directories and real child processes.
//!
//! Acceptance check: killing a process that has two dirty tabs preserves the
//! latest confirmed snapshots of both tabs, and no external update or failed
//! write overwrites a newer version or the protected original.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rustpad_app::conflicts::{save_with_recheck, ConflictManager, WriteExpectation, WriteResult};
use rustpad_app::encoding::{
    Applied, CodecError, DocumentEncoding, Encoding as TextEncoding, EncodingCommand,
    EncodingCommandError, LineEnding as TextLineEnding, Target,
};
use rustpad_contracts::{DocumentId, Edit};
use rustpad_editor::follow::{FollowResetReason, FollowUpdate, LogFollower, RetainLimits};
use rustpad_editor::{EditorEngine, MemoryEngine};
use rustpad_search::replace_files::{
    apply_approved_with_hooks, ApplyOptions, ApprovalSet, ApprovedFile, ContentFingerprint,
    FailureStage, FileEdit, FileIdentity, FileStatus, NoOpenBuffers, SkipReason, WriteHooks,
};
use rustpad_search::Cancellation;
use rustpad_session::journal::{
    DraftId, DraftMeta, DraftSnapshot, Journal, JournalRevision, JournalStatus, RetentionPolicy,
    SnapshotOutcome, SnapshotRequest, WriteFault,
};
use rustpad_session::recovery::{
    apply_choice, check_disk, conflict_copy_path, draft_id_for, export_conflict_copy, key_source,
    offer, write_recovery_copy, ChoiceOutcome, DiskState, RecoveryChoice, RecoveryKind, TabContent,
};
use rustpad_session::state::{
    LanguageChoice, LoadSource, StateStore, TabKey, TabState, ViewState, WorkspaceState,
};
use rustpad_storage::files::{FileState, LocalFiles};
use rustpad_storage::{FileFormat, LoadedText, StorageError};

// ---------------------------------------------------------------------------
// Scratch directory
// ---------------------------------------------------------------------------

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t064-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn join(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn snapshot_revision(
    journal: &Journal,
    id: DraftId,
    source_revision: u64,
    meta: &DraftMeta,
    text: &str,
) -> JournalRevision {
    match journal
        .snapshot(SnapshotRequest {
            id,
            source_revision,
            meta,
            text,
        })
        .unwrap()
    {
        SnapshotOutcome::Written(receipt) => receipt.revision,
        other => panic!("expected a written snapshot, got {other:?}"),
    }
}

fn append_edit(engine: &MemoryEngine, added: &str) {
    let text = engine.text();
    engine
        .replace(
            engine.version(),
            &Edit {
                range: text.len()..text.len(),
                replacement: added.to_owned(),
            },
        )
        .unwrap();
}

fn assert_no_temporaries(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.ends_with(".tmp") && !name.starts_with(".tmp-"),
            "temporary file left: {name}"
        );
        if entry.file_type().unwrap().is_dir() {
            assert_no_temporaries(&entry.path());
        }
    }
}

// ---------------------------------------------------------------------------
// Forced exit with two dirty tabs
// ---------------------------------------------------------------------------

const CHILD_PROFILE_ENV: &str = "RUSTPAD_T064_CHILD_PROFILE";
const CHILD_DOCS_ENV: &str = "RUSTPAD_T064_CHILD_DOCS";
const CHILD_TEST: &str = "t064_child_two_dirty_tabs_writer";
const READY: &str = "T064-READY";
const CONFIRMED: &str = "T064-CONFIRMED ";
const NAMED_TAB_KEY: u64 = 11;
const UNTITLED_TAB_KEY: u64 = 22;

fn t064_policy() -> RetentionPolicy {
    RetentionPolicy {
        max_revisions_per_draft: 3,
        ..RetentionPolicy::default()
    }
}

fn named_initial() -> &'static str {
    "T064 named file original\n"
}

fn named_latest() -> String {
    let mut text = String::from("T064 named dirty latest\n");
    for i in 0..40 {
        text.push_str(&format!("satır {i:02} İstanbul ğüşıöç\n"));
    }
    text
}

fn untitled_latest() -> String {
    let mut text = String::from("T064 untitled scratch\n");
    for i in 0..25 {
        text.push_str(&format!("untitled line {i:02} İzmir 🦀\n"));
    }
    text
}

/// Helper process for the forced-exit test; does nothing when run normally.
#[test]
fn t064_child_two_dirty_tabs_writer() {
    let (Some(profile), Some(docs)) = (
        std::env::var_os(CHILD_PROFILE_ENV),
        std::env::var_os(CHILD_DOCS_ENV),
    ) else {
        return;
    };
    let profile = PathBuf::from(profile);
    let docs = PathBuf::from(docs);
    let named = docs.join("notes.txt");

    let mut named_tab = TabState::file(TabKey(NAMED_TAB_KEY), &named);
    named_tab.primary = ViewState {
        cursor: 10,
        anchor: Some(16),
        scroll_line: 2,
        scroll_offset: 4,
    };
    named_tab.secondary = Some(ViewState {
        cursor: 5,
        anchor: None,
        scroll_line: 1,
        scroll_offset: 0,
    });
    named_tab.language = LanguageChoice::Named("json".into());

    let mut untitled_tab = TabState::untitled(TabKey(UNTITLED_TAB_KEY), "Scratch");
    untitled_tab.primary = ViewState::at(7);
    untitled_tab.language = LanguageChoice::Plain;

    let mut state = WorkspaceState::default();
    state.tabs = vec![named_tab, untitled_tab];
    state.active = Some(TabKey(UNTITLED_TAB_KEY));
    let _ = state.normalize();
    StateStore::open(&profile).unwrap().save(&state).unwrap();

    let journal = Journal::open(profile.join("journal"), t064_policy()).unwrap();
    let mut named_meta = DraftMeta::for_file(&named, "notes.txt");
    named_meta.encoding = Some("utf-8".to_owned());
    let untitled_meta = DraftMeta::untitled("Scratch");
    let named_id = draft_id_for(TabKey(NAMED_TAB_KEY));
    let untitled_id = draft_id_for(TabKey(UNTITLED_TAB_KEY));
    let final_named = named_latest();
    let final_untitled = untitled_latest();

    let mut out = std::io::stdout().lock();
    for source in 1..=4u64 {
        let named_text = if source == 4 {
            final_named.clone()
        } else {
            format!("T064 named older revision {source}\n")
        };
        let revision = snapshot_revision(&journal, named_id, source, &named_meta, &named_text);
        writeln!(out, "{CONFIRMED}{named_id} {source} {}", revision.0).unwrap();
        out.flush().unwrap();

        let untitled_text = if source == 4 {
            final_untitled.clone()
        } else {
            format!("T064 untitled older revision {source}\n")
        };
        let revision = snapshot_revision(
            &journal,
            untitled_id,
            source,
            &untitled_meta,
            &untitled_text,
        );
        writeln!(out, "{CONFIRMED}{untitled_id} {source} {}", revision.0).unwrap();
        out.flush().unwrap();
    }
    writeln!(out, "\n{READY}").unwrap();
    out.flush().unwrap();
    drop(out);

    // Wait to be killed; give up eventually so a broken parent cannot hang us.
    for _ in 0..600 {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn t064_forced_exit_with_two_dirty_tabs_preserves_latest_confirmed_snapshots() {
    let scratch = Scratch::new("forced-exit");
    let docs = scratch.join("docs");
    fs::create_dir_all(&docs).unwrap();
    let named = docs.join("notes.txt");
    fs::write(&named, named_initial()).unwrap();
    let profile = scratch.join("profile");
    let journal_root = profile.join("journal");

    let named_id = draft_id_for(TabKey(NAMED_TAB_KEY));
    let untitled_id = draft_id_for(TabKey(UNTITLED_TAB_KEY));

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([CHILD_TEST, "--nocapture", "--test-threads=1"])
        .env(CHILD_PROFILE_ENV, &profile)
        .env(CHILD_DOCS_ENV, &docs)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let stdout = BufReader::new(child.stdout.take().unwrap());
    let mut named_confirmed: Option<(u64, u64)> = None;
    let mut untitled_confirmed: Option<(u64, u64)> = None;
    let mut ready = false;
    for line in stdout.lines() {
        let line = line.unwrap();
        if line.trim() == READY {
            ready = true;
            break;
        }
        let Some(rest) = line.strip_prefix(CONFIRMED) else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let id = parts.next().unwrap();
        let source: u64 = parts.next().unwrap().parse().unwrap();
        let revision: u64 = parts.next().unwrap().parse().unwrap();
        if id == named_id.to_string() {
            named_confirmed = Some((source, revision));
        } else if id == untitled_id.to_string() {
            untitled_confirmed = Some((source, revision));
        }
    }
    assert!(ready, "child did not confirm both dirty tabs before exit");
    let (named_source, named_revision) = named_confirmed.expect("named tab confirmed");
    let (untitled_source, untitled_revision) = untitled_confirmed.expect("untitled tab confirmed");
    assert_eq!(named_source, 4);
    assert_eq!(untitled_source, 4);

    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert!(!status.success(), "child must be killed, not exit cleanly");
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(9));
    }

    // Simulate writes that were in flight when the process died.
    for id in [named_id, untitled_id] {
        let dir = journal_root.join("drafts").join(id.to_string());
        assert!(dir.is_dir(), "draft directory missing before interruption");
        fs::write(dir.join(".tmp-424242-0"), b"partial unconfirmed record").unwrap();
    }

    let journal = Journal::open(&journal_root, t064_policy()).unwrap();
    for id in [named_id, untitled_id] {
        let dir = journal_root.join("drafts").join(id.to_string());
        for entry in fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(".tmp-"), "interrupted temp was not swept");
        }
    }

    let recovery = journal.recover().unwrap();
    assert!(recovery.unrecoverable.is_empty());
    assert_eq!(recovery.drafts.len(), 2);
    let named_draft = recovery.draft(named_id).expect("named draft recovered");
    assert_eq!(named_draft.snapshot.revision.0, named_revision);
    assert_eq!(named_draft.snapshot.source_revision, named_source);
    assert_eq!(named_draft.snapshot.text, named_latest());
    assert_eq!(named_draft.snapshot.meta.origin, Some(named.clone()));
    assert_eq!(named_draft.snapshot.meta.title, "notes.txt");
    assert_eq!(named_draft.snapshot.meta.encoding.as_deref(), Some("utf-8"));
    assert_eq!(named_draft.history.len(), 2, "bounded revision history");
    assert!(named_draft.history.iter().all(|rev| rev.0 < named_revision));
    assert!(named_draft.quarantined.is_empty());
    assert_eq!(
        check_disk(&named, named_draft.snapshot.meta.base),
        DiskState::Unchanged
    );

    let untitled_draft = recovery
        .draft(untitled_id)
        .expect("untitled draft recovered");
    assert_eq!(untitled_draft.snapshot.revision.0, untitled_revision);
    assert_eq!(untitled_draft.snapshot.source_revision, untitled_source);
    assert_eq!(untitled_draft.snapshot.text, untitled_latest());
    assert_eq!(untitled_draft.snapshot.meta.origin, None);
    assert_eq!(untitled_draft.snapshot.meta.title, "Scratch");
    assert_eq!(untitled_draft.history.len(), 2, "bounded revision history");
    assert!(untitled_draft.quarantined.is_empty());

    // Workspace state survives independently of the dirty text revisions.
    let loaded = StateStore::open(&profile).unwrap().load();
    assert_eq!(loaded.source, LoadSource::Current);
    assert!(loaded.notices.is_empty());
    let state = loaded.state;
    assert_eq!(state.tabs.len(), 2);
    assert_eq!(state.active, Some(TabKey(UNTITLED_TAB_KEY)));
    assert_eq!(state.tabs[0].key, TabKey(NAMED_TAB_KEY));
    assert_eq!(state.tabs[0].path, Some(named.clone()));
    assert_eq!(state.tabs[0].language, LanguageChoice::Named("json".into()));
    assert_eq!(state.tabs[0].primary.cursor, 10);
    assert_eq!(state.tabs[0].primary.anchor, Some(16));
    assert_eq!(state.tabs[0].primary.scroll_line, 2);
    assert_eq!(
        state.tabs[0].secondary,
        Some(ViewState {
            cursor: 5,
            anchor: None,
            scroll_line: 1,
            scroll_offset: 0,
        })
    );
    assert_eq!(state.tabs[1].key, TabKey(UNTITLED_TAB_KEY));
    assert_eq!(state.tabs[1].title, "Scratch");
    assert_eq!(state.tabs[1].primary.cursor, 7);
    assert_eq!(state.tabs[1].language, LanguageChoice::Plain);

    let recovery_offer = offer(&journal, &state).unwrap();
    assert_eq!(recovery_offer.candidates.len(), 2);
    assert_eq!(recovery_offer.candidates[0].draft, named_id);
    assert_eq!(recovery_offer.candidates[0].kind, RecoveryKind::Unsaved);
    assert!(recovery_offer.candidates[0].from_session);
    assert_eq!(recovery_offer.candidates[0].text(), named_latest());
    assert_eq!(recovery_offer.candidates[0].tab.primary.cursor, 10);
    assert_eq!(recovery_offer.candidates[1].draft, untitled_id);
    assert_eq!(recovery_offer.candidates[1].kind, RecoveryKind::Untitled);
    assert!(recovery_offer.candidates[1].from_session);
    assert_eq!(recovery_offer.candidates[1].tab.title, "Scratch");
    assert_eq!(recovery_offer.candidates[1].text(), untitled_latest());

    let mut fresh = key_source(&state, &recovery_offer);
    let mut restored = Vec::new();
    for candidate in &recovery_offer.candidates {
        match apply_choice(&journal, candidate, RecoveryChoice::Restore, &mut fresh).unwrap() {
            ChoiceOutcome::Restored(tabs) => restored.extend(tabs),
            other => panic!("expected restore, got {other:?}"),
        }
    }
    assert_eq!(restored.len(), 2);
    assert_eq!(restored[0].content, TabContent::Recovered(named_latest()));
    assert_eq!(restored[0].draft, Some(named_id));
    assert_eq!(restored[0].origin_hint, Some(named.clone()));
    assert_eq!(
        restored[1].content,
        TabContent::Recovered(untitled_latest())
    );
    assert_eq!(restored[1].draft, Some(untitled_id));
    assert_eq!(restored[1].tab.path, None);
    assert_eq!(fs::read(&named).unwrap(), named_initial().as_bytes());
    assert_eq!(
        journal.recover().unwrap().drafts.len(),
        2,
        "restoring must keep recovery content until save or discard"
    );

    // Only a deliberate discard removes the recovery records.
    assert_eq!(
        apply_choice(
            &journal,
            &recovery_offer.candidates[0],
            RecoveryChoice::Discard,
            &mut fresh,
        )
        .unwrap(),
        ChoiceOutcome::Discarded
    );
    let remaining = journal.recover().unwrap();
    assert_eq!(remaining.drafts.len(), 1);
    assert_eq!(remaining.drafts[0].snapshot.id, untitled_id);
}

// ---------------------------------------------------------------------------
// Failed recovery writes and damaged records
// ---------------------------------------------------------------------------

#[test]
fn t064_failed_recovery_writes_keep_original_bytes_and_no_temporaries() {
    let scratch = Scratch::new("failed-recovery");
    let protected = scratch.join("recovered.txt");
    let original = b"protected original bytes\n".to_vec();
    fs::write(&protected, &original).unwrap();

    let missing_parent = scratch.join("missing-dir").join("copy.txt");
    assert!(write_recovery_copy(&missing_parent, b"new bytes").is_err());
    assert_eq!(fs::read(&protected).unwrap(), original);
    assert!(!missing_parent.exists());

    assert!(write_recovery_copy(scratch.path(), b"cannot replace a directory").is_err());
    assert_eq!(fs::read(&protected).unwrap(), original);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&protected, fs::Permissions::from_mode(0o444)).unwrap();
        match write_recovery_copy(&protected, b"must not overwrite read-only") {
            Err(StorageError::Io(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            }
            other => panic!("expected a permission error, got {other:?}"),
        }
        assert_eq!(fs::read(&protected).unwrap(), original);
        assert_no_temporaries(scratch.path());
        fs::set_permissions(&protected, fs::Permissions::from_mode(0o644)).unwrap();
    }

    // Conflict recovery copies never overwrite the original or an existing copy.
    let docs = scratch.join("docs");
    fs::create_dir_all(&docs).unwrap();
    let origin = docs.join("note.txt");
    fs::write(&origin, b"newer external version\n").unwrap();
    let snapshot = DraftSnapshot {
        id: DraftId::generate(),
        revision: JournalRevision(7),
        source_revision: 1,
        created_ms: 1,
        meta: DraftMeta::for_file(&origin, "note.txt"),
        text: "recovered local edit\n".to_owned(),
    };
    let existing = docs.join("note.recovered-7.txt");
    fs::write(&existing, b"existing recovery copy\n").unwrap();
    let expected = docs.join("note.recovered-7-2.txt");
    assert_eq!(conflict_copy_path(&snapshot, &docs), expected);
    let exported = export_conflict_copy(&snapshot, &docs).unwrap();
    assert_eq!(exported, expected);
    assert_eq!(fs::read(&exported).unwrap(), snapshot.text.as_bytes());
    assert_eq!(fs::read(&existing).unwrap(), b"existing recovery copy\n");
    assert_eq!(fs::read(&origin).unwrap(), b"newer external version\n");

    let missing = scratch.join("no-such-dir");
    assert!(export_conflict_copy(&snapshot, &missing).is_err());
    assert!(!missing.exists());
    assert_eq!(fs::read(&origin).unwrap(), b"newer external version\n");

    // A failed journal write reports disk-full and keeps the last confirmed
    // snapshot recoverable.
    let journal_root = scratch.join("fault-journal");
    let journal = Journal::open(&journal_root, RetentionPolicy::default()).unwrap();
    let id = DraftId::generate();
    let meta = DraftMeta::untitled("Fault");
    let first = snapshot_revision(&journal, id, 1, &meta, "stable first snapshot\n");
    journal.set_write_fault(Some(WriteFault {
        after_bytes: 4,
        disk_full: true,
        times: 1,
    }));
    assert!(journal
        .snapshot(SnapshotRequest {
            id,
            source_revision: 2,
            meta: &meta,
            text: "must not replace the first snapshot\n",
        })
        .is_err());
    assert!(matches!(journal.status(), JournalStatus::DiskFull { .. }));
    drop(journal);

    let reopened = Journal::open(&journal_root, RetentionPolicy::default()).unwrap();
    let recovery = reopened.recover().unwrap();
    assert!(recovery.unrecoverable.is_empty());
    let draft = recovery
        .draft(id)
        .expect("previous snapshot survives failure");
    assert_eq!(draft.snapshot.revision, first);
    assert_eq!(draft.snapshot.text, "stable first snapshot\n");
    assert!(draft.quarantined.is_empty());
    assert_no_temporaries(&journal_root);
}

#[test]
fn t064_damaged_newer_record_is_quarantined_and_falls_back_to_confirmed_snapshot() {
    let scratch = Scratch::new("damaged-record");
    let root = scratch.join("journal");
    let policy = RetentionPolicy {
        max_revisions_per_draft: 4,
        ..RetentionPolicy::default()
    };
    let journal = Journal::open(&root, policy).unwrap();
    let id = DraftId::generate();
    let meta = DraftMeta::untitled("Damaged");
    let first = snapshot_revision(&journal, id, 1, &meta, "first confirmed\n");
    let second = snapshot_revision(&journal, id, 2, &meta, "second confirmed\n");
    let dir = root.join("drafts").join(id.to_string());
    let torn_revision = second.0 + 1;
    let torn = b"RustPadDraftV1\npartial torn record without checksum".to_vec();
    fs::write(dir.join(format!("{torn_revision:016x}.draft")), &torn).unwrap();
    fs::write(dir.join(".tmp-424242-0"), b"interrupted writer").unwrap();
    drop(journal);

    let reopened = Journal::open(&root, policy).unwrap();
    let recovery = reopened.recover().unwrap();
    assert!(recovery.unrecoverable.is_empty());
    let draft = recovery.draft(id).expect("older valid revision recovered");
    assert_eq!(draft.snapshot.revision, second);
    assert_eq!(draft.snapshot.source_revision, 2);
    assert_eq!(draft.snapshot.text, "second confirmed\n");
    assert_eq!(draft.history, vec![first]);
    assert_eq!(draft.quarantined.len(), 1);
    let quarantine = draft.quarantined[0].clone();
    assert_eq!(
        quarantine
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        format!("{torn_revision:016x}.draft.corrupt")
    );
    assert_eq!(fs::read(&quarantine).unwrap(), torn);
    assert!(!dir.join(format!("{torn_revision:016x}.draft")).exists());
    assert_no_temporaries(&root);

    // Recovery is repeatable and never deletes the quarantined bytes.
    let again = reopened.recover().unwrap();
    let draft_again = again.draft(id).unwrap();
    assert_eq!(draft_again.snapshot, draft.snapshot);
    assert_eq!(draft_again.quarantined, draft.quarantined);
    assert_eq!(fs::read(&quarantine).unwrap(), torn);
}

// ---------------------------------------------------------------------------
// External updates, Save As and search replacement races
// ---------------------------------------------------------------------------

#[test]
fn t064_external_update_blocks_save_and_recovery_keeps_both_versions() {
    let scratch = Scratch::new("external-update");
    let docs = scratch.join("docs");
    fs::create_dir_all(&docs).unwrap();
    let path = docs.join("doc.txt");
    fs::write(&path, b"base\n").unwrap();

    let engine = MemoryEngine::new();
    engine.load("base\n");
    let document = engine.version().document;
    append_edit(&engine, "local edit\n");
    let mut manager = ConflictManager::new();
    manager.track_opened(document, &LocalFiles, &path).unwrap();

    // Another program writes a newer version before the editor saves.
    fs::write(&path, b"external newer\n").unwrap();
    let blocked = manager
        .save_document(
            document,
            &LocalFiles,
            &path,
            "local save attempt\n",
            FileFormat::default(),
        )
        .unwrap();
    match blocked {
        WriteResult::Conflict(conflict) => {
            assert_eq!(conflict.local, "local save attempt\n");
            assert_eq!(conflict.disk.as_ref().unwrap().text, "external newer\n");
            assert!(conflict.dirty);
        }
        other => panic!("expected an external-change conflict, got {other:?}"),
    }
    assert_eq!(fs::read(&path).unwrap(), b"external newer\n");
    assert!(manager.pending(document).is_some());

    // Save As captures an absent target; another file appearing there blocks
    // the write instead of replacing it.
    let save_as_path = docs.join("new.txt");
    let expectation = WriteExpectation::capture(&LocalFiles, &save_as_path).unwrap();
    assert_eq!(expectation, WriteExpectation::Absent);
    fs::write(&save_as_path, b"appeared externally\n").unwrap();
    let result = save_with_recheck(
        DocumentId::fresh(),
        &LocalFiles,
        &save_as_path,
        "our save as content\n",
        FileFormat::default(),
        &expectation,
    )
    .unwrap();
    match result {
        WriteResult::Conflict(conflict) => {
            assert_eq!(conflict.local, "our save as content\n");
            assert_eq!(
                conflict.disk.as_ref().unwrap().text,
                "appeared externally\n"
            );
        }
        other => panic!("expected a Save As conflict, got {other:?}"),
    }
    assert_eq!(fs::read(&save_as_path).unwrap(), b"appeared externally\n");

    // Recovery of a dirty draft whose file changed externally keeps both the
    // newer disk copy and the recovered text without writing either over the
    // other.
    let recovery_path = docs.join("recovery.txt");
    fs::write(&recovery_path, b"base for recovery\n").unwrap();
    let meta = DraftMeta::for_file(&recovery_path, "recovery.txt");
    let journal = Journal::open(
        scratch.join("profile").join("journal"),
        RetentionPolicy::default(),
    )
    .unwrap();
    let id = DraftId::generate();
    snapshot_revision(&journal, id, 1, &meta, "recovered local edit\n");
    fs::write(&recovery_path, b"newer external version\n").unwrap();

    let recovery_offer = offer(&journal, &WorkspaceState::default()).unwrap();
    let candidate = recovery_offer.candidate(id).expect("draft offered");
    assert_eq!(candidate.kind, RecoveryKind::ExternallyChanged);
    assert_eq!(
        check_disk(&recovery_path, candidate.snapshot.meta.base),
        DiskState::Changed
    );
    let mut next_key = 100u64;
    let opened = rustpad_session::recovery::restore_tabs(candidate, &mut || {
        let key = TabKey(next_key);
        next_key += 1;
        key
    });
    assert_eq!(opened.len(), 2);
    assert_eq!(
        opened[0].content,
        TabContent::Recovered("recovered local edit\n".to_owned())
    );
    assert_eq!(opened[0].draft, Some(id));
    assert_eq!(opened[0].tab.path, None);
    assert_eq!(opened[1].content, TabContent::LoadFromDisk);
    assert_eq!(opened[1].tab.path, Some(recovery_path.clone()));
    assert_eq!(opened[1].draft, None);
    assert_eq!(
        fs::read(&recovery_path).unwrap(),
        b"newer external version\n"
    );
    assert!(journal.recover().unwrap().draft(id).is_some());

    let copy = export_conflict_copy(&candidate.snapshot, &docs).unwrap();
    assert_ne!(copy, recovery_path);
    assert_eq!(fs::read(&copy).unwrap(), b"recovered local edit\n");
    assert_eq!(
        fs::read(&recovery_path).unwrap(),
        b"newer external version\n"
    );
}

struct RacingHooks {
    path: PathBuf,
    replacement: &'static [u8],
}

impl WriteHooks for RacingHooks {
    fn before_commit(&self, path: &Path) {
        if path == self.path {
            fs::write(path, self.replacement).unwrap();
        }
    }
}

fn approve_replacement(path: &Path, needle: &str, replacement: &str) -> ApprovedFile {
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

#[test]
fn t064_search_replace_race_and_readonly_target_keep_newer_original() {
    let scratch = Scratch::new("search-race");
    let root = scratch.join("project");
    fs::create_dir_all(&root).unwrap();
    let race = root.join("race.txt");
    let stale = root.join("stale.txt");
    let locked = root.join("locked.txt");
    fs::write(&race, b"old race\r\n").unwrap();
    fs::write(&stale, b"old stale\n").unwrap();
    fs::write(&locked, b"old locked\n").unwrap();

    let race_approval = approve_replacement(&race, "old", "new");
    let stale_approval = approve_replacement(&stale, "old", "new");
    let locked_approval = approve_replacement(&locked, "old", "new");

    // The stale target changes after approval; the read-only target is refused.
    fs::write(&stale, b"newer external version\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o444)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let _ = &locked;
    }

    #[cfg(unix)]
    let files = vec![race_approval, stale_approval, locked_approval];
    #[cfg(not(unix))]
    let files = vec![race_approval, stale_approval];
    #[cfg(not(unix))]
    drop(locked_approval);
    let approval =
        ApprovalSet::new(&root, files).with_root_identity(FileIdentity::of_path(&root).unwrap());
    let options = ApplyOptions::new(scratch.join("backups"));
    let hooks = RacingHooks {
        path: race.clone(),
        replacement: b"external during commit\n",
    };
    let report = apply_approved_with_hooks(
        &approval,
        &options,
        &NoOpenBuffers,
        &Cancellation::default(),
        &hooks,
    );

    assert_eq!(
        report.outcome(&race).unwrap().status,
        FileStatus::Skipped(SkipReason::ChangedBeforeCommit)
    );
    assert_eq!(
        report.outcome(&stale).unwrap().status,
        FileStatus::Skipped(SkipReason::ContentChanged)
    );
    #[cfg(unix)]
    assert!(matches!(
        report.outcome(&locked).unwrap().status,
        FileStatus::Failed {
            stage: FailureStage::Write,
            ..
        }
    ));
    assert_eq!(fs::read(&race).unwrap(), b"external during commit\n");
    assert_eq!(fs::read(&stale).unwrap(), b"newer external version\n");
    assert_eq!(fs::read(&locked).unwrap(), b"old locked\n");
    assert_no_temporaries(&root);
    let mut names: Vec<String> = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "locked.txt".to_owned(),
            "race.txt".to_owned(),
            "stale.txt".to_owned()
        ]
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Read-only commands and encoding errors
// ---------------------------------------------------------------------------

#[test]
fn t064_readonly_commands_and_encoding_errors_preserve_undo_and_disk() {
    let scratch = Scratch::new("encoding-readonly");

    // Byte-exact Windows-1254 round trip.
    let turkish = "Türkçe İstanbul\nğüşıöç\n";
    let cp1254 = TextEncoding::Windows1254.encode_checked(turkish).unwrap();
    let cp_path = scratch.join("turkish.txt");
    fs::write(&cp_path, &cp1254).unwrap();
    match DocumentEncoding::open(&cp1254) {
        Err(EncodingCommandError::Codec(CodecError::InvalidEncoding {
            encoding: TextEncoding::Utf8,
            ..
        })) => {}
        other => panic!("Windows-1254 bytes must not open as UTF-8: {other:?}"),
    }
    let explicit = TextEncoding::Windows1254.decode(&cp1254).unwrap();
    assert_eq!(explicit, turkish);
    assert_eq!(
        TextEncoding::Windows1254.encode_checked(&explicit).unwrap(),
        cp1254
    );

    // An explicit reopen decodes Windows-1254 without rewriting the file.
    let cp_engine = MemoryEngine::new();
    cp_engine.load("placeholder");
    let mut cp_state = DocumentEncoding::new(TextEncoding::Utf8);
    let cp_disk = Some(cp_path.clone());
    let cp_target = Target {
        engine: &cp_engine,
        disk: &cp_disk,
        text_dirty: false,
        read_only: false,
    };
    let reopened = cp_state
        .run(
            EncodingCommand::ReopenWith(TextEncoding::Windows1254),
            &cp_target,
            |_| panic!("clean reopen needs no confirmation"),
        )
        .unwrap();
    assert_eq!(
        reopened,
        Applied::Reopened {
            encoding: TextEncoding::Windows1254,
            discarded_edits: false,
        }
    );
    assert_eq!(cp_engine.text(), turkish);
    assert_eq!(cp_state.encode_for_save(&cp_engine.text()).unwrap(), cp1254);
    assert_eq!(fs::read(&cp_path).unwrap(), cp1254);

    // A conversion that cannot represent the buffer fails without writing,
    // without changing the buffer/version, and without damaging undo.
    let original_text = "Türkçe İstanbul 😀\n";
    let path = scratch.join("utf8.txt");
    fs::write(&path, original_text).unwrap();
    let original_bytes = fs::read(&path).unwrap();
    let (state, loaded) = DocumentEncoding::open(&original_bytes).unwrap();
    let engine = MemoryEngine::new();
    engine.load(&loaded);
    let disk = Some(path.clone());
    let editable = Target {
        engine: &engine,
        disk: &disk,
        text_dirty: true,
        read_only: false,
    };
    assert_eq!(
        state.encode_for_save(&engine.text()).unwrap(),
        original_bytes
    );
    append_edit(&engine, "satır\n");
    let edited = engine.text();
    assert_eq!(engine.undo_depth(), 1);
    let version_before = engine.version();
    let state_before = state;
    let error = state
        .request(
            EncodingCommand::ConvertForSave(TextEncoding::Windows1254),
            &editable,
        )
        .unwrap_err();
    match error {
        EncodingCommandError::Codec(CodecError::UnrepresentableCharacters {
            encoding,
            characters,
        }) => {
            assert_eq!(encoding, TextEncoding::Windows1254);
            assert!(characters.iter().any(|item| item.character == '😀'));
            assert!(characters.iter().all(|item| {
                item.byte_offset <= edited.len() && edited.is_char_boundary(item.byte_offset)
            }));
        }
        other => panic!("expected unrepresentable-character error, got {other:?}"),
    }
    assert_eq!(state, state_before);
    assert_eq!(engine.text(), edited);
    assert_eq!(engine.version(), version_before);
    assert_eq!(engine.undo_depth(), 1);
    assert_eq!(fs::read(&path).unwrap(), original_bytes);
    // The failed conversion left the save encoding at UTF-8, so saving the
    // edited buffer still succeeds; the rejected target encoding itself
    // still reports the emoji as unrepresentable and nothing was written.
    assert_eq!(state.save_encoding(), TextEncoding::Utf8);
    assert_eq!(
        state.encode_for_save(&edited).unwrap(),
        edited.as_bytes().to_vec()
    );
    assert!(matches!(
        TextEncoding::Windows1254.encode_checked(&edited),
        Err(CodecError::UnrepresentableCharacters { .. })
    ));
    assert_eq!(fs::read(&path).unwrap(), original_bytes);
    assert!(engine.undo(), "failed conversion must not damage undo");
    assert_eq!(engine.text(), original_text);
    assert_eq!(engine.undo_depth(), 0);

    // Undecodable file bytes are reported and leave buffer/disk untouched.
    let bad_path = scratch.join("bad.txt");
    let bad_bytes = b"ok\xFFno".to_vec();
    fs::write(&bad_path, &bad_bytes).unwrap();
    assert_eq!(
        DocumentEncoding::open(&bad_bytes),
        Err(EncodingCommandError::Codec(CodecError::InvalidEncoding {
            encoding: TextEncoding::Utf8,
            byte_offset: 2,
        }))
    );
    let bad_engine = MemoryEngine::new();
    bad_engine.load("existing buffer");
    let mut bad_state = DocumentEncoding::new(TextEncoding::Utf8);
    let bad_disk = Some(bad_path.clone());
    let bad_target = Target {
        engine: &bad_engine,
        disk: &bad_disk,
        text_dirty: false,
        read_only: false,
    };
    assert!(matches!(
        bad_state.run(
            EncodingCommand::ReopenWith(TextEncoding::Utf8),
            &bad_target,
            |_| panic!("invalid bytes must fail before confirmation"),
        ),
        Err(EncodingCommandError::Codec(
            CodecError::InvalidEncoding { .. }
        ))
    ));
    assert_eq!(bad_engine.text(), "existing buffer");
    assert_eq!(bad_engine.undo_depth(), 0);
    assert_eq!(bad_state.decoded_as(), TextEncoding::Utf8);
    assert_eq!(fs::read(&bad_path).unwrap(), bad_bytes);

    // Read-only documents refuse every mutating encoding/line-ending command
    // but allow a non-writing reopen.
    let ro_path = scratch.join("readonly.txt");
    fs::write(&ro_path, b"protected original\n").unwrap();
    let ro_bytes = fs::read(&ro_path).unwrap();
    let ro_engine = MemoryEngine::new();
    ro_engine.load("protected original\n");
    let ro_disk = Some(ro_path.clone());
    let mut ro_state = DocumentEncoding::new(TextEncoding::Utf8);
    let ro_before = ro_state;
    let ro_target = Target {
        engine: &ro_engine,
        disk: &ro_disk,
        text_dirty: false,
        read_only: true,
    };
    for command in [
        EncodingCommand::ConvertForSave(TextEncoding::Windows1254),
        EncodingCommand::SetBom(true),
        EncodingCommand::SetLineEnding(TextLineEnding::CrLf),
    ] {
        assert_eq!(
            ro_state.run(command, &ro_target, |_| true),
            Err(EncodingCommandError::ReadOnly),
            "{command:?}"
        );
    }
    assert_eq!(ro_state, ro_before);
    assert_eq!(ro_engine.text(), "protected original\n");
    assert_eq!(ro_engine.undo_depth(), 0);
    assert_eq!(fs::read(&ro_path).unwrap(), ro_bytes);
    assert!(matches!(
        ro_state.run(
            EncodingCommand::ReopenWith(TextEncoding::Utf8),
            &ro_target,
            |_| panic!("reopen is allowed for read-only documents"),
        ),
        Ok(Applied::Reopened {
            encoding: TextEncoding::Utf8,
            discarded_edits: false,
        })
    ));
    assert_eq!(fs::read(&ro_path).unwrap(), ro_bytes);

    // A filesystem read-only file is refused by storage and stays dirty.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = scratch.join("locked.txt");
        fs::write(&locked, b"locked original\n").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o444)).unwrap();
        let (mut file_state, _) = FileState::open(&LocalFiles, &locked).unwrap();
        let error = file_state.save(&LocalFiles, "changed\n").unwrap_err();
        assert!(matches!(
            error,
            StorageError::Io(ref error) if error.kind() == io::ErrorKind::PermissionDenied
        ));
        assert!(file_state.is_dirty("changed\n"));
        assert_eq!(fs::read(&locked).unwrap(), b"locked original\n");
        assert_no_temporaries(scratch.path());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Log following: rotation, incomplete UTF-8, bounds and cancellation
// ---------------------------------------------------------------------------

#[test]
fn t064_log_follower_handles_rotation_incomplete_utf8_bounds_and_cancellation() {
    let scratch = Scratch::new("log-follow");
    let path = scratch.join("app.log");
    fs::write(&path, "first\n").unwrap();
    let mut follower = LogFollower::open_with_limits(&path, RetainLimits::new(4, 256)).unwrap();
    assert_eq!(follower.text(), "first\n");

    // Split a multibyte character across writes; it must be held, not replaced.
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    let turkish = "İzmir 🦀\n";
    let bytes = turkish.as_bytes();
    file.write_all(&bytes[..1]).unwrap();
    file.sync_all().unwrap();
    assert_eq!(follower.poll().unwrap(), None);
    assert!(follower.pending_utf8_len() > 0);
    assert!(!follower.text().contains('\u{FFFD}'));
    file.write_all(&bytes[1..]).unwrap();
    file.sync_all().unwrap();
    let appended = follower.poll().unwrap().expect("character completes");
    assert_eq!(appended.appended(), turkish);
    assert_eq!(follower.text(), "first\nİzmir 🦀\n");
    assert_eq!(follower.pending_utf8_len(), 0);

    // Retention bounds both line count and bytes.
    for i in 0..10 {
        file.write_all(format!("line {i}\n").as_bytes()).unwrap();
    }
    file.sync_all().unwrap();
    let bounded = follower.poll().unwrap().expect("bounded append");
    assert!(matches!(
        &bounded,
        FollowUpdate::Append { trimmed: true, .. }
    ));
    assert!(follower.retained_line_count() <= 4);
    assert!(follower.text().len() <= 256);
    assert!(!follower.text().contains('\u{FFFD}'));
    drop(file);

    // Rename rotation: old lines disappear and the new file is read once.
    fs::rename(&path, scratch.join("app.log.1")).unwrap();
    fs::write(&path, "rotated A\nrotated B\n").unwrap();
    let rotated = follower.poll().unwrap().expect("rotation reset");
    assert_eq!(rotated.reason(), Some(FollowResetReason::Rotation));
    assert_eq!(follower.text(), "rotated A\nrotated B\n");
    assert_eq!(follower.poll().unwrap(), None);

    // Atomic replacement is also a rotation based on file identity.
    let temp = scratch.join("app.log.new");
    fs::write(&temp, "atomic new\n").unwrap();
    fs::rename(&temp, &path).unwrap();
    let replaced = follower.poll().unwrap().expect("atomic replace reset");
    assert_eq!(replaced.reason(), Some(FollowResetReason::Rotation));
    assert_eq!(follower.text(), "atomic new\n");

    // Truncation replaces the retained snapshot instead of appending stale data.
    fs::write(&path, "x\n").unwrap();
    let truncated = follower.poll().unwrap().expect("truncation reset");
    assert_eq!(truncated.reason(), Some(FollowResetReason::Truncation));
    assert_eq!(follower.text(), "x\n");

    // A rotation while an incomplete UTF-8 sequence is pending discards the
    // old pending bytes too.
    let mut partial = OpenOptions::new().append(true).open(&path).unwrap();
    partial.write_all(&[0xC4]).unwrap();
    partial.sync_all().unwrap();
    drop(partial);
    assert_eq!(follower.poll().unwrap(), None);
    assert!(follower.pending_utf8_len() > 0);
    fs::rename(&path, scratch.join("app.log.2")).unwrap();
    fs::write(&path, "fresh after partial\n").unwrap();
    let fresh = follower
        .poll()
        .unwrap()
        .expect("rotation after partial UTF-8");
    assert_eq!(fresh.reason(), Some(FollowResetReason::Rotation));
    assert_eq!(follower.pending_utf8_len(), 0);
    assert_eq!(follower.text(), "fresh after partial\n");

    // A large append is read in bounded chunks and can be cancelled part-way;
    // the next poll resumes without skipping or duplicating lines.
    let cancel_path = scratch.join("cancel.log");
    fs::write(&cancel_path, "start\n").unwrap();
    let mut concurrent =
        LogFollower::open_with_limits(&cancel_path, RetainLimits::new(20_000, 2_000_000)).unwrap();
    let mut big = String::from("start\n");
    for i in 0..8000 {
        big.push_str(&format!("line-{i:04} 🦀\n"));
    }
    fs::write(&cancel_path, &big).unwrap();
    let mut checks = 0usize;
    let partial_update = concurrent
        .poll_with(|| {
            checks += 1;
            checks >= 3
        })
        .unwrap()
        .expect("partial update");
    assert!(partial_update.appended().len() < big.len() - "start\n".len());
    assert!(concurrent.offset() < big.len() as u64);
    assert!(!concurrent.text().contains('\u{FFFD}'));
    loop {
        match concurrent.poll().unwrap() {
            Some(_) => {}
            None => break,
        }
    }
    assert_eq!(concurrent.text(), big);
    assert!(!concurrent.text().contains('\u{FFFD}'));
    assert_eq!(concurrent.poll().unwrap(), None);
}
