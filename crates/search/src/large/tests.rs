use super::*;
use rustpad_contracts::Diagnostic;
use rustpad_storage::windows::WindowedFile;
use std::fs;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t090-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path(name);
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn literal(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.to_owned(),
        case_sensitive: true,
        whole_word: false,
        regex: false,
        multiline: false,
    }
}

fn regex(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.to_owned(),
        case_sensitive: true,
        whole_word: false,
        regex: true,
        multiline: false,
    }
}

fn assert_hits_match_reference(text: &str, content_start: u64, hits: &[LargeSearchHit]) {
    for pair in hits.windows(2) {
        assert!(
            pair[0].range.start < pair[1].range.start,
            "hits must be sorted and unique: {:?} then {:?}",
            pair[0].range,
            pair[1].range
        );
        assert!(
            pair[0].range.end <= pair[1].range.start,
            "matches must not overlap: {:?} then {:?}",
            pair[0].range,
            pair[1].range
        );
    }
    for hit in hits {
        let rel = (hit.range.start - content_start) as usize;
        let end = (hit.range.end - content_start) as usize;
        let diagnostic = Diagnostic::at(text, rel, "").unwrap();
        assert_eq!(hit.line, diagnostic.line as u64, "line for {hit:?}");
        assert_eq!(hit.column, diagnostic.column as u64, "column for {hit:?}");
        assert!(
            text.is_char_boundary(rel) && text.is_char_boundary(end),
            "hit range must be on UTF-8 boundaries: {:?}",
            hit.range
        );
        assert!(
            hit.preview.chars().count() <= PREVIEW_CHARS + 2,
            "{:?}",
            hit.preview
        );
    }
}

