// RustPad v0.4 release acceptance tests (T066).
//
// These tests drive the real GTK window, the product filesystem store, the
// real session profile (state store and crash-safe journal), the live Find
// dialog, real split panes, watchers, read-only guards and log following.
// They cover a fresh profile (clean installation), a forced exit followed by
// restart, a v0.1 session upgrade, Windows-1254 byte round trips, split views
// and read-only enforcement.
//
// Acceptance check: restart with unsaved work and externally changed files,
// recover the correct text and reopen a Turkish Windows-1254 file byte for
// byte. The measured journal interval is printed by
// `t066_live_crash_recovery_and_conflicts` and bounded by
// `T066_JOURNAL_INTERVAL_LIMIT_MS`.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::prelude::*;
use rustpad_app::conflicts::{ConflictChoice, WriteExpectation};
use rustpad_app::encoding::Encoding as TextEncoding;
use rustpad_app::find_dialog::FindAction;
use rustpad_app::launch::main_window_at;
use rustpad_app::shell::{Shell, Tab};
use rustpad_contracts::{Edit, Language};
use rustpad_editor::{gtk_thread, EditorEngine};
use rustpad_session::recovery::draft_id_for;
use rustpad_session::state::{LoadSource, StateStore};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The T066 live journal measurement must stay inside this ceiling.
const T066_JOURNAL_INTERVAL_LIMIT_MS: u64 = 2_000;

