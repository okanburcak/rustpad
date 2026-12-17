use super::*;

use std::io::{BufRead, BufReader, Write as _};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::journal::{RetentionPolicy, SnapshotOutcome};
use crate::state::{FileStamp, LanguageChoice, StateStore, ViewState};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t058-{tag}-{}-{}",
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

    fn profile(&self) -> PathBuf {
        self.0.join("profile")
    }

    fn journal_root(&self) -> PathBuf {
        self.profile().join("journal")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open_journal(root: &Path) -> Journal {
    Journal::open(root, RetentionPolicy::default()).unwrap()
}

fn snap(journal: &Journal, key: TabKey, source: u64, meta: &DraftMeta, text: &str) {
    let outcome = journal
        .snapshot(SnapshotRequest {
            id: draft_id_for(key),
            source_revision: source,
            meta,
            text,
        })
        .unwrap();
    assert!(
        matches!(outcome, SnapshotOutcome::Written(_)),
        "{outcome:?}"
    );
}

fn no_keys() -> TabKey {
    panic!("no extra tab key expected")
}

/// Every regular file under `root`, sorted by path, with its exact bytes.
fn tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn visit(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                visit(&path, out);
            } else {
                out.push((path.clone(), fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    visit(root, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

// ---------------------------------------------------------------------------
// Forced exit with a real SIGKILL
// ---------------------------------------------------------------------------

const CHILD_PROFILE_ENV: &str = "RUSTPAD_T058_CHILD_PROFILE";
const CHILD_DOCS_ENV: &str = "RUSTPAD_T058_CHILD_DOCS";
const CHILD_TEST: &str = "recovery::launch::tests::t058_child_session_writer";
const READY: &str = "T058-READY";

const NAMED_DRAFT: &str = "named: edited İzmir 😀\n";
const UNTITLED_DRAFT: &str = "untitled scratch ğüşıöç\n";
const CHANGED_DRAFT: &str = "conflict: my unsaved edit\n";

/// Helper process for the forced-exit test; does nothing when run normally.
#[test]
fn t058_child_session_writer() {
    let (Some(profile), Some(docs)) = (
        std::env::var_os(CHILD_PROFILE_ENV),
        std::env::var_os(CHILD_DOCS_ENV),
    ) else {
        return;
    };
    let profile = PathBuf::from(profile);
    let docs = PathBuf::from(docs);
    let named = docs.join("named.txt");
    let changed = docs.join("changed.json");

    let mut state = WorkspaceState::default();
    let mut a = TabState::file(TabKey(1), &named);
    a.primary = ViewState::at(7);
    a.language = LanguageChoice::Plain;
    let mut b = TabState::untitled(TabKey(2), "Untitled 1");
    b.primary = ViewState::at(4);
    let mut c = TabState::file(TabKey(3), &changed);
    c.secondary = Some(ViewState::at(3));
    state.tabs = vec![a, b, c];
    state.active = Some(TabKey(2));
    StateStore::open(&profile).unwrap().save(&state).unwrap();

    let journal = open_journal(&profile.join("journal"));
    snap(
        &journal,
        TabKey(1),
        1,
        &DraftMeta::for_file(&named, "named.txt"),
        "named: first\n",
    );
    snap(
        &journal,
        TabKey(1),
        2,
        &DraftMeta::for_file(&named, "named.txt"),
        NAMED_DRAFT,
    );
    snap(
        &journal,
        TabKey(2),
        1,
        &DraftMeta::untitled("Untitled 1"),
        UNTITLED_DRAFT,
    );
    snap(
        &journal,
        TabKey(3),
        1,
        &DraftMeta::for_file(&changed, "changed.json"),
        CHANGED_DRAFT,
    );
    // Start on a fresh line so the libtest "test name ... " prefix cannot
    // merge with the readiness marker, and flush immediately.
    let mut out = std::io::stdout().lock();
    writeln!(out, "\n{READY}").unwrap();
    out.flush().unwrap();
    drop(out);
    // Wait to be killed; give up eventually so a broken parent cannot hang us.
    for _ in 0..600 {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Acceptance: named and unnamed tabs come back after a forced exit, a newer
/// external file stays intact and cancelling keeps the recovery copy.
#[test]
fn t058_forced_exit_recovers_named_and_unnamed_tabs() {
    let scratch = Scratch::new("forced-exit");
    let docs = scratch.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    let named = docs.join("named.txt");
    let changed = docs.join("changed.json");
    fs::write(&named, "named: original\n").unwrap();
    fs::write(&changed, "{\"v\": 1}\n").unwrap();

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([CHILD_TEST, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_PROFILE_ENV, scratch.profile())
        .env(CHILD_DOCS_ENV, &docs)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let ready = BufReader::new(stdout)
        .lines()
        .map_while(Result::ok)
        .any(|line| line.trim() == READY);
    assert!(ready, "the child did not confirm its snapshots");
    // Another program rewrites one file while the editor is still running.
    let external = b"{\"v\": 2, \"written\": \"by another program\"}\n";
    fs::write(&changed, external).unwrap();
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert!(!status.success());
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(9));
    }

    // Next launch.
    let state = StateStore::open(&scratch.profile()).unwrap().load().state;
    let journal = open_journal(&scratch.journal_root());
    let first = offer(&journal, &state).unwrap();
    let keys: Vec<u64> = first.candidates.iter().map(|c| c.tab.key.0).collect();
    assert_eq!(keys, vec![1, 2, 3], "saved tab order is kept");
    assert!(first.candidates.iter().all(|c| c.from_session));

    let a = &first.candidates[0];
    assert_eq!(a.kind, RecoveryKind::Unsaved);
    assert_eq!(a.text(), NAMED_DRAFT, "newest confirmed revision");
    assert_eq!(a.history.len(), 1, "older revision retained");
    assert_eq!(a.tab.primary.cursor, 7);
    assert_eq!(a.tab.language, LanguageChoice::Plain);
    let b = &first.candidates[1];
    assert_eq!(b.kind, RecoveryKind::Untitled);
    assert_eq!(b.text(), UNTITLED_DRAFT);
    assert_eq!(b.tab.title, "Untitled 1");
    let c = &first.candidates[2];
    assert_eq!(c.kind, RecoveryKind::ExternallyChanged);
    assert!(first.notices.iter().any(|n| n.contains("changed.json")));
    assert!(first.has_recovery_for(&state.tabs[0]));
    assert_eq!(first.summary().len(), 3);

    // Cancel: nothing is destroyed and the same offer comes back.
    let journal_before_cancel = tree(&scratch.journal_root());
    assert!(!journal_before_cancel.is_empty());
    let mut keys = key_source(&state, &first);
    for candidate in &first.candidates {
        assert_eq!(
            apply_choice(&journal, candidate, RecoveryChoice::Later, &mut keys).unwrap(),
            ChoiceOutcome::Kept
        );
    }
    assert_eq!(
        tree(&scratch.journal_root()),
        journal_before_cancel,
        "cancelling must leave every recovery file and its bytes untouched"
    );
    drop(journal);
    let journal = open_journal(&scratch.journal_root());
    let again = offer(&journal, &state).unwrap();
    assert_eq!(again.candidates, first.candidates);

    // Restore everything.
    let mut opened = Vec::new();
    for candidate in &again.candidates {
        match apply_choice(&journal, candidate, RecoveryChoice::Restore, &mut keys).unwrap() {
            ChoiceOutcome::Restored(tabs) => opened.extend(tabs),
            other => panic!("expected a restore, got {other:?}"),
        }
    }
    assert_eq!(opened.len(), 4, "the conflicting file opens twice");
    assert_eq!(opened[0].tab.path.as_deref(), Some(named.as_path()));
    assert_eq!(opened[0].content, TabContent::Recovered(NAMED_DRAFT.into()));
    assert_eq!(opened[0].draft, Some(draft_id_for(TabKey(1))));
    assert!(opened[0].base.is_some());
    assert_eq!(opened[1].tab.path, None);
    assert_eq!(
        opened[1].content,
        TabContent::Recovered(UNTITLED_DRAFT.into())
    );
    // Conflict: recovered draft as a separate untitled tab plus the disk file.
    assert_eq!(opened[2].tab.path, None);
    assert_eq!(opened[2].tab.title, "changed.json (recovered draft)");
    assert_eq!(
        opened[2].content,
        TabContent::Recovered(CHANGED_DRAFT.into())
    );
    assert_eq!(opened[2].origin_hint.as_deref(), Some(changed.as_path()));
    assert_eq!(opened[2].tab.secondary, Some(ViewState::at(3)));
    assert_eq!(opened[3].tab.path.as_deref(), Some(changed.as_path()));
    assert_eq!(opened[3].content, TabContent::LoadFromDisk);
    assert_eq!(opened[3].draft, None);
    let mut all_keys: Vec<u64> = opened.iter().map(|t| t.tab.key.0).collect();
    all_keys.sort_unstable();
    all_keys.dedup();
    assert_eq!(all_keys.len(), 4, "tab keys are unique");

    // The newer external file is intact; originals were never written.
    assert_eq!(fs::read(&changed).unwrap(), external);
    assert_eq!(fs::read(&named).unwrap(), b"named: original\n");

    // Restoring does not consume the recovery content either.
    assert_eq!(journal.recover().unwrap().drafts.len(), 3);
}

// ---------------------------------------------------------------------------
// Focused cases
// ---------------------------------------------------------------------------

#[test]
fn t058_draft_ids_round_trip_tab_keys() {
    for key in [0, 1, 42, u64::MAX] {
        assert_eq!(tab_key_of(draft_id_for(TabKey(key))), Some(TabKey(key)));
    }
    assert_eq!(tab_key_of(DraftId(7)), None);
    assert_ne!(draft_id_for(TabKey(0)), DraftId(0));
}

#[test]
fn t058_conflict_keeps_both_copies_and_export_never_overwrites() {
    let scratch = Scratch::new("conflict");
    let file = scratch.path().join("notes.txt");
    fs::write(&file, "base\n").unwrap();
    let journal = open_journal(&scratch.journal_root());
    let meta = DraftMeta::for_file(&file, "notes.txt");
    snap(&journal, TabKey(5), 1, &meta, "base plus my edit\n");
    fs::write(&file, "rewritten elsewhere, longer\n").unwrap();

    let state = WorkspaceState {
        tabs: vec![TabState::file(TabKey(5), &file)],
        ..WorkspaceState::default()
    };
    let offer = offer(&journal, &state).unwrap();
    let candidate = &offer.candidates[0];
    assert_eq!(candidate.kind, RecoveryKind::ExternallyChanged);

    let first = export_conflict_copy(&candidate.snapshot, scratch.path()).unwrap();
    assert_eq!(first, scratch.path().join("notes.recovered-1.txt"));
    let second = export_conflict_copy(&candidate.snapshot, scratch.path()).unwrap();
    assert_eq!(second, scratch.path().join("notes.recovered-1-2.txt"));
    assert_eq!(fs::read(&first).unwrap(), b"base plus my edit\n");
    assert_eq!(fs::read(&second).unwrap(), b"base plus my edit\n");
    assert_eq!(fs::read(&file).unwrap(), b"rewritten elsewhere, longer\n");
    // Exporting keeps the journal copy as well.
    assert_eq!(journal.recover().unwrap().drafts.len(), 1);

    // Untitled drafts get a sanitized title-based name.
    let mut untitled = candidate.snapshot.clone();
    untitled.meta = DraftMeta::untitled("a/b");
    assert_eq!(
        conflict_copy_path(&untitled, scratch.path()),
        scratch.path().join("a_b.recovered-1.txt")
    );
}

#[test]
fn t058_discard_is_the_only_destructive_choice() {
    let scratch = Scratch::new("discard");
    let journal = open_journal(&scratch.journal_root());
    snap(
        &journal,
        TabKey(1),
        1,
        &DraftMeta::untitled("Untitled 1"),
        "keep me",
    );
    snap(
        &journal,
        TabKey(2),
        1,
        &DraftMeta::untitled("Untitled 2"),
        "drop me",
    );
    let state = WorkspaceState {
        tabs: vec![
            TabState::untitled(TabKey(1), "Untitled 1"),
            TabState::untitled(TabKey(2), "Untitled 2"),
        ],
        ..WorkspaceState::default()
    };
    let first = offer(&journal, &state).unwrap();
    assert_eq!(first.candidates.len(), 2);
    let mut keys = no_keys;
    for choice in [RecoveryChoice::Later, RecoveryChoice::Restore] {
        apply_choice(&journal, &first.candidates[0], choice, &mut keys).unwrap();
    }
    assert_eq!(
        apply_choice(
            &journal,
            &first.candidates[1],
            RecoveryChoice::Discard,
            &mut keys
        )
        .unwrap(),
        ChoiceOutcome::Discarded
    );
    drop(journal);
    let journal = open_journal(&scratch.journal_root());
    let after = offer(&journal, &state).unwrap();
    assert_eq!(after.candidates.len(), 1);
    assert_eq!(after.candidates[0].text(), "keep me");
}

#[test]
fn t058_drafts_without_session_record_are_still_offered() {
    let scratch = Scratch::new("orphans");
    let file = scratch.path().join("lost.rs");
    fs::write(&file, "fn main() {}\n").unwrap();
    let journal = open_journal(&scratch.journal_root());
    snap(
        &journal,
        TabKey(9),
        1,
        &DraftMeta::untitled("Untitled 3"),
        "orphan text",
    );
    snap(
        &journal,
        TabKey(4),
        1,
        &DraftMeta::for_file(&file, "lost.rs"),
        "fn main() { edited }\n",
    );

    // Only tab 9 survived in the workspace state; the draft of tab 4 has no
    // record and gets a synthesized tab with its own key.
    let state = WorkspaceState {
        tabs: vec![TabState::untitled(TabKey(9), "Other")],
        ..WorkspaceState::default()
    };
    let offer = offer(&journal, &state).unwrap();
    assert_eq!(offer.candidates.len(), 2);
    assert!(offer.candidates[0].from_session);
    assert_eq!(offer.candidates[0].tab.key, TabKey(9));
    let orphan = &offer.candidates[1];
    assert!(!orphan.from_session);
    assert_eq!(orphan.tab.key, TabKey(4));
    assert_eq!(orphan.tab.path.as_deref(), Some(file.as_path()));
    assert_eq!(orphan.kind, RecoveryKind::Unsaved);

    // With no state at all, everything is still offered.
    let empty = join(&WorkspaceState::default(), &journal.recover().unwrap());
    assert_eq!(empty.candidates.len(), 2);
    assert!(empty.candidates.iter().all(|c| !c.from_session));
}

#[test]
fn t058_foreign_draft_ids_join_by_path_and_missing_origin_is_recovery_only() {
    let scratch = Scratch::new("by-path");
    let file = scratch.path().join("data.xml");
    fs::write(&file, "<a/>").unwrap();
    let gone = scratch.path().join("gone.txt");
    fs::write(&gone, "x").unwrap();
    let journal = open_journal(&scratch.journal_root());
    let foreign = DraftId::generate();
    journal
        .snapshot(SnapshotRequest {
            id: foreign,
            source_revision: 1,
            meta: &DraftMeta::for_file(&file, "data.xml"),
            text: "<a>edited</a>",
        })
        .unwrap();
    snap(
        &journal,
        TabKey(2),
        1,
        &DraftMeta::for_file(&gone, "gone.txt"),
        "only copy",
    );
    fs::remove_file(&gone).unwrap();

    let mut tab = TabState::file(TabKey(1), &file);
    tab.primary = ViewState::at(500);
    let state = WorkspaceState {
        tabs: vec![tab, TabState::file(TabKey(2), &gone)],
        ..WorkspaceState::default()
    };
    let offer = offer(&journal, &state).unwrap();
    assert_eq!(offer.candidates.len(), 2);
    let by_path = &offer.candidates[0];
    assert_eq!(by_path.draft, foreign);
    assert_eq!(by_path.tab.key, TabKey(1));
    assert!(by_path.from_session);
    assert_eq!(by_path.kind, RecoveryKind::Unsaved);
    assert_eq!(by_path.tab.primary.cursor, "<a>edited</a>".len(), "clamped");

    let missing = &offer.candidates[1];
    assert!(matches!(missing.kind, RecoveryKind::OriginMissing { .. }));
    let tabs = restore_tabs(missing, &mut no_keys);
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].tab.path, None);
    assert_eq!(tabs[0].tab.title, "gone.txt (recovered)");
    assert_eq!(tabs[0].origin_hint.as_deref(), Some(gone.as_path()));
    assert!(
        !gone.exists(),
        "recovery never recreates the file by itself"
    );
}

#[test]
fn t058_legacy_drafts_are_imported_once_and_classified() {
    let scratch = Scratch::new("legacy");
    let same = scratch.path().join("same.txt");
    let edited = scratch.path().join("edited.txt");
    fs::write(&same, "on disk").unwrap();
    fs::write(&edited, "changed after v0.1 exit").unwrap();
    let legacy = vec![
        LegacyDraft {
            key: TabKey(1),
            path: Some(same.clone()),
            title: "same.txt".into(),
            draft: Some("v0.1 draft of same".into()),
            original_bytes: Some(b"on disk".to_vec()),
        },
        LegacyDraft {
            key: TabKey(2),
            path: Some(edited.clone()),
            title: "edited.txt".into(),
            draft: Some("v0.1 draft of edited".into()),
            original_bytes: Some(b"what v0.1 loaded".to_vec()),
        },
        LegacyDraft {
            key: TabKey(3),
            path: None,
            title: "Untitled 1".into(),
            draft: Some("v0.1 untitled".into()),
            original_bytes: None,
        },
        LegacyDraft {
            key: TabKey(4),
            path: Some(same.clone()),
            title: "clean".into(),
            draft: None,
            original_bytes: None,
        },
    ];
    let journal = open_journal(&scratch.journal_root());
    assert_eq!(import_legacy(&journal, &legacy).unwrap().len(), 3);
    drop(journal);
    let journal = open_journal(&scratch.journal_root());
    assert!(
        import_legacy(&journal, &legacy).unwrap().is_empty(),
        "idempotent"
    );

    let state = WorkspaceState {
        tabs: (1..=3)
            .map(|k| TabState::untitled(TabKey(k), "x"))
            .collect(),
        ..WorkspaceState::default()
    };
    let offer = offer(&journal, &state).unwrap();
    let kinds: Vec<&RecoveryKind> = offer.candidates.iter().map(|c| &c.kind).collect();
    assert_eq!(
        kinds,
        vec![
            &RecoveryKind::Unsaved,
            &RecoveryKind::ExternallyChanged,
            &RecoveryKind::Untitled
        ]
    );
    assert_eq!(
        offer.candidates[0].tab.path.as_deref(),
        Some(same.as_path())
    );
    assert_eq!(offer.candidates[0].tab.title, "same.txt");
    assert_eq!(fs::read(&edited).unwrap(), b"changed after v0.1 exit");
}

#[test]
fn t058_synthesized_keys_do_not_hang_at_max_tab_key() {
    let scratch = Scratch::new("max-key");
    let journal = open_journal(&scratch.journal_root());
    journal
        .snapshot(SnapshotRequest {
            id: DraftId::generate(),
            source_revision: 1,
            meta: &DraftMeta::untitled("orphan"),
            text: "orphan",
        })
        .unwrap();
    let state = WorkspaceState {
        tabs: vec![TabState::untitled(TabKey(u64::MAX), "saved")],
        ..WorkspaceState::default()
    };
    let offered = offer(&journal, &state).unwrap();
    assert_eq!(offered.candidates.len(), 1);
    assert_ne!(offered.candidates[0].tab.key, TabKey(u64::MAX));
    let mut keys = key_source(&state, &offered);
    let first = keys();
    let second = keys();
    assert_ne!(first, TabKey(u64::MAX));
    assert_ne!(first, offered.candidates[0].tab.key);
    assert_ne!(first, second);
}

#[test]
fn t058_restore_preserves_recorded_encoding_and_conflicting_disk() {
    let scratch = Scratch::new("encoding");
    let file = scratch.path().join("turkish.txt");
    fs::write(&file, b"original\n").unwrap();
    let journal = open_journal(&scratch.journal_root());
    let mut meta = DraftMeta::for_file(&file, "turkish.txt");
    meta.encoding = Some("windows-1254".into());
    let outcome = journal
        .snapshot(SnapshotRequest {
            id: draft_id_for(TabKey(7)),
            source_revision: 1,
            meta: &meta,
            text: "İzmir düzenlendi\n",
        })
        .unwrap();
    assert!(matches!(outcome, SnapshotOutcome::Written(_)));
    let external = b"newer external copy\r\n";
    fs::write(&file, external).unwrap();

    let state = WorkspaceState {
        tabs: vec![TabState::file(TabKey(7), &file)],
        ..WorkspaceState::default()
    };
    let offered = offer(&journal, &state).unwrap();
    let candidate = &offered.candidates[0];
    assert_eq!(candidate.kind, RecoveryKind::ExternallyChanged);
    assert_eq!(
        candidate.snapshot.meta.encoding.as_deref(),
        Some("windows-1254")
    );

    let mut next = TabKey(8).0;
    let mut fresh = || {
        let key = TabKey(next);
        next += 1;
        key
    };
    let ChoiceOutcome::Restored(tabs) =
        apply_choice(&journal, candidate, RecoveryChoice::Restore, &mut fresh).unwrap()
    else {
        panic!("restore must return tabs");
    };
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[0].encoding.as_deref(), Some("windows-1254"));
    assert_eq!(
        tabs[0].content,
        TabContent::Recovered("İzmir düzenlendi\n".into())
    );
    assert_eq!(tabs[1].content, TabContent::LoadFromDisk);
    assert_eq!(tabs[1].encoding, None);
    assert_eq!(tabs[1].tab.encoding.as_deref(), Some("windows-1254"));
    assert_eq!(fs::read(&file).unwrap(), external, "disk copy stays intact");
    assert_eq!(
        journal.recover().unwrap().drafts[0].snapshot.text,
        "İzmir düzenlendi\n",
        "restoring keeps the journal copy available"
    );
}

#[test]
fn t066_pending_save_conversion_does_not_change_disk_decoding() {
    let scratch = Scratch::new("conversion");
    let file = scratch.path().join("istanbul.txt");
    fs::write(&file, "İstanbul ışık\n").unwrap();
    let journal = open_journal(&scratch.journal_root());
    let mut meta = DraftMeta::for_file(&file, "istanbul.txt");
    // Decoded as UTF-8, "Save with Encoding > Windows-1254" not yet saved.
    meta.encoding = Some("windows-1254".into());
    meta.disk_encoding = Some("utf-8".into());
    journal
        .snapshot(SnapshotRequest {
            id: draft_id_for(TabKey(3)),
            source_revision: 2,
            meta: &meta,
            text: "İstanbul ışık edited\n",
        })
        .unwrap();
    // Externally rewritten (still UTF-8) while RustPad was closed.
    fs::write(&file, "Ankara ğüşiöç değişti\n").unwrap();

    let state = WorkspaceState {
        tabs: vec![TabState::file(TabKey(3), &file)],
        ..WorkspaceState::default()
    };
    let offered = offer(&journal, &state).unwrap();
    let candidate = &offered.candidates[0];
    assert_eq!(candidate.kind, RecoveryKind::ExternallyChanged);
    assert_eq!(
        candidate.snapshot.meta.disk_encoding.as_deref(),
        Some("utf-8")
    );
    let mut next = 10u64;
    let mut fresh = || {
        next += 1;
        TabKey(next)
    };
    let tabs = restore_tabs(candidate, &mut fresh);
    assert_eq!(tabs.len(), 2);
    // The draft keeps its pending conversion and knows the disk codec.
    assert_eq!(tabs[0].encoding.as_deref(), Some("windows-1254"));
    assert_eq!(tabs[0].disk_encoding.as_deref(), Some("utf-8"));
    // The disk copy is read as UTF-8, not as the draft's save encoding.
    assert_eq!(tabs[1].content, TabContent::LoadFromDisk);
    assert_eq!(tabs[1].tab.encoding.as_deref(), Some("utf-8"));
    assert_eq!(tabs[1].encoding, None);
}

#[test]
fn t058_damaged_newest_revision_falls_back_to_confirmed_older_one() {
    let scratch = Scratch::new("damaged");
    let file = scratch.path().join("damaged.txt");
    fs::write(&file, "base\n").unwrap();
    let key = TabKey(6);
    let meta = DraftMeta::for_file(&file, "damaged.txt");
    let journal = open_journal(&scratch.journal_root());
    snap(&journal, key, 1, &meta, "first confirmed edit\n");
    snap(&journal, key, 2, &meta, "second confirmed edit\n");

    let draft_dir = scratch
        .journal_root()
        .join("drafts")
        .join(draft_id_for(key).to_string());
    let newest = draft_dir.join(format!("{:016x}.draft", 2));
    fs::write(&newest, b"torn tail").unwrap();
    let quarantined = draft_dir.join(format!("{:016x}.draft.corrupt", 2));
    assert!(!quarantined.exists());

    let state = WorkspaceState {
        tabs: vec![TabState::file(key, &file)],
        ..WorkspaceState::default()
    };
    let offered = offer(&journal, &state).unwrap();
    let candidate = &offered.candidates[0];
    assert_eq!(candidate.text(), "first confirmed edit\n");
    assert_eq!(candidate.kind, RecoveryKind::Unsaved);
    assert_eq!(candidate.quarantined, vec![quarantined.clone()]);
    assert!(offered.notices.iter().any(|n| n.contains("damaged")));
    assert_eq!(
        fs::read(&quarantined).unwrap(),
        b"torn tail",
        "damaged record is kept, not deleted"
    );
    assert_eq!(fs::read(&file).unwrap(), b"base\n");
}

#[test]
fn t058_check_disk_distinguishes_states() {
    let scratch = Scratch::new("disk");
    let file = scratch.path().join("f.txt");
    fs::write(&file, "one").unwrap();
    let base = BaseFingerprint::of(&file).ok();
    assert_eq!(check_disk(&file, base), DiskState::Unchanged);
    assert_eq!(check_disk(&file, None), DiskState::Changed);
    fs::write(&file, "one two").unwrap();
    assert_eq!(check_disk(&file, base), DiskState::Changed);
    assert!(matches!(
        check_disk(scratch.path(), base),
        DiskState::Unavailable(_)
    ));
    assert_eq!(
        check_disk(&scratch.path().join("missing"), base),
        DiskState::Missing
    );
    assert_eq!(
        check_disk(&file.join("below-a-file"), base),
        DiskState::Missing
    );
}

#[test]
fn t066_moved_file_draft_joins_at_new_path() {
    let scratch = Scratch::new("moved-draft");
    let a = scratch.path().join("a.txt");
    let b = scratch.path().join("b.txt");
    fs::write(&a, "base\n").unwrap();
    let meta = DraftMeta::for_file(&a, "a.txt");
    let key = TabKey(1);
    let journal = open_journal(&scratch.journal_root());
    snap(&journal, key, 1, &meta, "base edited\n");

    let mut state_tab = TabState::file(key, &a);
    state_tab.stamp = FileStamp::of(&a).ok();
    let mut state = WorkspaceState {
        tabs: vec![state_tab],
        active: Some(key),
        ..WorkspaceState::default()
    };
    fs::rename(&a, &b).unwrap();
    // This is the state after plan_restore followed the moved file identity.
    state.tabs[0].path = Some(b.clone());
    state.tabs[0].title = "b.txt".into();
    state.tabs[0].stamp = FileStamp::of(&b).ok();

    let offered = offer(&journal, &state).unwrap();
    assert_eq!(offered.candidates.len(), 1);
    let candidate = &offered.candidates[0];
    assert_eq!(candidate.kind, RecoveryKind::Unsaved);
    assert_eq!(candidate.tab.path.as_deref(), Some(b.as_path()));

    let mut fresh = no_keys;
    let tabs = restore_tabs(candidate, &mut fresh);
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].tab.path.as_deref(), Some(b.as_path()));
    assert_eq!(tabs[0].origin_hint.as_deref(), Some(b.as_path()));
    assert_eq!(
        tabs[0].content,
        TabContent::Recovered("base edited\n".into())
    );
    assert_eq!(fs::read(&b).unwrap(), b"base\n");
}