#[test]
fn t090_cross_window_literal_hits_appear_exactly_once_with_utf8_crlf_and_bom() {
    let scratch = Scratch::new("cross-window");
    // Longer than the edge context so processing actually compacts the buffer
    // several times instead of only searching once at EOF.
    let mut text = String::new();
    for index in 0..120usize {
        text.push_str("αβ pad é🎉 ");
        if index % 7 == 3 {
            text.push_str("needle");
        } else {
            text.push_str("plain");
        }
        if index % 5 == 0 {
            text.push_str("\r\n");
        } else {
            text.push('\n');
        }
    }
    text.push_str("tail needle");
    assert!(text.len() > EDGE_CONTEXT_BYTES * 3);
    let expected: Vec<u64> = text
        .match_indices("needle")
        .map(|(offset, _)| offset as u64)
        .collect();
    assert!(expected.len() >= 10);

    let path = scratch.write("mixed.txt", text.as_bytes());
    let options = LargeSearchOptions::default()
        .with_window_bytes(7)
        .with_batch_size(2);
    let cancel = Cancellation::default();
    let mut events = Vec::new();
    let summary = search_file(
        &path,
        literal("needle"),
        options.clone(),
        &cancel,
        |event| events.push(event),
    )
    .unwrap();
    assert_eq!(summary.matches, expected.len());
    assert_eq!(summary.bytes_scanned, text.len() as u64);
    assert_eq!(summary.content_start, 0);
    assert_eq!(summary.encoding, Encoding::Utf8);
    assert!(summary.windows_read >= text.len().div_ceil(7));
    assert!(summary.peak_batch_hits <= 2);
    let buffer_bound = 7 + 6 + EDGE_CONTEXT_BYTES * 2 + 128;
    assert!(
        summary.peak_buffer_bytes <= buffer_bound,
        "peak buffer {} exceeds bounded budget {}",
        summary.peak_buffer_bytes,
        buffer_bound
    );
    assert!(summary.peak_buffer_bytes < text.len());

    let batches: Vec<&Vec<LargeSearchHit>> = events
        .iter()
        .filter_map(|event| match event {
            LargeSearchEvent::Batch { hits } => Some(hits),
            _ => None,
        })
        .collect();
    assert_eq!(
        batches.iter().map(|batch| batch.len()).sum::<usize>(),
        expected.len()
    );
    assert!(batches.iter().all(|batch| batch.len() <= 2));
    let emitted: Vec<LargeSearchHit> = batches.iter().flat_map(|b| b.iter().cloned()).collect();
    assert_eq!(
        emitted
            .iter()
            .map(|hit| hit.range.start)
            .collect::<Vec<_>>(),
        expected
    );
    for hit in &emitted {
        assert_eq!(
            &text.as_bytes()[hit.range.start as usize..hit.range.end as usize],
            b"needle",
            "hit must select the exact original bytes"
        );
        assert!(hit.preview.contains("needle"), "preview {:?}", hit.preview);
    }
    assert_hits_match_reference(&text, 0, &emitted);

    let progress: Vec<LargeSearchProgress> = events
        .iter()
        .filter_map(|event| match event {
            LargeSearchEvent::Progress(progress) => Some(*progress),
            _ => None,
        })
        .collect();
    assert_eq!(progress.first().unwrap().bytes_scanned, 0);
    assert_eq!(progress.last().unwrap().bytes_scanned, text.len() as u64);
    assert_eq!(progress.last().unwrap().matches, expected.len());
    assert_eq!(progress.last().unwrap().fraction(), 1.0);
    for pair in progress.windows(2) {
        assert!(pair[0].bytes_scanned <= pair[1].bytes_scanned);
        assert!(pair[0].windows_read <= pair[1].windows_read);
        assert!(pair[0].matches <= pair[1].matches);
    }

    // A UTF-8 BOM is skipped for matching while offsets remain original file
    // byte offsets. A 5-byte window splits even ASCII matches across windows.
    let bom_bytes = Encoding::Utf8Bom.encode(&text);
    let bom_path = scratch.write("bom.txt", &bom_bytes);
    let bom_results = LargeSearchResults::search(
        &LargeSearchRequest::new(&bom_path, literal("needle"))
            .with_options(LargeSearchOptions::default().with_window_bytes(5)),
        &cancel,
    )
    .unwrap();
    assert_eq!(bom_results.summary.matches, expected.len());
    assert_eq!(bom_results.summary.content_start, 3);
    assert_eq!(bom_results.summary.encoding, Encoding::Utf8Bom);
    assert_hits_match_reference(&text, 3, &bom_results.hits);
    assert_eq!(
        bom_results
            .hits
            .iter()
            .map(|hit| hit.range.start - 3)
            .collect::<Vec<_>>(),
        expected
    );
    // Results carry the opened source version and can be checked for staleness.
    let current = WindowedFile::open(&bom_path).unwrap();
    assert!(bom_results.is_current(current.version()));
}