/// The journal writer coalesces edits for this configured debounce before it
/// writes a confirmed snapshot (mirrors `rustpad_app::session::JOURNAL_DEBOUNCE`).
const T066_JOURNAL_DEBOUNCE_MS: u64 = 120;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t066-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }

    fn write(&self, relative: &str, bytes: impl AsRef<[u8]>) -> PathBuf {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pump() {
    let context = glib::MainContext::default();
    for _ in 0..6 {
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(8));
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let context = glib::MainContext::default();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Activate the shell shortcut registered for `accel`, as a key press would.
fn press(shell: &Shell, accel: &str) -> bool {
    let wanted = gtk::ShortcutTrigger::parse_string(accel)
        .unwrap_or_else(|| panic!("bad accel {accel}"))
        .to_str();
    let controller = shell.shortcuts();
    let shortcut = (0..controller.n_items())
        .filter_map(|i| controller.item(i)?.downcast::<gtk::Shortcut>().ok())
        .find(|s| s.trigger().is_some_and(|t| t.to_str() == wanted))
        .unwrap_or_else(|| panic!("no shortcut for {accel}"));
    shortcut
        .action()
        .unwrap()
        .activate(gtk::ShortcutActionFlags::empty(), shell.window(), None)
}

/// Build the real launch window with a private session profile and product
/// storage (`LocalFiles`) on the GTK main thread.
fn live_shell(profile: &Path) -> (gtk::Window, Rc<Shell>) {
    let window = gtk::Window::new();
    let shell = main_window_at(&window, Some(profile));
    shell.present();
    pump();
    (window, shell)
}

fn append_text(tab: &Tab, text: &str) {
    let buffer = tab.engine().buffer();
    buffer.begin_user_action();
    buffer.insert(&mut buffer.end_iter(), text);
    buffer.end_user_action();
}

fn tab_with_path(shell: &Shell, path: &Path) -> Option<Rc<Tab>> {
    shell
        .tabs()
        .tabs()
        .into_iter()
        .find(|tab| tab.path().as_deref() == Some(path))
}

fn tab_with_text(shell: &Shell, text: &str) -> Option<Rc<Tab>> {
    shell
        .tabs()
        .tabs()
        .into_iter()
        .find(|tab| tab.engine().text() == text)
}

// ---------------------------------------------------------------------------
// T066: forced exit, recovery, conflicts, upgrade and journal interval
// ---------------------------------------------------------------------------

const CHILD_PROFILE_ENV: &str = "RUSTPAD_T066_CHILD_PROFILE";
const CHILD_DOCS_ENV: &str = "RUSTPAD_T066_CHILD_DOCS";
const CHILD_TEST: &str = "t066_child_crash_recovery_writer";
const T066_READY: &str = "T066-READY";
const T066_INTERVAL_PREFIX: &str = "T066-INTERVAL ";

const NAMED_INITIAL: &str = "base notes\n";
const NAMED_APPEND: &str = "local unsaved Turkish ğüşıöç\n";
const UNTITLED_DIRTY: &str = "scratch unsaved İzmir 🦀\n";
const EXTERNAL_NOTES: &str = "external newer notes\n";
const STABLE_INITIAL: &str = "stable clean\n";

fn named_dirty() -> String {
    format!("{NAMED_INITIAL}{NAMED_APPEND}")
}

/// Helper process for forced termination: it edits two real live tabs,
/// confirms both journal snapshots through the background writer, flushes the
/// workspace state and waits to be killed with SIGKILL. It does nothing when
/// run normally.
#[test]
fn t066_child_crash_recovery_writer() {
    let (Some(profile), Some(docs)) = (
        std::env::var_os(CHILD_PROFILE_ENV),
        std::env::var_os(CHILD_DOCS_ENV),
    ) else {
        return;
    };
    let profile = PathBuf::from(profile);
    let docs = PathBuf::from(docs);

    gtk_thread::run(move || {
        let window = gtk::Window::new();
        let shell = main_window_at(&window, Some(&profile));
        window.present();
        pump();

        let notes_path = docs.join("notes.txt");
        let notes = shell.open_path(&notes_path).unwrap();
        assert_eq!(notes.engine().text(), NAMED_INITIAL);
        append_text(&notes, NAMED_APPEND);
        notes.set_cursor_byte(5);
        let _ = notes.set_language_override(Some(Language::Json));

        let stable_path = docs.join("stable.txt");
        let stable = shell.open_path(&stable_path).unwrap();
        assert_eq!(stable.engine().text(), STABLE_INITIAL);

        shell.registry().dispatch("new-tab");
        pump();
        let untitled = shell.current().unwrap();
        assert_eq!(untitled.path(), None);
        append_text(&untitled, UNTITLED_DIRTY);

        let edit_done = Instant::now();
        let runtime = shell.session().expect("live session runtime");
        runtime.submit_journal(&notes);
        runtime.submit_journal(&untitled);

        let expected_named = named_dirty();
        let journal = runtime.journal();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let recovery = journal.recover().unwrap();
            let has_named = recovery
                .drafts
                .iter()
                .any(|draft| draft.snapshot.text == expected_named);
            let has_untitled = recovery
                .drafts
                .iter()
                .any(|draft| draft.snapshot.text == UNTITLED_DIRTY);
            if has_named && has_untitled {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "journal did not confirm both dirty tabs before the deadline"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let interval_ms = u64::try_from(edit_done.elapsed().as_millis()).unwrap_or(u64::MAX);
        runtime.flush(shell.tabs()).unwrap();

        {
            let mut out = std::io::stdout().lock();
            writeln!(out, "{T066_INTERVAL_PREFIX}{interval_ms}").unwrap();
            writeln!(out).unwrap();
            writeln!(out, "{T066_READY}").unwrap();
            out.flush().unwrap();
        }

        // Wait to be killed; give up eventually so a broken parent cannot hang us.
        for _ in 0..600 {
            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

#[test]
fn t066_live_crash_recovery_and_conflicts() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("crash");
        let docs = scratch.path("docs");
        fs::create_dir_all(&docs).unwrap();
        let notes = docs.join("notes.txt");
        let stable = docs.join("stable.txt");
        fs::write(&notes, NAMED_INITIAL).unwrap();
        fs::write(&stable, STABLE_INITIAL).unwrap();
        let profile = scratch.path("profile");

        // Clean installation: start with no profile at all, edit dirty tabs in
        // a real child window, confirm the journal, then kill it with SIGKILL.
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([CHILD_TEST, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD_PROFILE_ENV, &profile)
            .env(CHILD_DOCS_ENV, &docs)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (lines, receiver) = mpsc::channel::<String>();
        let reader = std::thread::spawn(move || {
            for line in stdout.lines() {
                let Ok(line) = line else { break };
                if lines.send(line).is_err() {
                    break;
                }
            }
        });

        let deadline = Instant::now() + Duration::from_secs(25);
        let mut ready = false;
        let mut interval_ms: Option<u64> = None;
        while !ready {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child did not confirm the journal and become ready");
            }
            match receiver.recv_timeout(remaining) {
                Ok(line) => {
                    // The test harness may prepend its "test <name> ... "
                    // status text on the same line as the child's first write.
                    if let Some(index) = line.find(T066_INTERVAL_PREFIX) {
                        let rest = &line[index + T066_INTERVAL_PREFIX.len()..];
                        interval_ms = rest.trim().parse().ok();
                    }
                    if line.trim() == T066_READY {
                        ready = true;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("timed out waiting for the child journal confirmation");
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if !ready {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child exited before confirming the journal");
        }

        child.kill().unwrap();
        let status = child.wait().unwrap();
        let _ = reader.join();
        assert!(!status.success(), "child must be killed, not exit cleanly");
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(status.signal(), Some(9));
        }
        let interval_ms = interval_ms.expect("child measured the journal interval");
        assert!(
            interval_ms <= T066_JOURNAL_INTERVAL_LIMIT_MS,
            "measured journal interval {interval_ms} ms exceeds {T066_JOURNAL_INTERVAL_LIMIT_MS} ms"
        );
        eprintln!(
            "T066 measured journal interval: {interval_ms} ms (configured debounce {T066_JOURNAL_DEBOUNCE_MS} ms)"
        );
        assert!(
            profile.join("profile.lock").exists(),
            "killed child leaves a stale lease that the next launch must reclaim"
        );

        // Another program changes the saved file while RustPad is not running.
        fs::write(&notes, EXTERNAL_NOTES).unwrap();

        let expected_named = named_dirty();
        let (window, shell) = live_shell(&profile);
        let runtime = shell.session().expect("session runtime attached");
        assert!(
            runtime
                .state_store()
                .load()
                .notices
                .iter()
                .all(|notice| !notice.contains("damaged")),
            "the flushed workspace state must load cleanly after the crash"
        );

        let tabs = shell.tabs().tabs();
        let disk_notes = tab_with_path(&shell, &notes).expect("current disk copy reopened");
        assert_eq!(disk_notes.engine().text(), EXTERNAL_NOTES);
        assert!(!disk_notes.is_dirty(), "the disk copy opens clean");

        let recovered_notes =
            tab_with_text(&shell, &expected_named).expect("conflicting draft recovered");
        assert!(recovered_notes.is_dirty());
        assert_eq!(
            recovered_notes.path(),
            None,
            "the recovered draft never targets the changed original"
        );
        assert!(recovered_notes.title().contains("recovered draft"));
        assert_eq!(recovered_notes.engine().language(), Some(Language::Json));
        assert_eq!(recovered_notes.cursor_byte(), 5);

        let untitled = tab_with_text(&shell, UNTITLED_DIRTY).expect("untitled draft recovered");
        assert!(untitled.is_dirty());
        assert_eq!(untitled.path(), None);
        assert_eq!(shell.current().unwrap().id(), untitled.id());

        let clean_stable = tab_with_path(&shell, &stable).expect("clean file restored");
        assert_eq!(clean_stable.engine().text(), STABLE_INITIAL);
        assert!(!clean_stable.is_dirty());
        assert_eq!(
            tabs.len(),
            4,
            "recovered + disk copy + clean file + untitled"
        );

        // Restoring never deletes recovery content; only a deliberate save or
        // discard removes it.
        let recovery = runtime.journal().recover().unwrap();
        assert_eq!(recovery.drafts.len(), 2);
        assert!(recovery
            .drafts
            .iter()
            .any(|draft| draft.snapshot.text == expected_named));
        assert!(recovery
            .drafts
            .iter()
            .any(|draft| draft.snapshot.text == UNTITLED_DIRTY));
        assert_eq!(fs::read(&notes).unwrap(), EXTERNAL_NOTES.as_bytes());

        // Saving the recovered conflict copy to a new file keeps the original
        // externally changed file intact and releases that journal draft.
        let recovered_path = docs.join("notes.recovered-copy.txt");
        assert!(shell.save_tab(&recovered_notes, Some(&recovered_path)));
        assert_eq!(
            fs::read(&recovered_path).unwrap(),
            expected_named.as_bytes()
        );
        assert_eq!(fs::read(&notes).unwrap(), EXTERNAL_NOTES.as_bytes());
        assert!(!recovered_notes.is_dirty());
        assert_eq!(runtime.journal().recover().unwrap().drafts.len(), 1);

        // Deliberately discarding the recovered untitled tab removes its record.
        runtime.discard_draft(&untitled);
        assert!(runtime.journal().recover().unwrap().drafts.is_empty());

        // Live dirty file conflict: both versions are kept, repeated events
        // merge into one prompt, and Save is blocked by the pre-write recheck.
        shell.show_tab(&clean_stable);
        pump();
        append_text(&clean_stable, "local conflict edit\n");
        let local_stable = format!("{STABLE_INITIAL}local conflict edit\n");
        assert_eq!(clean_stable.engine().text(), local_stable);
        fs::write(&stable, b"external stable version\n").unwrap();
        let modes = shell.file_modes().unwrap();
        modes.poll_watchers(&shell);
        assert_eq!(shell.conflict_manager().pending_conflicts().len(), 1);
        assert!(modes.has_prompt(clean_stable.id()));
        assert_eq!(clean_stable.engine().text(), local_stable);
        assert_eq!(fs::read(&stable).unwrap(), b"external stable version\n");

        modes.poll_watchers(&shell);
        assert_eq!(
            shell.conflict_manager().pending_conflicts().len(),
            1,
            "repeated polls keep one pending conflict and one prompt"
        );
        shell.save_current();
        assert!(
            shell.status_label().text().contains("changed on disk"),
            "status: {}",
            shell.status_label().text()
        );
        assert_eq!(fs::read(&stable).unwrap(), b"external stable version\n");
        assert_eq!(clean_stable.engine().text(), local_stable);

        modes.resolve_conflict(clean_stable.id(), ConflictChoice::KeepLocal);
        assert!(shell.conflict_manager().pending_conflicts().is_empty());
        assert!(!modes.has_prompt(clean_stable.id()));
        assert_eq!(clean_stable.engine().text(), local_stable);
        assert_eq!(fs::read(&stable).unwrap(), b"external stable version\n");

        window.destroy();
        drop(shell);

        // Version upgrade: a v0.1 binary session is read without modifying it,
        // its dirty draft is imported into the journal, a clean existing file
        // restores with its cursor/language, and an unavailable clean tab is
        // parked instead of silently dropped.
        let upgrade_profile = scratch.path("upgrade-profile");
        fs::create_dir_all(&upgrade_profile).unwrap();
        let upgraded_path = scratch.write("docs/upgraded.txt", b"old saved file\n");
        let missing_path = docs.join("gone.txt");
        let legacy = legacy_session_bytes(
            &[
                LegacyTab {
                    path: Some(upgraded_path.clone()),
                    title: "upgraded.txt",
                    cursor: 4,
                    language: Some("JSON"),
                    draft: None,
                    original: None,
                },
                LegacyTab {
                    path: Some(missing_path.clone()),
                    title: "gone.txt",
                    cursor: 0,
                    language: None,
                    draft: None,
                    original: None,
                },
                LegacyTab {
                    path: None,
                    title: "Untitled 1",
                    cursor: 3,
                    language: None,
                    draft: Some("legacy unsaved text"),
                    original: None,
                },
            ],
            2,
        );
        fs::write(upgrade_profile.join("session.v0"), &legacy).unwrap();

        let (upgrade_window, upgrade_shell) = live_shell(&upgrade_profile);
        assert!(
            upgrade_shell
                .session_messages()
                .iter()
                .any(|message| message.contains("Upgraded")),
            "upgrade notice is visible: {:?}",
            upgrade_shell.session_messages()
        );
        assert_eq!(
            fs::read(upgrade_profile.join("session.v0")).unwrap(),
            legacy,
            "the old session file is kept untouched"
        );
        let upgraded = tab_with_path(&upgrade_shell, &upgraded_path)
            .expect("clean existing file restored from the upgraded session");
        assert_eq!(upgraded.engine().text(), "old saved file\n");
        assert_eq!(upgraded.engine().language(), Some(Language::Json));
        assert_eq!(upgraded.cursor_byte(), 4);
        assert!(!upgraded.is_dirty());

        let legacy_recovered =
            tab_with_text(&upgrade_shell, "legacy unsaved text").expect("legacy draft imported");
        assert!(legacy_recovered.is_dirty());
        assert_eq!(legacy_recovered.path(), None);
        assert_eq!(upgrade_shell.current().unwrap().id(), legacy_recovered.id());

        let upgrade_runtime = upgrade_shell.session().unwrap();
        let parked = upgrade_runtime.parked_tabs();
        assert_eq!(parked.len(), 1);
        assert_eq!(parked[0].tab.path.as_deref(), Some(missing_path.as_path()));
        assert!(
            upgrade_shell
                .session_messages()
                .iter()
                .any(|message| message.contains("gone.txt")),
            "unavailable clean tab is reported"
        );
        upgrade_runtime.flush(upgrade_shell.tabs()).unwrap();
        let loaded = StateStore::open(&upgrade_profile).unwrap().load();
        assert_eq!(loaded.source, LoadSource::Current);
        assert_eq!(loaded.state.tabs.len(), 2);
        assert_eq!(loaded.state.parked.len(), 1);
        assert_eq!(
            loaded.state.parked[0].tab.path.as_deref(),
            Some(missing_path.as_path())
        );
        upgrade_window.destroy();
        drop(upgrade_shell);
    });
}

// ---------------------------------------------------------------------------
// v0.1 session fixture encoder for the live upgrade test
// ---------------------------------------------------------------------------

struct LegacyTab<'a> {
    path: Option<PathBuf>,
    title: &'a str,
    cursor: u64,
    language: Option<&'a str>,
    draft: Option<&'a str>,
    original: Option<&'a [u8]>,
}

fn legacy_bytes(buf: &mut Vec<u8>, data: &[u8]) {
    buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
    buf.extend_from_slice(data);
}

fn legacy_opt(buf: &mut Vec<u8>, data: Option<&[u8]>) {
    match data {
        Some(data) => {
            buf.push(1);
            legacy_bytes(buf, data);
        }
        None => buf.push(0),
    }
}

fn legacy_session_bytes(tabs: &[LegacyTab<'_>], active: u64) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = b"RustPadSessionV1\n".to_vec();
    buf.extend_from_slice(&(tabs.len() as u32).to_le_bytes());
    for tab in tabs {
        legacy_opt(
            &mut buf,
            tab.path.as_ref().map(|path| path.as_os_str().as_bytes()),
        );
        legacy_bytes(&mut buf, tab.title.as_bytes());
        buf.extend_from_slice(&tab.cursor.to_le_bytes());
        legacy_opt(&mut buf, tab.language.map(str::as_bytes));
        legacy_opt(&mut buf, tab.draft.map(str::as_bytes));
        legacy_opt(&mut buf, tab.original);
    }
    buf.extend_from_slice(&active.to_le_bytes());
    buf
}

// ---------------------------------------------------------------------------
// T066: Windows-1254 byte round trip and unrepresentable-input safety
// ---------------------------------------------------------------------------

#[test]
fn t066_live_encoding_roundtrip() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("encoding");
        let profile = scratch.path("profile");
        let (window, shell) = live_shell(&profile);

        let turkish = "Türkçe İstanbul\nğüşıöç\n";
        let path = scratch.write("türkçe.txt", turkish.as_bytes());
        let tab = shell.open_path(&path).unwrap();
        assert_eq!(tab.engine().text(), turkish);
        assert!(!tab.is_dirty());

        // Explicit conversion to Windows-1254 changes the save encoding and
        // marks the format dirty; saving writes the exact Turkish bytes.
        window
            .activate_action("win.convert-encoding", Some(&"windows-1254".to_variant()))
            .unwrap();
        pump();
        assert!(tab.is_dirty());
        assert_eq!(
            tab.document_encoding().save_encoding(),
            TextEncoding::Windows1254
        );
        assert_eq!(tab.encoding_status().encoding, TextEncoding::Windows1254);
        shell.save_current();
        let expected_cp1254 = TextEncoding::Windows1254.encode_checked(turkish).unwrap();
        assert_eq!(fs::read(&path).unwrap(), expected_cp1254);
        assert!(!tab.is_dirty());
        assert_eq!(
            tab.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );

        // Reopen explicitly with Windows-1254: exact text, exact bytes, clean.
        window
            .activate_action(
                "win.reopen-with-encoding",
                Some(&"windows-1254".to_variant()),
            )
            .unwrap();
        pump();
        assert_eq!(tab.engine().text(), turkish);
        assert_eq!(
            tab.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );
        assert_eq!(tab.encoding_status().encoding, TextEncoding::Windows1254);
        assert!(!tab.is_dirty());
        assert_eq!(fs::read(&path).unwrap(), expected_cp1254);

        // A representable edit keeps the Windows-1254 file byte-for-byte
        // equivalent to an explicit codec encode.
        append_text(&tab, "yeni satır: ışık\n");
        let updated = format!("{turkish}yeni satır: ışık\n");
        assert_eq!(tab.engine().text(), updated);
        shell.save_current();
        let expected_updated = TextEncoding::Windows1254.encode_checked(&updated).unwrap();
        assert_eq!(fs::read(&path).unwrap(), expected_updated);
        assert!(!tab.is_dirty());

        // An emoji cannot be represented in Windows-1254: the save reports the
        // error, writes nothing, keeps the buffer dirty and leaves undo intact.
        let saved_bytes = fs::read(&path).unwrap();
        append_text(&tab, "😀\n");
        let after_emoji = tab.engine().text();
        let revision_before = tab.engine().version();
        shell.save_current();
        assert!(
            shell
                .status_label()
                .text()
                .contains("cannot be represented"),
            "status: {}",
            shell.status_label().text()
        );
        assert!(shell.status_label().has_css_class("error"));
        assert_eq!(fs::read(&path).unwrap(), saved_bytes);
        assert_eq!(tab.engine().text(), after_emoji);
        assert_eq!(tab.engine().version(), revision_before);
        assert!(tab.is_dirty());
        window.activate_action("win.undo", None).unwrap();
        assert_eq!(tab.engine().text(), updated);
        assert!(!tab.is_dirty());
        shell.save_current();
        assert_eq!(fs::read(&path).unwrap(), saved_bytes);

        // Converting a UTF-8 buffer containing an emoji to Windows-1254 fails
        // before changing the encoding, the buffer, undo or the file.
        let emoji_path = scratch.write("emoji.txt", "Türkçe İstanbul 😀\n".as_bytes());
        let emoji_tab = shell.open_path(&emoji_path).unwrap();
        let emoji_disk = fs::read(&emoji_path).unwrap();
        append_text(&emoji_tab, "satır\n");
        let before_text = emoji_tab.engine().text();
        let before_version = emoji_tab.engine().version();
        let before_encoding = emoji_tab.document_encoding();
        window
            .activate_action("win.convert-encoding", Some(&"windows-1254".to_variant()))
            .unwrap();
        pump();
        assert!(
            shell
                .status_label()
                .text()
                .contains("cannot be represented"),
            "status: {}",
            shell.status_label().text()
        );
        assert_eq!(emoji_tab.engine().text(), before_text);
        assert_eq!(emoji_tab.engine().version(), before_version);
        assert_eq!(emoji_tab.document_encoding(), before_encoding);
        assert_eq!(fs::read(&emoji_path).unwrap(), emoji_disk);
        assert!(emoji_tab.is_dirty());
        window.activate_action("win.undo", None).unwrap();
        assert_eq!(emoji_tab.engine().text(), "Türkçe İstanbul 😀\n");
        assert!(!emoji_tab.is_dirty());

        // Supported bytes (UTF-8 BOM + CRLF + Turkish text) are preserved
        // exactly when opened and saved unchanged.
        let bom_bytes = b"\xEF\xBB\xBFsat\xC4\xB1r 1\r\nsat\xC4\xB1r 2\r\n";
        let bom_path = scratch.write("bom-crlf.txt", bom_bytes);
        let bom_tab = shell.open_path(&bom_path).unwrap();
        assert_eq!(bom_tab.engine().text(), "satır 1\r\nsatır 2\r\n");
        assert_eq!(
            bom_tab.document_encoding().save_encoding(),
            TextEncoding::Utf8Bom
        );
        shell.save_current();
        assert_eq!(fs::read(&bom_path).unwrap(), bom_bytes);

        window.destroy();
        drop(shell);
    });
}

#[test]
fn t066_live_open_and_restore_windows1254() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("open-restore-cp1254");
        let profile = scratch.path("profile");

        // Variant 1: a pre-existing Windows-1254 file without BOM. Auto UTF-8
        // detection still rejects it, while an explicit codec opens it cleanly.
        let turkish = "Türkçe İstanbul\nğüşıöç\n";
        let cp1254 = TextEncoding::Windows1254.encode_checked(turkish).unwrap();
        let preexisting = scratch.write("preexisting-1254.txt", &cp1254);

        let (window, shell) = live_shell(&profile);
        assert!(
            shell.open_path(&preexisting).is_err(),
            "auto UTF-8 open must not silently reinterpret cp1254 bytes"
        );
        assert!(shell
            .status_label()
            .text()
            .contains(&format!("Could not open {}:", preexisting.display())));
        let tab = shell
            .open_path_with_encoding(&preexisting, Some(TextEncoding::Windows1254))
            .unwrap();
        assert_eq!(tab.engine().text(), turkish);
        assert_eq!(
            tab.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );
        assert_eq!(
            tab.document_encoding().save_encoding(),
            TextEncoding::Windows1254
        );
        assert!(!tab.is_dirty());
        shell.save_current();
        assert_eq!(fs::read(&preexisting).unwrap(), cp1254);
        assert!(!tab.is_dirty());

        // Variant 2: a UTF-8 file converted and saved as Windows-1254 by
        // RustPad itself. Quitting must leave enough state to restore it.
        let saved_text = "İstanbul ışık\n";
        let saved_path = scratch.write("saved-1254.txt", saved_text.as_bytes());
        let saved_tab = shell.open_path(&saved_path).unwrap();
        window
            .activate_action("win.convert-encoding", Some(&"windows-1254".to_variant()))
            .unwrap();
        pump();
        assert!(saved_tab.is_dirty());
        shell.save_current();
        let saved_bytes = TextEncoding::Windows1254.encode_checked(saved_text).unwrap();
        assert_eq!(fs::read(&saved_path).unwrap(), saved_bytes);
        assert!(!saved_tab.is_dirty());

        let runtime = shell.session().expect("session runtime");
        runtime.flush(shell.tabs()).unwrap();
        let saved_state = StateStore::open(&profile).unwrap().load();
        assert!(
            saved_state.state.tabs.iter().any(|tab| {
                tab.path.as_deref() == Some(preexisting.as_path())
                    && tab.encoding.as_deref() == Some("windows-1254")
            }),
            "the workspace state records the explicit encoding: {:?}",
            saved_state.state.tabs
        );
        drop(runtime);
        window.destroy();
        drop(shell);
        drop(window);

        // Fresh launch: both clean Windows-1254 tabs restore instead of being
        // parked, keep their encoding and can be edited and saved exactly.
        let (window2, shell2) = live_shell(&profile);
        let restored = tab_with_path(&shell2, &preexisting)
            .expect("pre-existing Windows-1254 file restored");
        assert_eq!(restored.engine().text(), turkish);
        assert!(!restored.is_dirty());
        assert_eq!(
            restored.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );
        assert_eq!(
            restored.document_encoding().save_encoding(),
            TextEncoding::Windows1254
        );

        let restored_saved = tab_with_path(&shell2, &saved_path)
            .expect("RustPad-saved Windows-1254 file restored");
        assert_eq!(restored_saved.engine().text(), saved_text);
        assert!(!restored_saved.is_dirty());
        assert_eq!(
            restored_saved.document_encoding().save_encoding(),
            TextEncoding::Windows1254
        );

        let runtime2 = shell2.session().expect("session runtime");
        assert!(
            runtime2.parked_tabs().is_empty(),
            "Windows-1254 tabs must not be parked: {:?}",
            runtime2.parked_tabs()
        );
        assert!(
            shell2
                .session_messages()
                .iter()
                .all(|message| !message.contains("Could not restore")),
            "restore messages: {:?}",
            shell2.session_messages()
        );

        shell2.show_tab(&restored);
        pump();
        append_text(&restored, "yeni satır\n");
        let updated = format!("{turkish}yeni satır\n");
        shell2.save_current();
        assert_eq!(
            fs::read(&preexisting).unwrap(),
            TextEncoding::Windows1254.encode_checked(&updated).unwrap()
        );
        assert!(!restored.is_dirty());

        // The explicit Open with Encoding menu entry exists with its target.
        let mut entries = Vec::new();
        collect_menu_entries(shell2.menu_model().upcast_ref(), &mut entries);
        assert!(
            entries.iter().any(|(action, target, _)| {
                action == "win.open-with-encoding"
                    && target.as_deref() == Some("windows-1254")
            }),
            "missing Open with Encoding > Windows-1254 menu entry"
        );
        let open_action = shell2.actions().lookup_action("open-with-encoding");
        assert!(open_action.is_some());

        window2.destroy();
        drop(shell2);
    });
}

// ---------------------------------------------------------------------------
// T066: split views, read-only guards, watchers, Save As recheck, log follow
// ---------------------------------------------------------------------------

#[test]
fn t066_live_split_readonly_and_watchers() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("split-readonly-watchers");
        let profile = scratch.path("profile");
        let (window, shell) = live_shell(&profile);

        let mut content = String::new();
        for i in 0..120 {
            content.push_str(&format!("line {i:03} needle ğüşıöç\n"));
        }
        let doc_path = scratch.write("doc.txt", content.as_bytes());
        let doc = shell.open_path(&doc_path).unwrap();
        window
            .activate_action("win.split-horizontal", None)
            .unwrap();
        pump();
        assert!(doc.is_split());
        let workspace = doc.split_workspace().expect("split workspace");
        assert_eq!(workspace.panes().len(), 2);
        let primary = doc.primary_pane().unwrap();
        let secondary = doc.secondary_pane().unwrap();
        assert_eq!(
            primary.buffer().as_ptr(),
            doc.engine().buffer().as_ptr(),
            "both split panes share the document buffer"
        );
        assert_eq!(
            secondary.buffer().as_ptr(),
            doc.engine().buffer().as_ptr(),
            "both split panes share one undo history"
        );

        // Independent cursors and selections.
        primary.select(0..0).unwrap();
        secondary.select(8..8).unwrap();
        assert_eq!(primary.caret(), Some(0));
        assert_eq!(secondary.caret(), Some(8));
        doc.focus_secondary();
        pump();
        assert_eq!(secondary.caret(), Some(8));
        assert_eq!(primary.caret(), Some(0));

        // Independent scrolling adjustments.
        let adj1 = primary.scrolled_window().vadjustment();
        let adj2 = secondary.scrolled_window().vadjustment();
        assert_ne!(adj1.as_ptr(), adj2.as_ptr());
        wait_until("split layout with scroll ranges", || {
            adj1.upper() - adj1.page_size() > adj1.lower() + 20.0
                && adj2.upper() - adj2.page_size() > adj2.lower() + 20.0
        });
        let max1 = (adj1.upper() - adj1.page_size()).max(adj1.lower());
        let max2 = (adj2.upper() - adj2.page_size()).max(adj2.lower());
        let value1 = adj1.lower() + (max1 - adj1.lower()) * 0.25;
        let value2 = adj2.lower() + (max2 - adj2.lower()) * 0.75;
        adj1.set_value(value1);
        adj2.set_value(value2);
        pump();
        assert!((adj1.value() - value1).abs() < 1.0, "primary scroll");
        assert!((adj2.value() - value2).abs() < 1.0, "secondary scroll");
        assert!((adj1.value() - adj2.value()).abs() > 1.0);

        // One shared edit and one shared undo history; one journal record.
        let original = doc.engine().text();
        let shared_edit = Edit {
            range: 0..0,
            replacement: "shared ".into(),
        };
        secondary
            .replace(doc.engine().version(), &shared_edit)
            .unwrap();
        let edited = format!("shared {original}");
        assert_eq!(doc.engine().text(), edited);
        assert_eq!(primary.text(), edited);
        assert_eq!(secondary.text(), edited);
        assert!(doc.is_dirty());
        let expected_draft = draft_id_for(doc.key());
        let runtime = shell.session().expect("session runtime");
        wait_until("shared journal snapshot", || {
            runtime
                .journal()
                .recover()
                .ok()
                .and_then(|recovery| recovery.draft(expected_draft).cloned())
                .is_some_and(|draft| draft.snapshot.text == edited)
        });
        let recovery = runtime.journal().recover().unwrap();
        assert_eq!(
            recovery
                .drafts
                .iter()
                .filter(|draft| draft.snapshot.text == edited)
                .count(),
            1,
            "a split document has one journal record, not one per pane"
        );
        window.activate_action("win.undo", None).unwrap();
        assert_eq!(doc.engine().text(), original);
        assert_eq!(primary.text(), original);
        assert_eq!(secondary.text(), original);
        assert!(!doc.is_dirty());

        // Read-only on a split document disables both views and every mutating
        // path: Paste, Replace All, Save and encoding conversion.
        shell.show_tab(&doc);
        pump();
        window
            .activate_action("win.toggle-read-only", None)
            .unwrap();
        pump();
        assert!(doc.is_read_only());
        assert!(!doc.engine().view().is_editable());
        assert!(!primary.view().is_editable());
        assert!(!secondary.view().is_editable());

        primary.view().clipboard().set_text("PASTE");
        window.activate_action("win.paste", None).unwrap();
        pump();
        assert_eq!(doc.engine().text(), original);
        assert!(
            shell.status_label().text().contains("read-only"),
            "status: {}",
            shell.status_label().text()
        );

        let search = shell.search().expect("search wiring");
        assert!(press(&shell, "<Control>h"));
        pump();
        let dialog = search.dialog().clone();
        dialog.query_entry().set_text("needle");
        dialog.replace_entry().set_text("pin");
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        pump();
        assert_eq!(doc.engine().text(), original);
        assert!(
            dialog.status_label().text().contains("read-only"),
            "dialog status: {}",
            dialog.status_label().text()
        );
        dialog.close_button().emit_clicked();
        pump();

        shell.save_current();
        assert_eq!(fs::read(&doc_path).unwrap(), content.as_bytes());
        assert!(shell.status_label().text().contains("read-only"));

        let encoding_before = doc.document_encoding();
        window
            .activate_action("win.convert-encoding", Some(&"windows-1254".to_variant()))
            .unwrap();
        pump();
        assert_eq!(doc.document_encoding(), encoding_before);
        assert!(shell.status_label().text().contains("read-only"));

        window
            .activate_action("win.toggle-read-only", None)
            .unwrap();
        pump();
        assert!(!doc.is_read_only());
        assert!(doc.engine().view().is_editable());
        assert!(primary.view().is_editable());
        assert!(secondary.view().is_editable());

        // A clean external change reloads both split panes from the one watcher.
        let external = content.replacen("line 000 needle ğüşıöç", "external needle", 1);
        fs::write(&doc_path, external.as_bytes()).unwrap();
        let modes = shell.file_modes().unwrap();
        modes.poll_watchers(&shell);
        assert_eq!(doc.engine().text(), external);
        assert_eq!(primary.text(), external);
        assert_eq!(secondary.text(), external);
        assert!(!doc.is_dirty());
        assert_eq!(fs::read(&doc_path).unwrap(), external.as_bytes());

        // Self-saves are not external events; real external updates are.
        let watch_path = scratch.write("watch.txt", b"base\n");
        let watch = shell.open_path(&watch_path).unwrap();
        assert_eq!(shell.current().unwrap().id(), watch.id());
        append_text(&watch, "local\n");
        assert!(watch.is_dirty());
        shell.save_current();
        assert_eq!(fs::read(&watch_path).unwrap(), b"base\nlocal\n");
        assert!(!watch.is_dirty());
        assert!(
            watch.watcher().unwrap().poll().is_none(),
            "own save must not look like an external edit"
        );
        modes.poll_watchers(&shell);
        assert!(shell.conflict_manager().pending_conflicts().is_empty());
        assert_eq!(watch.engine().text(), "base\nlocal\n");

        fs::write(&watch_path, b"external clean\n").unwrap();
        modes.poll_watchers(&shell);
        assert_eq!(watch.engine().text(), "external clean\n");
        assert!(!watch.is_dirty());

        append_text(&watch, "local dirty\n");
        let local_dirty = "external clean\nlocal dirty\n";
        assert_eq!(watch.engine().text(), local_dirty);
        fs::write(&watch_path, b"external while dirty\n").unwrap();
        modes.poll_watchers(&shell);
        assert_eq!(shell.conflict_manager().pending_conflicts().len(), 1);
        assert!(modes.has_prompt(watch.id()));
        assert_eq!(watch.engine().text(), local_dirty);
        assert_eq!(fs::read(&watch_path).unwrap(), b"external while dirty\n");
        shell.save_current();
        assert_eq!(fs::read(&watch_path).unwrap(), b"external while dirty\n");
        assert!(shell.status_label().text().contains("changed on disk"));
        modes.resolve_conflict(watch.id(), ConflictChoice::KeepLocal);
        assert!(shell.conflict_manager().pending_conflicts().is_empty());
        assert!(!modes.has_prompt(watch.id()));
        assert_eq!(watch.engine().text(), local_dirty);

        // A Save As expectation captured before an external write blocks the
        // write (the GUI chooser observes the target while it is open; see
        // t066_live_save_as_rechecks_target_during_conflict for the real shell
        // path with a pending conflict).
        let save_as_target = scratch.path("save-as-appeared.txt");
        let save_tab = shell.new_tab();
        append_text(&save_tab, "our save as content\n");
        let store = shell.store();
        let expectation = WriteExpectation::capture(store.as_ref(), &save_as_target).unwrap();
        assert_eq!(expectation, WriteExpectation::Absent);
        fs::write(&save_as_target, b"appeared externally\n").unwrap();
        assert!(!shell.save_tab_with_expectation(
            &save_tab,
            Some(&save_as_target),
            Some(expectation)
        ));
        assert_eq!(fs::read(&save_as_target).unwrap(), b"appeared externally\n");
        assert!(shell.conflict_manager().pending(save_tab.id()).is_some());
        assert!(shell.status_label().text().contains("changed on disk"));

        // A read-only file on disk opens read-only and refuses paste and save.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked_path = scratch.write("locked.txt", b"locked\n");
            fs::set_permissions(&locked_path, fs::Permissions::from_mode(0o444)).unwrap();
            let locked = shell.open_path(&locked_path).unwrap();
            assert!(locked.is_read_only());
            assert!(!locked.engine().view().is_editable());
            let locked_bytes = fs::read(&locked_path).unwrap();
            locked.engine().view().clipboard().set_text("blocked paste");
            window.activate_action("win.paste", None).unwrap();
            pump();
            assert_eq!(locked.engine().text(), "locked\n");
            shell.save_current();
            assert_eq!(fs::read(&locked_path).unwrap(), locked_bytes);
            assert!(shell.status_label().text().contains("read-only"));
            fs::set_permissions(&locked_path, fs::Permissions::from_mode(0o644)).unwrap();
        }

        // Following a tab with unsaved edits is refused: the edits, their
        // undo history and the dirty state survive, and the file is unchanged.
        let notes_path = scratch.write("notes.txt", b"keep\n");
        let notes_tab = shell.open_path(&notes_path).unwrap();
        append_text(&notes_tab, "UNSAVED");
        pump();
        assert!(notes_tab.is_dirty());
        assert!(notes_tab.display_title().starts_with('*'));
        window.activate_action("win.follow-log", None).unwrap();
        pump();
        assert!(!notes_tab.is_following());
        assert!(notes_tab.follow_mode().is_none());
        assert_eq!(notes_tab.engine().text(), "keep\nUNSAVED");
        assert!(notes_tab.is_dirty());
        assert!(notes_tab.display_title().starts_with('*'));
        assert!(notes_tab.engine().buffer().can_undo());
        assert!(!notes_tab.is_read_only());
        assert!(notes_tab.engine().view().is_editable());
        assert!(shell.status_label().text().contains("unsaved changes"));
        assert_eq!(fs::read(&notes_path).unwrap(), b"keep\n");
        // The aliases and the toggle share the same guard.
        for action in ["win.follow", "win.toggle-follow", "win.start-follow"] {
            window.activate_action(action, None).unwrap();
            pump();
            assert!(!notes_tab.is_following(), "{action} followed a dirty tab");
            assert_eq!(notes_tab.engine().text(), "keep\nUNSAVED");
            assert!(notes_tab.is_dirty());
        }

        // Log following stays read-only, holds incomplete UTF-8, freezes on
        // pause, resets on rotation, bounds retention and stops cleanly.
        let log_path = scratch.write("app.log", b"one\n");
        let log_tab = shell.open_path(&log_path).unwrap();
        window.activate_action("win.follow-log", None).unwrap();
        pump();
        assert!(log_tab.is_following());
        assert!(log_tab.is_read_only());
        assert!(!log_tab.engine().view().is_editable());

        // File > Read-Only Mode cannot switch off the live view's guard.
        window.activate_action("win.toggle-read-only", None).unwrap();
        pump();
        assert!(log_tab.is_following());
        assert!(log_tab.is_read_only());
        assert!(!log_tab.engine().view().is_editable());
        assert!(shell.status_label().text().contains("stop following first"));
        window.activate_action("win.read-only", None).unwrap();
        pump();
        assert!(log_tab.is_read_only());
        assert!(!log_tab.engine().view().is_editable());
        assert!(log_tab.toggle_read_only().is_err());
        log_tab.set_read_only(false);
        assert!(log_tab.is_read_only());
        assert!(!log_tab.engine().view().is_editable());

        let mut log_file = OpenOptions::new().append(true).open(&log_path).unwrap();
        log_file.write_all(b"two \xC4").unwrap();
        log_file.sync_all().unwrap();
        drop(log_file);
        wait_until("follow partial UTF-8", || {
            log_tab.engine().text().contains("two")
        });
        assert!(!log_tab.engine().text().contains('\u{FFFD}'));

        let mut log_file = OpenOptions::new().append(true).open(&log_path).unwrap();
        log_file.write_all(b"\xB0\n").unwrap();
        log_file.sync_all().unwrap();
        drop(log_file);
        wait_until("follow completed UTF-8", || {
            log_tab.engine().text().contains('İ')
        });
        assert_eq!(
            log_tab
                .engine()
                .text()
                .lines()
                .filter(|line| *line == "two İ")
                .count(),
            1
        );

        window.activate_action("win.follow-pause", None).unwrap();
        pump();
        let mode = log_tab.follow_mode().expect("follow mode active");
        assert!(mode.is_paused());
        let mut log_file = OpenOptions::new().append(true).open(&log_path).unwrap();
        log_file.write_all(b"held while paused\n").unwrap();
        log_file.sync_all().unwrap();
        drop(log_file);
        wait_until("follow retained while paused", || {
            mode.retained_text().contains("held while paused")
        });
        assert!(!log_tab.engine().text().contains("held while paused"));
        window.activate_action("win.follow-resume", None).unwrap();
        wait_until("follow resumed display", || {
            log_tab.engine().text().contains("held while paused")
        });

        fs::rename(&log_path, scratch.path("app.log.1")).unwrap();
        fs::write(&log_path, b"rotated\n").unwrap();
        wait_until("follow rotation reset", || {
            log_tab.engine().text() == "rotated\n"
        });
        assert!(log_tab.is_read_only());

        let mut big = String::from("rotated\n");
        for i in 0..5_200 {
            big.push_str(&format!("line {i:04}\n"));
        }
        fs::write(&log_path, big.as_bytes()).unwrap();
        wait_until("bounded follow update", || {
            log_tab.engine().text().contains("line 5199")
        });
        let retained = mode.retained_text();
        assert!(
            retained.lines().count() <= rustpad_editor::follow::DEFAULT_MAX_LINES,
            "retained lines are bounded"
        );
        assert!(
            retained.len() <= rustpad_editor::follow::DEFAULT_MAX_BYTES,
            "retained bytes are bounded"
        );
        assert!(!log_tab.engine().text().contains('\u{FFFD}'));

        window.activate_action("win.follow-stop", None).unwrap();
        pump();
        assert!(!log_tab.is_following());
        assert!(!log_tab.is_read_only());
        assert!(log_tab.engine().view().is_editable());
        let after_stop = log_tab.engine().text();
        let mut log_file = OpenOptions::new().append(true).open(&log_path).unwrap();
        log_file.write_all(b"after stop\n").unwrap();
        log_file.sync_all().unwrap();
        drop(log_file);
        let deadline = Instant::now() + Duration::from_millis(350);
        while Instant::now() < deadline {
            pump();
        }
        assert_eq!(log_tab.engine().text(), after_stop);
        assert!(!log_tab.engine().text().contains("after stop"));

        window.destroy();
        drop(shell);
    });
}

