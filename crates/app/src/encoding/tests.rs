use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rustpad_contracts::Edit;
use rustpad_editor::{EditorEngine, MemoryEngine};
use rustpad_storage::files::LocalFiles;

use super::*;

const TURKISH_FIXTURE: &str = include_str!("../../../../fixtures/core/turkish_01.txt");

/// A real file in a private temporary directory, removed on drop.
struct TempFile {
    dir: PathBuf,
    path: PathBuf,
}

impl TempFile {
    fn new(name: &str, bytes: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t059-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        Self { dir, path }
    }

    fn bytes(&self) -> Vec<u8> {
        fs::read(&self.path).unwrap()
    }

    fn source(&self) -> Option<PathBuf> {
        Some(self.path.clone())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Open a file the way the app does: detect, decode, load into the engine.
fn open(file: &TempFile) -> (DocumentEncoding, MemoryEngine) {
    let (state, text) = DocumentEncoding::open(&file.bytes()).unwrap();
    let engine = MemoryEngine::new();
    engine.load(&text);
    (state, engine)
}

fn target<'a>(engine: &'a MemoryEngine, disk: &'a dyn DiskSource, text_dirty: bool) -> Target<'a> {
    Target {
        engine,
        disk,
        text_dirty,
        read_only: false,
    }
}

fn type_text(engine: &MemoryEngine, at: usize, text: &str) {
    engine
        .replace(
            engine.version(),
            &Edit {
                range: at..at,
                replacement: text.to_owned(),
            },
        )
        .unwrap();
}

/// Save through the module: encode, write, mark saved.
fn save(state: &mut DocumentEncoding, engine: &MemoryEngine, file: &TempFile) {
    let bytes = state.encode_for_save(&engine.text()).unwrap();
    fs::write(&file.path, bytes).unwrap();
    state.mark_saved();
}

#[test]
fn t059_turkish_document_converts_to_windows_1254_and_back() {
    let original = TURKISH_FIXTURE.as_bytes().to_vec();
    let file = TempFile::new("turkish.txt", &original);
    let disk = file.source();
    let (mut state, engine) = open(&file);
    assert_eq!(state.decoded_as(), Encoding::Utf8);
    assert_eq!(state.status(&engine.text()).to_string(), "UTF-8 | LF");

    // Unchanged open + save keeps exact bytes.
    save(&mut state, &engine, &file);
    assert_eq!(file.bytes(), original);

    // Convert for save: text and undo history untouched, save encoding set.
    let version = engine.version();
    let applied = state
        .run(
            EncodingCommand::ConvertForSave(Encoding::Windows1254),
            &target(&engine, &disk, false),
            |_| panic!("conversion of representable text needs no confirmation"),
        )
        .unwrap();
    assert_eq!(
        applied,
        Applied::ConvertedForSave {
            from: Encoding::Utf8,
            to: Encoding::Windows1254
        }
    );
    assert_eq!(engine.version(), version);
    assert_eq!(engine.text(), TURKISH_FIXTURE);
    assert_eq!(engine.undo_depth(), 0);
    assert!(state.format_dirty());
    let status = state.status(&engine.text());
    assert_eq!(status.converting_from, Some(Encoding::Utf8));
    assert!(status.to_string().contains("Windows-1254"), "{status}");
    assert!(status.to_string().contains("on save"), "{status}");
    // The file itself is not written by the conversion.
    assert_eq!(file.bytes(), original);

    save(&mut state, &engine, &file);
    assert!(!state.format_dirty());
    let cp1254 = file.bytes();
    assert_eq!(
        cp1254,
        Encoding::Windows1254.encode(TURKISH_FIXTURE).unwrap()
    );
    for byte in [0xDD, 0xFD, 0xD0, 0xDE, 0x97] {
        assert!(cp1254.contains(&byte), "missing byte {byte:#04X}");
    }
    assert_eq!(
        state.status(&engine.text()).to_string(),
        "Windows-1254 (Turkish) | LF"
    );

    // A fresh open detects UTF-8 and rejects the Windows-1254 bytes; an
    // explicit reopen with Windows-1254 decodes them exactly.
    assert!(matches!(
        DocumentEncoding::open(&cp1254),
        Err(EncodingCommandError::Codec(
            CodecError::InvalidEncoding { .. }
        ))
    ));
    let fresh = MemoryEngine::new();
    fresh.load("placeholder");
    let mut reopened = DocumentEncoding::new(Encoding::Utf8);
    let applied = reopened
        .run(
            EncodingCommand::ReopenWith(Encoding::Windows1254),
            &target(&fresh, &disk, false),
            |_| panic!("clean reopen needs no confirmation"),
        )
        .unwrap();
    assert_eq!(
        applied,
        Applied::Reopened {
            encoding: Encoding::Windows1254,
            discarded_edits: false
        }
    );
    assert_eq!(fresh.text(), TURKISH_FIXTURE);
    assert_eq!(reopened.save_encoding(), Encoding::Windows1254);
    // Saving unchanged keeps the Windows-1254 bytes exactly.
    save(&mut reopened, &fresh, &file);
    assert_eq!(file.bytes(), cp1254);

    // And back to UTF-8: byte-identical to the original file.
    reopened
        .run(
            EncodingCommand::ConvertForSave(Encoding::Utf8),
            &target(&fresh, &disk, false),
            |_| false,
        )
        .unwrap();
    save(&mut reopened, &fresh, &file);
    assert_eq!(file.bytes(), original);
    assert_eq!(fresh.text(), TURKISH_FIXTURE);
}

#[test]
fn t059_unrepresentable_characters_are_rejected_without_changes() {
    let file = TempFile::new("emoji.txt", "Türkçe İzmir\n".as_bytes());
    let disk = file.source();
    let (mut state, engine) = open(&file);
    type_text(&engine, 0, "😀 ");
    let undo_depth = engine.undo_depth();
    let version = engine.version();
    let text = engine.text();

    let error = state
        .run(
            EncodingCommand::ConvertForSave(Encoding::Windows1254),
            &target(&engine, &disk, true),
            |_| panic!("no confirmation for a rejected conversion"),
        )
        .unwrap_err();
    match &error {
        EncodingCommandError::Codec(CodecError::UnrepresentableCharacters {
            encoding: Encoding::Windows1254,
            characters,
        }) => {
            assert_eq!(characters.len(), 1);
            assert_eq!(characters[0].character, '😀');
            assert_eq!(characters[0].byte_offset, 0);
        }
        other => panic!("unexpected {other:?}"),
    }
    let message = error_status(&error);
    assert_eq!(message.kind, StatusKind::Error);
    assert!(message.text.contains("U+1F600"), "{}", message.text);
    assert_eq!(state.save_encoding(), Encoding::Utf8);
    assert!(!state.format_dirty());
    assert_eq!(engine.text(), text);
    assert_eq!(engine.version(), version);
    assert_eq!(engine.undo_depth(), undo_depth);
    assert_eq!(file.bytes(), "Türkçe İzmir\n".as_bytes());

    // Undo is intact: the typed emoji can still be undone.
    assert!(engine.undo());
    assert_eq!(engine.text(), "Türkçe İzmir\n");

    // Typing an unrepresentable character after a conversion makes the
    // save fail with no bytes, so nothing is written.
    state
        .run(
            EncodingCommand::ConvertForSave(Encoding::Windows1254),
            &target(&engine, &disk, false),
            |_| false,
        )
        .unwrap();
    type_text(&engine, 0, "€ ok ✓");
    assert!(matches!(
        state.encode_for_save(&engine.text()),
        Err(EncodingCommandError::Codec(
            CodecError::UnrepresentableCharacters { .. }
        ))
    ));
    assert_eq!(file.bytes(), "Türkçe İzmir\n".as_bytes());
    assert_eq!(state.save_encoding(), Encoding::Windows1254);
    assert!(engine.undo());
    assert!(state.encode_for_save(&engine.text()).is_ok());

    // Reopening bytes that are invalid in the chosen encoding fails too.
    let bad = TempFile::new("bad.txt", &[b'a', 0x81]);
    let bad_disk = bad.source();
    let bad_engine = MemoryEngine::new();
    bad_engine.load("keep");
    let mut bad_state = DocumentEncoding::new(Encoding::Utf8);
    assert!(matches!(
        bad_state.run(
            EncodingCommand::ReopenWith(Encoding::Windows1254),
            &target(&bad_engine, &bad_disk, false),
            |_| true,
        ),
        Err(EncodingCommandError::Codec(CodecError::InvalidEncoding {
            byte_offset: 1,
            ..
        }))
    ));
    assert_eq!(bad_engine.text(), "keep");
    assert_eq!(bad_state, DocumentEncoding::new(Encoding::Utf8));
}

#[test]
fn t059_reopen_conversion_and_cancellation_are_distinct() {
    let original = "Şehir\nİstanbul\n";
    let file = TempFile::new("distinct.txt", original.as_bytes());
    let disk = file.source();
    let (mut state, engine) = open(&file);
    type_text(&engine, 0, "unsaved ");
    let edited = engine.text();
    let version = engine.version();

    // Reopen with unsaved edits needs confirmation.
    let request = state
        .request(
            EncodingCommand::ReopenWith(Encoding::Utf8),
            &target(&engine, &disk, true),
        )
        .unwrap();
    let Request::NeedsConfirmation(confirmation) = request else {
        panic!("expected a confirmation, got {request:?}");
    };
    assert_eq!(
        confirmation.command(),
        EncodingCommand::ReopenWith(Encoding::Utf8)
    );
    assert!(confirmation.message.contains("discarded"));

    // Cancellation: buffer, undo history, state and file all unchanged.
    let before = state;
    assert_eq!(confirmation.cancel(), Applied::Cancelled);
    assert_eq!(engine.text(), edited);
    assert_eq!(engine.version(), version);
    assert_eq!(engine.undo_depth(), 1);
    assert_eq!(state, before);
    assert_eq!(file.bytes(), original.as_bytes());
    let mut asked = 0;
    assert_eq!(
        state
            .run(
                EncodingCommand::ReopenWith(Encoding::Utf8),
                &target(&engine, &disk, true),
                |_| {
                    asked += 1;
                    false
                },
            )
            .unwrap(),
        Applied::Cancelled
    );
    assert_eq!(asked, 1);
    assert_eq!(engine.text(), edited);
    assert_eq!(engine.undo_depth(), 1);

    // Conversion: text and undo kept, only the save encoding changes.
    let converted = state
        .run(
            EncodingCommand::ConvertForSave(Encoding::Utf16LeBom),
            &target(&engine, &disk, true),
            |_| panic!("conversion needs no confirmation"),
        )
        .unwrap();
    assert_eq!(
        converted,
        Applied::ConvertedForSave {
            from: Encoding::Utf8,
            to: Encoding::Utf16LeBom
        }
    );
    assert_eq!(engine.text(), edited);
    assert_eq!(engine.version(), version);
    assert_eq!(engine.undo_depth(), 1);
    assert_eq!(state.decoded_as(), Encoding::Utf8);
    assert_eq!(state.save_encoding(), Encoding::Utf16LeBom);
    assert_eq!(file.bytes(), original.as_bytes());

    // Reopen after confirmation: buffer reloaded from disk, undo history
    // reset, pending conversion dropped.
    let reopened = state
        .run(
            EncodingCommand::ReopenWith(Encoding::Utf8),
            &target(&engine, &disk, true),
            |confirmation| confirmation.accept_label == "Discard and Reopen",
        )
        .unwrap();
    assert_eq!(
        reopened,
        Applied::Reopened {
            encoding: Encoding::Utf8,
            discarded_edits: true
        }
    );
    assert_eq!(engine.text(), original);
    assert_eq!(engine.undo_depth(), 0);
    assert!(!engine.undo());
    assert_eq!(state, DocumentEncoding::new(Encoding::Utf8));
    assert!(reopened.status().text.contains("discarded"));

    // A clean document whose only change is a pending conversion still asks
    // before reopening, because the conversion is unsaved data.
    state
        .run(
            EncodingCommand::ConvertForSave(Encoding::Windows1254),
            &target(&engine, &disk, false),
            |_| false,
        )
        .unwrap();
    assert!(matches!(
        state.request(
            EncodingCommand::ReopenWith(Encoding::Utf8),
            &target(&engine, &disk, false)
        ),
        Ok(Request::NeedsConfirmation(_))
    ));
}

#[test]
fn t059_stale_requests_and_missing_files_change_nothing() {
    let file = TempFile::new("stale.txt", b"one\ntwo\n");
    let disk = file.source();
    let (mut state, engine) = open(&file);

    // Buffer edited between the confirmation prompt and acceptance.
    let Request::NeedsConfirmation(confirmation) = state
        .request(
            EncodingCommand::ReopenWith(Encoding::Iso8859_9),
            &target(&engine, &disk, true),
        )
        .unwrap()
    else {
        panic!("expected confirmation");
    };
    type_text(&engine, 0, "x");
    assert_eq!(
        state.apply(confirmation.accept(), &target(&engine, &disk, true)),
        Err(EncodingCommandError::Stale)
    );
    assert_eq!(engine.text(), "xone\ntwo\n");
    assert_eq!(engine.undo_depth(), 1);

    // File changed on disk between request and acceptance.
    let Request::NeedsConfirmation(confirmation) = state
        .request(
            EncodingCommand::ReopenWith(Encoding::Utf8),
            &target(&engine, &disk, true),
        )
        .unwrap()
    else {
        panic!("expected confirmation");
    };
    fs::write(&file.path, b"changed\n").unwrap();
    assert_eq!(
        state.apply(confirmation.accept(), &target(&engine, &disk, true)),
        Err(EncodingCommandError::Stale)
    );
    assert_eq!(engine.text(), "xone\ntwo\n");
    assert_eq!(state, DocumentEncoding::new(Encoding::Utf8));

    // Untitled documents cannot be reopened, and a vanished file is an I/O
    // error; neither touches the buffer.
    let untitled: Option<PathBuf> = None;
    assert_eq!(
        state.request(
            EncodingCommand::ReopenWith(Encoding::Utf8),
            &target(&engine, &untitled, true)
        ),
        Err(EncodingCommandError::NoFile)
    );
    let gone = Some(file.dir.join("missing.txt"));
    assert!(matches!(
        state.request(
            EncodingCommand::ReopenWith(Encoding::Utf8),
            &target(&engine, &gone, true)
        ),
        Err(EncodingCommandError::Io(_))
    ));
    assert_eq!(engine.text(), "xone\ntwo\n");

    // Untitled documents can still choose a save encoding.
    let converted = state.run(
        EncodingCommand::ConvertForSave(Encoding::Windows1254),
        &target(&engine, &untitled, true),
        |_| false,
    );
    assert!(matches!(converted, Ok(Applied::ConvertedForSave { .. })));
}

#[test]
fn t059_line_ending_commands_are_single_undoable_edits() {
    let file = TempFile::new("eol.txt", "bir\niki\r\nüç".as_bytes());
    let disk = file.source();
    let (mut state, engine) = open(&file);
    assert_eq!(state.status(&engine.text()).line_ending, LineEnding::Mixed);
    assert_eq!(state.status(&engine.text()).line_ending_text(), "Mixed");

    let applied = state
        .run(
            EncodingCommand::SetLineEnding(LineEnding::CrLf),
            &target(&engine, &disk, false),
            |_| panic!("clean buffer needs no confirmation"),
        )
        .unwrap();
    assert!(matches!(
        applied,
        Applied::LineEndingsConverted {
            to: LineEnding::CrLf,
            breaks: 2,
            ..
        }
    ));
    assert_eq!(engine.text(), "bir\r\niki\r\nüç");
    assert_eq!(engine.undo_depth(), 1);
    assert_eq!(state.status(&engine.text()).to_string(), "UTF-8 | CRLF");
    // Converting is a buffer edit, not an encoding change.
    assert!(!state.format_dirty());
    assert_eq!(file.bytes(), "bir\niki\r\nüç".as_bytes());

    // Already CRLF: nothing to do.
    assert_eq!(
        state
            .run(
                EncodingCommand::SetLineEnding(LineEnding::CrLf),
                &target(&engine, &disk, true),
                |_| panic!("unchanged needs no confirmation"),
            )
            .unwrap(),
        Applied::Unchanged
    );

    // Dirty buffer: confirmation first; cancelling keeps the CRLF text.
    let mut prompts = Vec::new();
    assert_eq!(
        state
            .run(
                EncodingCommand::SetLineEnding(LineEnding::Lf),
                &target(&engine, &disk, true),
                |confirmation| {
                    prompts.push(confirmation.title.clone());
                    false
                },
            )
            .unwrap(),
        Applied::Cancelled
    );
    assert_eq!(prompts, ["Convert line endings?"]);
    assert_eq!(engine.text(), "bir\r\niki\r\nüç");
    assert_eq!(engine.undo_depth(), 1);

    state
        .run(
            EncodingCommand::SetLineEnding(LineEnding::Lf),
            &target(&engine, &disk, true),
            |_| true,
        )
        .unwrap();
    assert_eq!(engine.text(), "bir\niki\nüç");
    assert_eq!(engine.undo_depth(), 2);
    assert!(engine.undo());
    assert_eq!(engine.text(), "bir\r\niki\r\nüç");
    assert!(engine.undo());
    assert_eq!(engine.text(), "bir\niki\r\nüç");

    // Saving after a conversion writes the converted endings exactly.
    state
        .run(
            EncodingCommand::SetLineEnding(LineEnding::CrLf),
            &target(&engine, &disk, false),
            |_| true,
        )
        .unwrap();
    save(&mut state, &engine, &file);
    assert_eq!(file.bytes(), "bir\r\niki\r\nüç".as_bytes());

    assert_eq!(
        state.request(
            EncodingCommand::SetLineEnding(LineEnding::Mixed),
            &target(&engine, &disk, false)
        ),
        Err(EncodingCommandError::InvalidLineEnding(LineEnding::Mixed))
    );
}

#[test]
fn t059_bom_selection_and_read_only_enforcement() {
    let file = TempFile::new("bom.txt", &Encoding::Utf8Bom.encode("İ\n").unwrap());
    let disk = file.source();
    let (mut state, engine) = open(&file);
    assert_eq!(state.decoded_as(), Encoding::Utf8Bom);
    assert!(state
        .status(&engine.text())
        .tooltip()
        .contains("byte order mark: yes"));

    state
        .run(
            EncodingCommand::SetBom(false),
            &target(&engine, &disk, false),
            |_| false,
        )
        .unwrap();
    assert_eq!(state.save_encoding(), Encoding::Utf8);
    save(&mut state, &engine, &file);
    assert_eq!(file.bytes(), "İ\n".as_bytes());
    assert_eq!(
        state
            .run(
                EncodingCommand::SetBom(false),
                &target(&engine, &disk, false),
                |_| false
            )
            .unwrap(),
        Applied::Unchanged
    );
    state
        .run(
            EncodingCommand::SetBom(true),
            &target(&engine, &disk, false),
            |_| false,
        )
        .unwrap();
    assert_eq!(state.save_encoding(), Encoding::Utf8Bom);
    save(&mut state, &engine, &file);
    assert_eq!(file.bytes(), b"\xEF\xBB\xBF\xC4\xB0\n");

    // Reopening a BOM file with the BOM-less variant is refused instead of
    // keeping an unsaveable U+FEFF.
    assert_eq!(
        state.request(
            EncodingCommand::ReopenWith(Encoding::Utf8),
            &target(&engine, &disk, false)
        ),
        Err(EncodingCommandError::BomPresent {
            chosen: Encoding::Utf8,
            detected: Encoding::Utf8Bom
        })
    );

    // UTF-16 BOM toggling keeps the byte order.
    state
        .run(
            EncodingCommand::ConvertForSave(Encoding::Utf16BeBom),
            &target(&engine, &disk, false),
            |_| false,
        )
        .unwrap();
    state
        .run(
            EncodingCommand::SetBom(false),
            &target(&engine, &disk, false),
            |_| false,
        )
        .unwrap();
    assert_eq!(state.save_encoding(), Encoding::Utf16Be);

    // Single-byte encodings have no BOM.
    state
        .run(
            EncodingCommand::ConvertForSave(Encoding::Windows1254),
            &target(&engine, &disk, false),
            |_| false,
        )
        .unwrap();
    assert_eq!(
        state.request(
            EncodingCommand::SetBom(true),
            &target(&engine, &disk, false)
        ),
        Err(EncodingCommandError::BomNotSupported(Encoding::Windows1254))
    );

    // Read-only documents refuse every mutating command but may reopen.
    let read_only = Target {
        engine: &engine,
        disk: &disk,
        text_dirty: false,
        read_only: true,
    };
    let before = state;
    let text = engine.text();
    for command in [
        EncodingCommand::ConvertForSave(Encoding::Utf8),
        EncodingCommand::SetBom(true),
        EncodingCommand::SetLineEnding(LineEnding::CrLf),
    ] {
        assert_eq!(
            state.run(command, &read_only, |_| true),
            Err(EncodingCommandError::ReadOnly),
            "{command:?}"
        );
    }
    assert_eq!(state, before);
    assert_eq!(engine.text(), text);
    assert!(matches!(
        state.run(
            EncodingCommand::ReopenWith(Encoding::Utf8Bom),
            &read_only,
            |_| true
        ),
        Ok(Applied::Reopened { .. })
    ));
}

#[test]
fn t059_actions_round_trip_and_menu_lists_every_command() {
    let entries = menu_entries();
    assert_eq!(entries.len(), Encoding::ALL.len() * 2 + 4);
    for entry in &entries {
        assert_eq!(
            EncodingCommand::parse(entry.action, &entry.target),
            Some(entry.command),
            "{entry:?}"
        );
        assert!(!entry.label.is_empty());
    }
    for section in [
        MenuSection::ReopenWithEncoding,
        MenuSection::ConvertForSave,
        MenuSection::ByteOrderMark,
        MenuSection::LineEndings,
    ] {
        assert!(entries.iter().any(|e| e.section == section));
        assert!(!section.label().is_empty());
    }
    assert_eq!(
        EncodingCommand::parse(ACTION_REOPEN, "cp1254"),
        Some(EncodingCommand::ReopenWith(Encoding::Windows1254))
    );
    assert_eq!(
        EncodingCommand::parse(ACTION_LINE_ENDING, "CRLF"),
        Some(EncodingCommand::SetLineEnding(LineEnding::CrLf))
    );
    assert_eq!(EncodingCommand::parse(ACTION_LINE_ENDING, "mixed"), None);
    assert_eq!(EncodingCommand::parse(ACTION_CONVERT, "klingon"), None);
    assert_eq!(EncodingCommand::parse("save", "utf-8"), None);
    assert!(!EncodingCommand::ReopenWith(Encoding::Utf8).is_mutating());
    assert!(EncodingCommand::SetBom(true).is_mutating());
    assert_eq!(
        with_bom(Encoding::Utf16Le, true),
        Some(Encoding::Utf16LeBom)
    );
    assert_eq!(with_bom(Encoding::Iso8859_9, false), None);
}

#[test]
fn t059_stale_convert_and_line_ending_requests_are_not_applied() {
    let file = TempFile::new("stale-change.txt", b"a\nb\n");
    let disk = file.source();
    let (mut state, engine) = open(&file);
    let before = state;

    // A prepared conversion must not apply after an intervening edit.
    let Request::Ready(convert) = state
        .request(
            EncodingCommand::ConvertForSave(Encoding::Windows1254),
            &target(&engine, &disk, false),
        )
        .unwrap()
    else {
        panic!("expected ready conversion");
    };
    type_text(&engine, 0, "x");
    assert_eq!(
        state.apply(convert, &target(&engine, &disk, true)),
        Err(EncodingCommandError::Stale)
    );
    assert_eq!(state, before);
    assert_eq!(engine.text(), "xa\nb\n");
    assert_eq!(engine.undo_depth(), 1);

    // Same for a confirmed line-ending rewrite: the edit was prepared for the
    // old version, so applying it later would clobber the newer text.
    let Request::NeedsConfirmation(confirmation) = state
        .request(
            EncodingCommand::SetLineEnding(LineEnding::CrLf),
            &target(&engine, &disk, true),
        )
        .unwrap()
    else {
        panic!("expected confirmed line-ending change");
    };
    type_text(&engine, 0, "y");
    assert_eq!(
        state.apply(confirmation.accept(), &target(&engine, &disk, true)),
        Err(EncodingCommandError::Stale)
    );
    assert_eq!(engine.text(), "yxa\nb\n");
    assert_eq!(engine.undo_depth(), 2);
    assert_eq!(state, before);
}

#[test]
fn t059_clean_reopen_reloads_disk_and_refreshes_status() {
    let file = TempFile::new("external.txt", b"first\nline\n");
    let disk = file.source();
    let (mut state, engine) = open(&file);
    let original = engine.text();
    let version = engine.version();

    // The file changes externally; a clean reopen reads the new bytes,
    // outside the undo history, and updates the status-bar state.
    fs::write(&file.path, b"ikinci\r\nsatir\r\n").unwrap();
    let applied = state
        .run(
            EncodingCommand::ReopenWith(Encoding::Utf8),
            &target(&engine, &disk, false),
            |_| panic!("clean reopen needs no confirmation"),
        )
        .unwrap();
    assert_eq!(
        applied,
        Applied::Reopened {
            encoding: Encoding::Utf8,
            discarded_edits: false,
        }
    );
    assert_eq!(engine.text(), "ikinci\r\nsatir\r\n");
    assert_ne!(engine.version(), version);
    assert_eq!(engine.undo_depth(), 0);
    assert_eq!(state.status(&engine.text()).to_string(), "UTF-8 | CRLF");
    assert!(applied.status().text.contains("Reopened as UTF-8"));

    // The reload is distinct from conversion: the old undo history is gone
    // and cannot restore the previous buffer contents.
    assert!(!engine.undo());
    assert_eq!(engine.text(), "ikinci\r\nsatir\r\n");
    assert_ne!(engine.text(), original);

    // Saving unchanged after the reopen writes the exact bytes read.
    save(&mut state, &engine, &file);
    assert_eq!(file.bytes(), b"ikinci\r\nsatir\r\n");
}

#[test]
fn t066_open_document_explicit_decodes_windows1254_without_guessing() {
    let text = "Türkçe İstanbul\nğüşıöç\n";
    let cp1254 = Encoding::Windows1254.encode_checked(text).unwrap();
    let file = TempFile::new("turkce-1254.txt", &cp1254);
    let store = LocalFiles::new();

    // Auto-detection stays strict UTF-8/BOM, so it rejects these bytes.
    assert!(open_document(&store, &file.path, None).is_err());
    // An explicit codec decodes them exactly and keeps them clean.
    let opened = open_document(&store, &file.path, Some(Encoding::Windows1254)).unwrap();
    assert_eq!(opened.text, text);
    assert_eq!(opened.encoding, Encoding::Windows1254);
    assert!(!opened.state.is_dirty(&opened.text));
    assert_eq!(opened.state.path(), Some(file.path.as_path()));
    assert_eq!(
        Encoding::Windows1254
            .encode_checked(opened.state.saved_text())
            .unwrap(),
        cp1254
    );
    assert_eq!(
        parse_encoding_label("windows-1254"),
        Some(Encoding::Windows1254)
    );
    assert_eq!(
        parse_encoding_label("Windows-1254 (Turkish)"),
        Some(Encoding::Windows1254)
    );
}

/// Regression (T091 fix-21): Reopen with Encoding checks decoded text for
/// U+0000 and refuses to load it, preserving the buffer, state and file. Raw
/// zero bytes in UTF-16 are not decoded U+0000 and reopen normally.
#[test]
fn t091_reopen_with_encoding_rejects_decoded_nul() {
    let original: &[u8] = b"head\0tail\n";
    let file = TempFile::new("nul.txt", original);
    let disk = file.source();
    let engine = MemoryEngine::new();
    engine.load("keep me\n");
    let version = engine.version();
    let mut state = DocumentEncoding::new(Encoding::Utf8);
    let error = state
        .run(
            EncodingCommand::ReopenWith(Encoding::Utf8),
            &target(&engine, &disk, false),
            |_| panic!("a decoded NUL must fail before any confirmation"),
        )
        .unwrap_err();
    assert!(
        matches!(
            error,
            EncodingCommandError::Codec(CodecError::NulCharacter { byte_offset: 4 })
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(engine.text(), "keep me\n");
    assert_eq!(engine.version(), version);
    assert_eq!(state, DocumentEncoding::new(Encoding::Utf8));
    assert_eq!(file.bytes(), original);
    assert!(matches!(
        DocumentEncoding::open(original),
        Err(EncodingCommandError::Codec(CodecError::NulCharacter { .. }))
    ));

    let text = "head tail\n";
    let utf16_bytes = Encoding::Utf16LeBom.encode_checked(text).unwrap();
    assert!(utf16_bytes.contains(&0u8));
    let utf16 = TempFile::new("utf16.txt", &utf16_bytes);
    let utf16_disk = utf16.source();
    let utf16_engine = MemoryEngine::new();
    utf16_engine.load("placeholder");
    let mut utf16_state = DocumentEncoding::new(Encoding::Utf16LeBom);
    let applied = utf16_state
        .run(
            EncodingCommand::ReopenWith(Encoding::Utf16LeBom),
            &target(&utf16_engine, &utf16_disk, false),
            |_| panic!("clean reopen needs no confirmation"),
        )
        .unwrap();
    assert_eq!(
        applied,
        Applied::Reopened {
            encoding: Encoding::Utf16LeBom,
            discarded_edits: false,
        }
    );
    assert_eq!(utf16_engine.text(), text);
}

#[test]
fn t059_minimal_edit_reproduces_conversion_on_char_boundaries() {
    for (old, target) in [
        ("a\nb", LineEnding::CrLf),
        ("ü\r\nğ\r\n", LineEnding::Lf),
        ("\n\n", LineEnding::CrLf),
        ("İ\rı\nş\r\n", LineEnding::CrLf),
        ("x\r\n", LineEnding::Lf),
    ] {
        let new = target.convert(old).unwrap();
        let edit = minimal_edit(old, &new);
        let mut applied = old.to_owned();
        applied.replace_range(edit.range.clone(), &edit.replacement);
        assert_eq!(applied, new, "{old:?}");
    }
}