#[test]
fn t090_utf8_and_line_endings_cross_windows_without_selecting_wrong_bytes() {
    let scratch = Scratch::new("utf8-eol");
    let text = "first\r\nsecond é🎉\r\nthird\r\nhalf needle\r\nlast";
    let path = scratch.write("eol.txt", text.as_bytes());
    let cancel = Cancellation::default();
    let options = LargeSearchOptions::default().with_window_bytes(4);

    // Match contains multi-byte UTF-8 and CRLF and crosses several 4-byte
    // windows; the selected range must be exact in original bytes.
    let query = literal("é🎉\r\nthird");
    let results = LargeSearchResults::search(
        &LargeSearchRequest::new(&path, query).with_options(options.clone()),
        &cancel,
    )
    .unwrap();
    assert_eq!(results.hits.len(), 1);
    let hit = &results.hits[0];
    assert_eq!(
        &text.as_bytes()[hit.range.start as usize..hit.range.end as usize],
        "é🎉\r\nthird".as_bytes()
    );
    assert_eq!(
        (hit.line, hit.column),
        (
            Diagnostic::at(text, hit.range.start as usize, "")
                .unwrap()
                .line as u64,
            Diagnostic::at(text, hit.range.start as usize, "")
                .unwrap()
                .column as u64,
        )
    );
    assert_hits_match_reference(text, 0, &results.hits);

    // A hit at EOF without a final newline and a later lone-CR line ending.
    let tail_text = "é-mid\rlast-no-newline-needle";
    let tail_path = scratch.write("tail.txt", tail_text.as_bytes());
    let tail_results = LargeSearchResults::search(
        &LargeSearchRequest::new(&tail_path, literal("needle")).with_options(options),
        &cancel,
    )
    .unwrap();
    assert_eq!(tail_results.hits.len(), 1);
    let tail = &tail_results.hits[0];
    assert_eq!(
        &tail_text.as_bytes()[tail.range.start as usize..tail.range.end as usize],
        b"needle"
    );
    assert_eq!(tail.line, 2);
    assert_eq!(tail.column, "last-no-newline-".chars().count() as u64 + 1);
    assert_hits_match_reference(tail_text, 0, &tail_results.hits);

    // Invalid UTF-8 after valid multibyte data reports the original byte offset.
    let invalid = b"ok \xC3\xA9\nbad\xFFtail";
    let invalid_path = scratch.write("invalid.txt", invalid);
    let err = LargeSearchResults::search(
        &LargeSearchRequest::new(&invalid_path, literal("x"))
            .with_options(LargeSearchOptions::default().with_window_bytes(3)),
        &cancel,
    )
    .unwrap_err();
    match err {
        LargeSearchError::InvalidUtf8 { offset } => {
            assert_eq!(
                offset,
                invalid.iter().position(|&b| b == 0xFF).unwrap() as u64
            )
        }
        other => panic!("expected InvalidUtf8, got {other}"),
    }

    // A truncated scalar at EOF is also an encoding error, not a replacement.
    let truncated = b"ab\xE2\x82";
    let truncated_path = scratch.write("truncated.txt", truncated);
    match LargeSearchResults::search(
        &LargeSearchRequest::new(&truncated_path, literal("a")),
        &cancel,
    )
    .unwrap_err()
    {
        LargeSearchError::InvalidUtf8 { offset } => assert_eq!(offset, 2),
        other => panic!("expected InvalidUtf8, got {other}"),
    }

    // UTF-16 is explicitly unsupported with a reason.
    let utf16_path = scratch.write("utf16.txt", &Encoding::Utf16LeBom.encode("needle\n"));
    let err = LargeSearchResults::search(
        &LargeSearchRequest::new(&utf16_path, literal("needle")),
        &cancel,
    )
    .unwrap_err();
    let reason = err.to_string();
    assert!(matches!(err, LargeSearchError::UnsupportedEncoding { .. }));
    assert!(reason.contains("UTF-8"), "{reason}");
    assert!(reason.contains("Utf16LeBom"), "{reason}");
}