// ---------------------------------------------------------------------------
// T066: a stopped log snapshot never overwrites its source on Save
// ---------------------------------------------------------------------------

// Included (not a module) so the test keeps its exact harness name,
// `t066_live_stopped_log_does_not_overwrite_source`, and reuses the helpers
// and `gtk_thread` runner above.
include!("follow_save.rs");

// ---------------------------------------------------------------------------
// T066: real menu entries for session, encoding, view and file modes
// ---------------------------------------------------------------------------

fn collect_menu_entries(
    model: &gtk::gio::MenuModel,
    out: &mut Vec<(String, Option<String>, String)>,
) {
    for index in 0..model.n_items() {
        let action = model
            .item_attribute_value(index, "action", None)
            .and_then(|value| value.str().map(str::to_owned));
        let target = model
            .item_attribute_value(index, "target", None)
            .and_then(|value| value.str().map(str::to_owned));
        let label = model
            .item_attribute_value(index, "label", None)
            .and_then(|value| value.str().map(str::to_owned))
            .unwrap_or_default();
        if let Some(action) = action {
            out.push((action, target, label));
        }
        for link in ["submenu", "section"] {
            if let Some(child) = model.item_link(index, link) {
                collect_menu_entries(&child, out);
            }
        }
    }
}

#[test]
fn t066_live_session_menu_actions() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("menu-actions");
        let profile = scratch.path("profile");
        let (window, shell) = live_shell(&profile);

        let mut entries = Vec::new();
        collect_menu_entries(shell.menu_model().upcast_ref(), &mut entries);
        let has = |action: &str, target: Option<&str>| {
            entries.iter().any(|(item_action, item_target, _)| {
                item_action == action && item_target.as_deref() == target
            })
        };

        // Every encoding, BOM and EOL menu entry uses its real string target.
        for entry in rustpad_app::encoding::menu_entries() {
            let action = format!("win.{}", entry.action);
            assert!(
                has(&action, Some(entry.target.as_str())),
                "missing menu entry {action}::{} ({})",
                entry.target,
                entry.label
            );
        }
        for action in [
            "win.split-horizontal",
            "win.split-vertical",
            "win.close-split",
            "win.close-pane",
            "win.toggle-read-only",
            "win.follow-log",
            "win.follow-pause",
            "win.follow-resume",
            "win.follow-stop",
        ] {
            assert!(has(action, None), "missing menu entry {action}");
        }

        // Dispatch an encoding command from the real GTK menu target.
        let text = "Türkçe İstanbul\nğüşıöç\n";
        let path = scratch.write("menu-turkce.txt", text.as_bytes());
        let tab = shell.open_path(&path).unwrap();
        let convert = entries
            .iter()
            .find(|(action, target, _)| {
                action == "win.convert-encoding" && target.as_deref() == Some("windows-1254")
            })
            .cloned()
            .expect("Save with Encoding > Windows-1254 menu entry");
        let convert_variant = convert.1.unwrap().to_variant();
        window
            .activate_action(&convert.0, Some(&convert_variant))
            .unwrap();
        pump();
        assert_eq!(
            tab.document_encoding().save_encoding(),
            TextEncoding::Windows1254
        );
        shell.save_current();
        assert_eq!(
            fs::read(&path).unwrap(),
            TextEncoding::Windows1254.encode_checked(text).unwrap()
        );

        // BOM and line-ending commands are real menu targets too.
        let bom = entries
            .iter()
            .find(|(action, target, _)| action == "win.set-bom" && target.as_deref() == Some("on"))
            .cloned()
            .expect("Byte Order Mark > With BOM menu entry");
        assert_eq!(bom.0, "win.set-bom");

        // Dispatch split and read-only commands from real menu entries.
        let split = entries
            .iter()
            .find(|(action, target, _)| action == "win.split-horizontal" && target.is_none())
            .cloned()
            .expect("View > Split > Split Horizontally menu entry");
        window.activate_action(&split.0, None).unwrap();
        pump();
        assert!(tab.is_split());
        assert_eq!(tab.split_workspace().unwrap().panes().len(), 2);

        let read_only = entries
            .iter()
            .find(|(action, target, _)| action == "win.toggle-read-only" && target.is_none())
            .cloned()
            .expect("File > Read-Only Mode menu entry");
        window.activate_action(&read_only.0, None).unwrap();
        pump();
        assert!(tab.is_read_only());
        window.activate_action(&read_only.0, None).unwrap();
        pump();
        assert!(!tab.is_read_only());

        // Log-follow menu entries dispatch against a real file.
        let log_path = scratch.write("menu.log", b"one\n");
        let log_tab = shell.open_path(&log_path).unwrap();
        let follow = entries
            .iter()
            .find(|(action, target, _)| action == "win.follow-log" && target.is_none())
            .cloned()
            .expect("Tools > Follow Log > Follow Log menu entry");
        window.activate_action(&follow.0, None).unwrap();
        pump();
        assert!(log_tab.is_following());
        let stop = entries
            .iter()
            .find(|(action, target, _)| action == "win.follow-stop" && target.is_none())
            .cloned()
            .expect("Tools > Follow Log > Stop Following menu entry");
        window.activate_action(&stop.0, None).unwrap();
        pump();
        assert!(!log_tab.is_following());

        window.destroy();
        drop(shell);
    });
}