#[test]
fn t090_progress_cancellation_between_windows_and_stale_rejection() {
    let scratch = Scratch::new("cancel-stale");
    let cancel = Cancellation::default();

    // Pre-cancelled search never reads or emits events.
    let path = scratch.write("file.txt", b"needle\nneedle\n");
    cancel.cancel();
    let mut events = 0usize;
    let err = search_file(
        &path,
        literal("needle"),
        LargeSearchOptions::default(),
        &cancel,
        |_| events += 1,
    )
    .unwrap_err();
    assert!(err.is_cancelled());
    assert_eq!(events, 0);

    // Cancel from inside a progress callback after some windows were read.
    let big_text = "some ordinary line without a hit\n".repeat(4_000);
    let big_path = scratch.write("big.txt", big_text.as_bytes());
    let cancel = Cancellation::default();
    let mut delivered_batches = 0usize;
    let mut last_progress = None;
    let err = search_file(
        &big_path,
        literal("never-present"),
        LargeSearchOptions::default().with_window_bytes(512),
        &cancel,
        |event| match event {
            LargeSearchEvent::Progress(progress) => {
                last_progress = Some(progress);
                if progress.windows_read >= 2 {
                    cancel.cancel();
                }
            }
            LargeSearchEvent::Batch { .. } => delivered_batches += 1,
        },
    )
    .unwrap_err();
    assert!(err.is_cancelled());
    let progress = last_progress.unwrap();
    assert!(progress.windows_read >= 2);
    assert!(
        progress.bytes_scanned < big_text.len() as u64,
        "cancellation must stop before scanning the whole file"
    );
    assert_eq!(delivered_batches, 0);

    // Cancellation from another thread during a running search is cooperative
    // and prompt across many small bounded windows.
    let threaded_text = "abcdefgh".repeat(64 * 1024);
    let threaded_path = scratch.write("thread-cancel.txt", threaded_text.as_bytes());
    let cancel = Cancellation::default();
    let cancel_thread = cancel.clone();
    let started = Instant::now();
    let worker = {
        let path = threaded_path.clone();
        std::thread::spawn(move || {
            search_file(
                &path,
                literal("never-present"),
                LargeSearchOptions::default().with_window_bytes(16),
                &cancel,
                |_| {},
            )
        })
    };
    std::thread::sleep(Duration::from_millis(2));
    cancel_thread.cancel();
    let outcome = worker.join().unwrap();
    assert!(matches!(outcome, Err(LargeSearchError::Cancelled)));
    assert!(started.elapsed() < Duration::from_secs(5));

    // Truncating between windows rejects stale progress and results.
    let live_text = "needle\n".repeat(2_000);
    let live_path = scratch.write("live.txt", live_text.as_bytes());
    let truncate_path = live_path.clone();
    let err = search_file(
        &live_path,
        literal("needle"),
        LargeSearchOptions::default().with_window_bytes(256),
        &Cancellation::default(),
        |event| {
            if let LargeSearchEvent::Progress(progress) = event {
                if progress.windows_read == 1 {
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&truncate_path)
                        .unwrap()
                        .set_len(10)
                        .unwrap();
                }
            }
        },
    )
    .unwrap_err();
    match err {
        LargeSearchError::FileChanged(FileChange::Truncated { .. }) => {}
        other => panic!("expected truncation rejection, got {other}"),
    }
    // Retrying the request after the change works against the new revision.
    let retried = LargeSearchResults::search(
        &LargeSearchRequest::new(&live_path, literal("needle"))
            .with_options(LargeSearchOptions::default().with_window_bytes(256)),
        &Cancellation::default(),
    )
    .unwrap();
    assert_eq!(retried.summary.matches, 1);
    assert_eq!(retried.hits[0].range, 0..6);
    assert_eq!(retried.summary.file_len, 10);

    // Replacing the path between windows is also rejected rather than reading
    // from the old descriptor.
    let replace_path = scratch.write("replace.txt", live_text.as_bytes());
    let target = replace_path.clone();
    let scratch_again = Scratch::new("replace-temp");
    let replacement = scratch_again.write("fresh.txt", b"new file needle\n");
    let err = search_file(
        &replace_path,
        literal("needle"),
        LargeSearchOptions::default().with_window_bytes(256),
        &Cancellation::default(),
        |event| {
            if let LargeSearchEvent::Progress(progress) = event {
                if progress.windows_read == 1 {
                    fs::rename(&replacement, &target).unwrap();
                }
            }
        },
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            LargeSearchError::FileChanged(FileChange::Replaced { .. })
        ),
        "expected replacement rejection, got {err}"
    );

    // Successful results become stale when the source revision changes.
    let current_path = scratch.write("current.txt", b"needle\n");
    let results = LargeSearchResults::search(
        &LargeSearchRequest::new(&current_path, literal("needle")),
        &Cancellation::default(),
    )
    .unwrap();
    let before = WindowedFile::open(&current_path).unwrap();
    assert!(results.is_current(before.version()));
    fs::OpenOptions::new()
        .append(true)
        .open(&current_path)
        .unwrap()
        .write_all(b"more\n")
        .unwrap();
    let after = WindowedFile::open(&current_path).unwrap();
    assert!(!results.is_current(after.version()));
}

#[test]
fn t090_bounded_memory_for_large_file_and_long_line() {
    let scratch = Scratch::new("bounded-memory");
    // One 256 KiB line with matches at known places, plus enough data that a
    // full-file read would be visible in the buffer budget.
    let mut line = "x".repeat(256 * 1024);
    line.replace_range(10..16, "needle");
    let line = format!("{}needle{}", line, "y".repeat(1024));
    let path = scratch.write("long-line.txt", line.as_bytes());
    let options = LargeSearchOptions::default()
        .with_window_bytes(256)
        .with_batch_size(4);
    let cancel = Cancellation::default();
    let mut max_event_buffer = 0usize;
    let summary = search_file(
        &path,
        literal("needle"),
        options.clone(),
        &cancel,
        |event| {
            if let LargeSearchEvent::Progress(progress) = event {
                max_event_buffer = max_event_buffer.max(progress.buffer_bytes);
            }
        },
    )
    .unwrap();
    assert_eq!(summary.matches, 2);
    assert_eq!(summary.windows_read, line.len().div_ceil(256));
    let bound = 256 + DEFAULT_MAX_MATCH_BYTES as usize + EDGE_CONTEXT_BYTES * 2 + 64;
    assert!(
        summary.peak_buffer_bytes <= bound,
        "peak buffer {} exceeded budget {} for a {} byte line",
        summary.peak_buffer_bytes,
        bound,
        line.len()
    );
    assert!(summary.peak_buffer_bytes < line.len() / 4);
    assert!(max_event_buffer <= bound);
}