// ---------------------------------------------------------------------------
// T066: profile lease across competing processes and after SIGKILL
// ---------------------------------------------------------------------------

const LEASE_ROOT_ENV: &str = "RUSTPAD_T066_LEASE_ROOT";
const LEASE_HOLD_ENV: &str = "RUSTPAD_T066_LEASE_HOLD_MS";
const LEASE_START_ENV: &str = "RUSTPAD_T066_LEASE_START";
const LEASE_CHILD_TEST: &str = "t066_child_profile_lease_holder";
const LEASE_WIN: &str = "T066-LEASE-WIN";
const LEASE_LOST: &str = "T066-LEASE-LOST";

#[test]
fn t066_child_profile_lease_holder() {
    let Ok(root) = std::env::var(LEASE_ROOT_ENV) else {
        return;
    };
    if let Ok(start) = std::env::var(LEASE_START_ENV) {
        let start = PathBuf::from(start);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !start.exists() {
            assert!(Instant::now() < deadline, "lease start gate did not open");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let root = PathBuf::from(root);
    match rustpad_app::session::acquire_lock(&root) {
        Ok(Some(lease)) => {
            {
                let mut out = std::io::stdout().lock();
                writeln!(out, "{LEASE_WIN} {}", std::process::id()).unwrap();
                writeln!(out).unwrap();
                out.flush().unwrap();
            }
            let hold_ms = std::env::var(LEASE_HOLD_ENV)
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(30_000);
            let deadline = Instant::now() + Duration::from_millis(hold_ms);
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(lease);
        }
        Ok(None) => {
            let mut out = std::io::stdout().lock();
            writeln!(out, "{LEASE_LOST}").unwrap();
            writeln!(out).unwrap();
            out.flush().unwrap();
        }
        Err(error) => panic!("profile lease failed: {error}"),
    }
}

struct LeaseChild {
    child: std::process::Child,
    stdout: BufReader<std::process::ChildStdout>,
}

enum LeaseMarker {
    Won(u32),
    Lost,
}

fn spawn_lease_child(root: &Path, hold_ms: u64, start: Option<&Path>) -> LeaseChild {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([LEASE_CHILD_TEST, "--exact", "--nocapture", "--test-threads=1"])
        .env(LEASE_ROOT_ENV, root)
        .env(LEASE_HOLD_ENV, hold_ms.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(start) = start {
        command.env(LEASE_START_ENV, start);
    }
    let mut child = command.spawn().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    LeaseChild { child, stdout }
}

fn read_lease_marker(child: &mut LeaseChild) -> LeaseMarker {
    loop {
        let mut line = String::new();
        let read = child.stdout.read_line(&mut line).unwrap();
        assert!(read > 0, "lease child exited without a marker");
        if let Some(index) = line.find(LEASE_WIN) {
            let rest = &line[index + LEASE_WIN.len()..];
            let pid = rest
                .split_whitespace()
                .next()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            return LeaseMarker::Won(pid);
        }
        if line.contains(LEASE_LOST) {
            return LeaseMarker::Lost;
        }
    }
}

#[test]
fn t066_profile_lease_competing_processes() {
    let scratch = Scratch::new("lease-processes");
    let root = scratch.path("profile");
    let start = scratch.path("lease-start");
    let competitors = 8usize;
    let mut children: Vec<LeaseChild> = (0..competitors)
        .map(|_| spawn_lease_child(&root, 30_000, Some(&start)))
        .collect();
    fs::write(&start, b"go\n").unwrap();

    let mut winners: Vec<(usize, u32)> = Vec::new();
    for (index, child) in children.iter_mut().enumerate() {
        match read_lease_marker(child) {
            LeaseMarker::Won(pid) => winners.push((index, pid)),
            LeaseMarker::Lost => {}
        }
    }
    assert_eq!(
        winners.len(),
        1,
        "exactly one simultaneous process must win the profile lease"
    );
    let (winner_index, winner_pid) = winners[0];
    let lock_path = root.join("profile.lock");
    assert!(lock_path.is_file(), "the stable lock file exists");
    assert_eq!(
        fs::read_to_string(&lock_path).unwrap().trim(),
        winner_pid.to_string(),
        "the holder records its PID in the stable lock file"
    );
    assert!(
        rustpad_app::session::acquire_lock(&root).unwrap().is_none(),
        "a second writer is refused while the winner is alive"
    );

    for (index, child) in children.iter_mut().enumerate() {
        if index == winner_index {
            continue;
        }
        let status = child.child.wait().unwrap();
        assert!(status.success(), "losing competitor exits cleanly");
    }

    let winner = &mut children[winner_index];
    assert!(
        winner.child.try_wait().unwrap().is_none(),
        "the winner keeps running until killed"
    );
    winner.child.kill().unwrap();
    let status = winner.child.wait().unwrap();
    assert!(!status.success(), "the holder was killed");
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(9));
    }
    assert!(
        lock_path.is_file(),
        "killing the holder leaves the stable lock file in place"
    );

    // A fresh process recovers the lease after the holder is killed.
    let mut recovered = spawn_lease_child(&root, 0, None);
    match read_lease_marker(&mut recovered) {
        LeaseMarker::Won(_) => {}
        LeaseMarker::Lost => panic!("recovery process did not acquire the released lease"),
    }
    assert!(
        recovered.child.wait().unwrap().success(),
        "recovery child exits after releasing the lease"
    );
    assert!(lock_path.is_file(), "the lock file is still never unlinked");

    let lease = rustpad_app::session::acquire_lock(&root)
        .unwrap()
        .expect("lease is available after the recovery child exits");
    drop(lease);
    assert!(
        lock_path.is_file(),
        "dropping the lease never unlinks the stable lock file"
    );
}

mod file_conflicts;