#[test]
fn t090_regex_supported_model_crosses_windows_and_rejects_unsupported_patterns() {
    let scratch = Scratch::new("regex");
    // Long enough to exercise multiple compacted regex search chunks, with
    // CRLF/LF lines, Unicode and missing final newline.
    let mut text = String::from("not\n");
    for index in 0..30usize {
        text.push_str("needle\n");
        text.push_str(&format!(
            "line {index} αβ{}γ NEEDLE-{} padding\r\n",
            10 + (index % 80),
            100 + (index % 800)
        ));
        text.push_str("mid needle\n");
    }
    text.push_str("last");
    assert!(text.len() > EDGE_CONTEXT_BYTES * 2);
    let path = scratch.write("regex.txt", text.as_bytes());
    let cancel = Cancellation::default();

    let mut multiline = regex("^needle$");
    multiline.multiline = true;
    let compiled = CompiledRegex::compile(&multiline).unwrap();
    let reference: Vec<(u64, u64)> = compiled
        .find_all(&text, 0..text.len(), &cancel)
        .unwrap()
        .into_iter()
        .map(|found| (found.range.start as u64, found.range.end as u64))
        .collect();
    assert!(reference.len() >= 30);
    let options = LargeSearchOptions::default().with_window_bytes(17);
    let results = LargeSearchResults::search(
        &LargeSearchRequest::new(&path, multiline).with_options(options),
        &cancel,
    )
    .unwrap();
    assert_eq!(
        results
            .hits
            .iter()
            .map(|hit| (hit.range.start, hit.range.end))
            .collect::<Vec<_>>(),
        reference
    );
    assert_hits_match_reference(&text, 0, &results.hits);

    // Inline flags, bounded quantifiers, Unicode classes and word boundaries
    // match the existing full-document regex engine across chunk boundaries.
    let mut q = regex("(?i)(?<word>needle-[0-9]{1,3}|\\bαβ[0-9]{1,2}γ\\b)");
    q.multiline = true;
    let compiled = CompiledRegex::compile(&q).unwrap();
    let reference: Vec<(u64, u64)> = compiled
        .find_all(&text, 0..text.len(), &cancel)
        .unwrap()
        .into_iter()
        .map(|found| (found.range.start as u64, found.range.end as u64))
        .collect();
    assert_eq!(reference.len(), 60);
    let results = LargeSearchResults::search(
        &LargeSearchRequest::new(&path, q.clone())
            .with_options(LargeSearchOptions::default().with_window_bytes(13)),
        &cancel,
    )
    .unwrap();
    assert_eq!(
        results
            .hits
            .iter()
            .map(|hit| (hit.range.start, hit.range.end))
            .collect::<Vec<_>>(),
        reference
    );
    assert_hits_match_reference(&text, 0, &results.hits);

    // Case-insensitive literal matching across window boundaries.
    let mut ci = literal("NEEDLE");
    ci.case_sensitive = false;
    let reference: Vec<(u64, u64)> = literal::find_all(&text, &ci, 0..text.len(), &cancel)
        .unwrap()
        .into_iter()
        .map(|range| (range.start as u64, range.end as u64))
        .collect();
    let ci_results = LargeSearchResults::search(
        &LargeSearchRequest::new(&path, ci)
            .with_options(LargeSearchOptions::default().with_window_bytes(9)),
        &cancel,
    )
    .unwrap();
    assert_eq!(
        ci_results
            .hits
            .iter()
            .map(|hit| (hit.range.start, hit.range.end))
            .collect::<Vec<_>>(),
        reference
    );
    for hit in &ci_results.hits {
        let matched = &text[hit.range.start as usize..hit.range.end as usize];
        assert!(
            matched.eq_ignore_ascii_case("needle"),
            "wrong span {matched:?}"
        );
    }

    let info = check_query(&q, &LargeSearchOptions::default()).unwrap();
    assert!(info.regex);
    assert!(info.max_match_bytes >= 10);
    assert!(info.summary().contains("bounded regular expression"));

    let unsupported_reason = |pattern: &str, options: LargeSearchOptions| -> String {
        let query = regex(pattern);
        let request = LargeSearchRequest::new(&path, query).with_options(options);
        match LargeSearchResults::search(&request, &Cancellation::default()) {
            Err(LargeSearchError::UnsupportedQuery(reason)) => reason,
            other => panic!("expected UnsupportedQuery for {pattern:?}, got {other:?}"),
        }
    };

    let reason = unsupported_reason("needle.*", LargeSearchOptions::default());
    assert!(
        reason.contains("unbounded") && reason.contains('*'),
        "{reason}"
    );
    let reason = unsupported_reason("needle+", LargeSearchOptions::default());
    assert!(
        reason.contains("unbounded") && reason.contains('+'),
        "{reason}"
    );
    let reason = unsupported_reason("a{1,}", LargeSearchOptions::default());
    assert!(reason.contains("unbounded"), "{reason}");
    let reason = unsupported_reason("needle(?=x)", LargeSearchOptions::default());
    assert!(reason.contains("lookahead"), "{reason}");
    let reason = unsupported_reason("(?<=x)needle", LargeSearchOptions::default());
    assert!(reason.contains("lookbehind"), "{reason}");
    let reason = unsupported_reason("(a)\\1", LargeSearchOptions::default());
    assert!(reason.contains("backreference"), "{reason}");
    let reason = unsupported_reason("needle\\R", LargeSearchOptions::default());
    assert!(reason.contains("\\R"), "{reason}");
    let reason = unsupported_reason("a?", LargeSearchOptions::default());
    assert!(reason.contains("empty"), "{reason}");
    let reason = unsupported_reason(
        "a{20}",
        LargeSearchOptions::default().with_max_match_bytes(16),
    );
    assert!(
        reason.contains("20") && reason.contains("16") && reason.contains("width"),
        "{reason}"
    );
    let too_long = "a".repeat(40);
    let reason = unsupported_reason(
        &too_long,
        LargeSearchOptions::default().with_max_query_bytes(32),
    );
    assert!(
        reason.contains("40") && reason.contains("32") && reason.contains("limit"),
        "{reason}"
    );

    // Invalid syntax reports the normal positioned diagnostic instead of an
    // unsupported-model reason, and no file access is needed for any rejected
    // query.
    let missing = scratch.path("missing.txt");
    match LargeSearchResults::search(
        &LargeSearchRequest::new(&missing, regex("a(b")),
        &Cancellation::default(),
    ) {
        Err(LargeSearchError::InvalidQuery(message)) => {
            assert!(
                message.starts_with("Invalid regular expression at position"),
                "{message}"
            )
        }
        other => panic!("expected InvalidQuery, got {other:?}"),
    }
    match LargeSearchResults::search(
        &LargeSearchRequest::new(&missing, regex("needle.*")),
        &Cancellation::default(),
    ) {
        Err(LargeSearchError::UnsupportedQuery(reason)) => {
            assert!(reason.contains("unbounded"), "{reason}")
        }
        other => panic!("expected UnsupportedQuery before open, got {other:?}"),
    }
}

#[test]
fn t090_jump_to_match_and_bounded_retention() {
    let scratch = Scratch::new("jump");
    let mut text = String::new();
    for index in 0..10u64 {
        text.push_str(&format!("line {index} needle padding\r\n"));
    }
    let path = scratch.write("jump.txt", text.as_bytes());
    let cancel = Cancellation::default();
    let expected: Vec<u64> = text
        .match_indices("needle")
        .map(|(offset, _)| offset as u64)
        .collect();
    assert_eq!(expected.len(), 10);

    let results = LargeSearchResults::search(
        &LargeSearchRequest::new(&path, literal("needle"))
            .with_options(LargeSearchOptions::default().with_window_bytes(11)),
        &cancel,
    )
    .unwrap();
    assert!(!results.truncated);
    assert_eq!(results.len(), 10);
    assert_eq!(
        results
            .hits
            .iter()
            .map(|hit| hit.range.start)
            .collect::<Vec<_>>(),
        expected
    );
    for (index, expected_start) in expected.iter().enumerate() {
        let hit = results.jump_to_match(index).unwrap();
        assert_eq!(hit.range.start, *expected_start);
        assert_eq!(hit.line, index as u64 + 1);
        assert!(hit.contains_offset(*expected_start));
        assert!(hit.preview.contains("needle"));
    }
    assert!(results.jump_to_match(10).is_none());
    assert_eq!(
        results.jump_to_offset(expected[3]).unwrap().range.start,
        expected[3]
    );
    assert_eq!(
        results
            .next_match(expected[3] + 1, false)
            .unwrap()
            .range
            .start,
        expected[4]
    );
    assert_eq!(
        results.next_match(u64::MAX, true).unwrap().range.start,
        expected[0]
    );
    assert!(results.next_match(u64::MAX, false).is_none());
    assert_eq!(
        results
            .previous_match(expected[3] + 7, false)
            .unwrap()
            .range
            .start,
        expected[3]
    );
    assert_eq!(
        results.previous_match(0, true).unwrap().range.start,
        expected[9]
    );

    // Retention is explicitly bounded while the reported total stays exact.
    let limited = LargeSearchResults::search(
        &LargeSearchRequest::new(&path, literal("needle")).with_options(
            LargeSearchOptions::default()
                .with_window_bytes(17)
                .with_max_retained_hits(4),
        ),
        &cancel,
    )
    .unwrap();
    assert!(limited.truncated);
    assert_eq!(limited.summary.matches, 10);
    assert_eq!(limited.len(), 4);
    assert_eq!(
        limited
            .hits
            .iter()
            .map(|hit| hit.range.start)
            .collect::<Vec<_>>(),
        expected[..4]
    );

    let byte_limited = LargeSearchResults::search(
        &LargeSearchRequest::new(&path, literal("needle")).with_options(
            LargeSearchOptions::default()
                .with_window_bytes(17)
                .with_max_retained_bytes(1),
        ),
        &cancel,
    )
    .unwrap();
    assert!(byte_limited.truncated);
    assert_eq!(byte_limited.summary.matches, 10);
    assert_eq!(byte_limited.len(), 0);
}

#[test]
fn t090_options_and_binary_budget_errors_report_reasons() {
    let scratch = Scratch::new("options");
    let path = scratch.write("data.txt", b"needle\n");
    let cancel = Cancellation::default();

    for options in [
        LargeSearchOptions::default().with_window_bytes(0),
        LargeSearchOptions::default().with_window_bytes(MAX_WINDOW_BYTES + 1),
        LargeSearchOptions::default().with_max_query_bytes(0),
        LargeSearchOptions::default().with_max_match_bytes(0),
    ] {
        match search_file(&path, literal("needle"), options, &cancel, |_| {}) {
            Err(LargeSearchError::InvalidOptions(reason)) => {
                assert!(!reason.is_empty());
            }
            other => panic!("expected InvalidOptions, got {other:?}"),
        }
    }

    // A literal query whose worst-case match width exceeds the configured
    // budget is rejected with a reason rather than truncated.
    let mut folded = literal("É");
    folded.case_sensitive = false;
    let err = search_file(
        &path,
        folded,
        LargeSearchOptions::default().with_max_match_bytes(2),
        &cancel,
        |_| {},
    )
    .unwrap_err();
    match err {
        LargeSearchError::UnsupportedQuery(reason) => {
            assert!(reason.contains("4") && reason.contains("2"), "{reason}")
        }
        other => panic!("expected UnsupportedQuery, got {other}"),
    }

    // Batch size is clamped to the public maximum.
    let options = LargeSearchOptions::default().with_batch_size(usize::MAX);
    assert_eq!(options.normalized().unwrap().batch_size, MAX_BATCH_SIZE);
    let normalized = options.normalized().unwrap();
    assert!(normalized.window_bytes <= MAX_WINDOW_BYTES);
}

/// Regression (T091 fix-24): a case-insensitive literal regex can match a
/// different (and wider) Unicode scalar than its own source encoding: `k`
/// matches U+212A KELVIN SIGN (3 bytes). The streaming match-width estimate
/// must use the caseless scalar bound for both `case_sensitive == false` and
/// inline `(?i)` patterns, so a Kelvin match across a window boundary is found
/// and an oversized caseless pattern is rejected before any file read.
#[test]
fn t091_case_insensitive_regex_width_covers_unicode_case_folds_across_windows() {
    let scratch = Scratch::new("caseless-width");
    let kelvin = "\u{212A}".repeat(512);
    let pattern = "k".repeat(512);
    let prefix = "x".repeat(100);
    let text = format!("{prefix}{kelvin}{}", "y".repeat(4096));
    let start = prefix.len() as u64;
    let end = start + kelvin.len() as u64;
    let path = scratch.write("kelvin.txt", text.as_bytes());
    let cancel = Cancellation::default();
    let options = LargeSearchOptions::default().with_window_bytes(64);

    let mut caseless = regex(&pattern);
    caseless.case_sensitive = false;
    for query in [
        caseless,
        regex(&format!("(?i){pattern}")),
        regex(&format!("(?i:{pattern})")),
    ] {
        let info = check_query(&query, &options).unwrap();
        assert!(
            info.max_match_bytes >= pattern.len() as u64 * 4,
            "caseless literal regex width underestimates Unicode folds: {info:?}"
        );
        let results = LargeSearchResults::search(
            &LargeSearchRequest::new(&path, query.clone()).with_options(options.clone()),
            &cancel,
        )
        .unwrap();
        assert_eq!(results.hits.len(), 1, "query {:?}", query.text);
        let hit = &results.hits[0];
        assert_eq!(hit.range, start..end);
        assert_eq!(
            &text.as_bytes()[start as usize..end as usize],
            kelvin.as_bytes()
        );
    }

    // The short pattern can match 120,000 bytes of Kelvin signs, so it
    // exceeds the 64 KiB match-width budget in both case-insensitive forms.
    let mut folded = regex("k{40000}");
    folded.case_sensitive = false;
    for query in [folded, regex("(?i)k{40000}")] {
        match check_query(&query, &LargeSearchOptions::default()) {
            Err(LargeSearchError::UnsupportedQuery(reason)) => {
                assert!(
                    reason.contains("160000") && reason.contains("65536"),
                    "unexpected width rejection reason: {reason}"
                );
            }
            other => panic!("expected UnsupportedQuery for long caseless regex, got {other:?}"),
        }
    }
}
