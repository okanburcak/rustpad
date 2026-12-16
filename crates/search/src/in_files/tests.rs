use super::*;
use rustpad_contracts::Diagnostic;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t045-{tag}-{}-{}",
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

    fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.join(relative);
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

fn literal_query(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.to_owned(),
        case_sensitive: true,
        whole_word: false,
        regex: false,
        multiline: false,
    }
}

fn regex_query(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.to_owned(),
        case_sensitive: true,
        whole_word: false,
        regex: true,
        multiline: true,
    }
}

fn normalize(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

/// Open the hit's file through the storage encoding rules and verify the byte
/// range, line/column and preview refer to the exact match.
fn verify_activation(hit: &SearchHit) {
    let path = match &hit.target {
        SearchTarget::File(path) => path,
        other => panic!("folder hits must target files, got {other:?}"),
    };
    let bytes = fs::read(path).unwrap();
    let loaded = LoadedText::from_bytes(&bytes).unwrap();
    let text = &loaded.text;
    let matched = &text[hit.range.clone()];
    assert_eq!(matched, "needle", "range text in {}", path.display());

    let at = Diagnostic::at(text, hit.range.start, "").unwrap();
    assert_eq!((hit.line, hit.column), (at.line, at.column));
    let line_start = text[..hit.range.start]
        .rfind(['\n', '\r'])
        .map_or(0, |index| index + 1);
    let line_end = text[hit.range.start..]
        .find(['\n', '\r'])
        .map_or(text.len(), |offset| hit.range.start + offset);
    assert_eq!(hit.preview, line_preview(text, &hit.range));
    let line = normalize(&text[line_start..line_end]);
    for piece in hit
        .preview
        .split('…')
        .map(str::trim)
        .filter(|piece| !piece.is_empty())
    {
        assert!(
            line.contains(piece),
            "preview piece {piece:?} not on line {line:?}"
        );
    }
}

#[test]
fn t045_folder_search_streams_bounded_batches_progress_and_unsupported_files() {
    let scratch = Scratch::new("fixture");
    let root = scratch.path();
    scratch.write("a.txt", b"needle one\nno\nneedle two\n");
    scratch.write(
        "dir/b.rs",
        "// 🌊 other\nfn main() { needle(); }\n".as_bytes(),
    );
    let utf16 = Encoding::Utf16LeBom.encode("first\nneedle utf16\n");
    scratch.write("utf16.txt", &utf16);
    scratch.write("binary.bin", b"needle\0binary");
    scratch.write("bad.txt", b"ok\xFFneedle");
    scratch.write("huge.txt", &vec![b'x'; 600]);
    scratch.write(".hidden.txt", b"needle hidden\n");

    let options = InFilesOptions::default()
        .with_batch_size(2)
        .with_max_file_size(Some(256));
    let request = InFilesRequest::new(root, literal_query("needle")).with_options(options);
    let cancel = Cancellation::default();
    let mut events = Vec::new();
    let summary = search_folder(&request, &cancel, |event| events.push(event)).unwrap();

    assert_eq!(summary.files_scanned, 3);
    assert_eq!(summary.files_matched, 3);
    assert_eq!(summary.matches, 4);
    assert!(summary.errors.is_empty());
    assert_eq!(summary.unsupported.len(), 3);
    assert_eq!(
        summary
            .skipped
            .iter()
            .filter(|skip| skip.path == scratch.join(".hidden.txt"))
            .map(|skip| &skip.reason)
            .collect::<Vec<_>>(),
        vec![&SkipReason::Hidden]
    );

    // Progress: walking without a total, then searching with a total and a
    // monotonic searched counter ending at the candidate count.
    let progress: Vec<SearchProgress> = events
        .iter()
        .filter_map(|event| match event {
            SearchEvent::Progress { progress, .. } => Some(*progress),
            _ => None,
        })
        .collect();
    assert_eq!(progress.first().unwrap().phase, SearchPhase::Walking);
    assert_eq!(progress.first().unwrap().total, None);
    let searching: Vec<SearchProgress> = progress
        .iter()
        .copied()
        .filter(|progress| progress.phase == SearchPhase::Searching)
        .collect();
    assert!(searching.iter().all(|progress| progress.total == Some(3)));
    assert!(searching
        .windows(2)
        .all(|pair| pair[0].searched <= pair[1].searched));
    let last = searching.last().unwrap();
    assert_eq!(last.searched, 3);
    assert_eq!(last.matches, 4);
    assert_eq!(last.files_with_matches, 3);
    assert_eq!(last.unsupported, 3);
    assert_eq!(last.fraction(), Some(1.0));

    // Batches are bounded by the requested size and contain all hits once.
    let batches: Vec<Vec<SearchHit>> = events
        .iter()
        .filter_map(|event| match event {
            SearchEvent::Batch { run, hits } => {
                assert_eq!(*run, RunId::LOCAL);
                assert!(!hits.is_empty());
                assert!(hits.len() <= 2, "batch of {}", hits.len());
                Some(hits.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(batches.len(), 2);
    let hits: Vec<SearchHit> = batches.into_iter().flatten().collect();
    assert_eq!(hits.len(), 4);
    for hit in &hits {
        verify_activation(hit);
    }
    let by_path = |relative: &str| -> Vec<SearchHit> {
        let path = scratch.join(relative);
        hits.iter()
            .filter(|hit| hit.target == SearchTarget::File(path.clone()))
            .cloned()
            .collect()
    };
    let a_hits = by_path("a.txt");
    assert_eq!(a_hits.len(), 2);
    assert_eq!((a_hits[0].line, a_hits[0].column), (1, 1));
    assert_eq!((a_hits[1].line, a_hits[1].column), (3, 1));
    let b_hits = by_path("dir/b.rs");
    assert_eq!(b_hits.len(), 1);
    assert_eq!(b_hits[0].line, 2);
    assert_eq!(b_hits[0].column, 13);
    assert_eq!(
        &"// 🌊 other\nfn main() { needle(); }\n"[b_hits[0].range.clone()],
        "needle"
    );
    assert_eq!(by_path("utf16.txt").len(), 1);

    // Unsupported diagnostics carry the real path and typed reason.
    let mut unsupported: Vec<(PathBuf, UnsupportedReason)> = events
        .iter()
        .filter_map(|event| match event {
            SearchEvent::Unsupported { run, file } => {
                assert_eq!(*run, RunId::LOCAL);
                Some((file.path.clone(), file.reason.clone()))
            }
            _ => None,
        })
        .collect();
    unsupported.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(unsupported.contains(&(scratch.join("binary.bin"), UnsupportedReason::Binary)));
    assert!(unsupported
        .iter()
        .any(|(path, reason)| *path == scratch.join("bad.txt")
            && matches!(reason, UnsupportedReason::UnsupportedEncoding { .. })));
    assert!(unsupported.contains(&(
        scratch.join("huge.txt"),
        UnsupportedReason::TooLarge {
            size: 600,
            limit: 256
        }
    )));
    assert!(events
        .iter()
        .all(|event| !matches!(event, SearchEvent::Finished { .. })));
}

#[test]
fn t045_cancel_and_superseded_runs_do_not_contaminate_new_results() {
    let scratch = Scratch::new("cancel");
    let root = scratch.path();
    let big = "needle x\n".repeat(80_000);
    scratch.write("big.txt", big.as_bytes());
    scratch.write("other.txt", b"second target\n");

    let options = InFilesOptions::default().with_batch_size(64);
    let old_request =
        InFilesRequest::new(root, literal_query("needle")).with_options(options.clone());
    let new_request = InFilesRequest::new(root, literal_query("second")).with_options(options);

    let service = InFilesService::new();
    let (notify_tx, notify_rx) = mpsc::channel();
    let events = Arc::new(Mutex::new(Vec::<SearchEvent>::new()));
    let sink = events.clone();
    let notify = notify_tx.clone();
    let first = service.start(old_request.clone(), move |event| {
        sink.lock().unwrap().push(event.clone());
        let _ = notify.send(event);
    });
    let first_id = first.id();

    // Wait until the large run is actively streaming.
    let event = wait_for(
        &notify_rx,
        |event| matches!(event, SearchEvent::Batch { run, .. } if *run == first_id),
    );
    match event {
        SearchEvent::Batch { hits, .. } => assert!(!hits.is_empty()),
        _ => unreachable!(),
    }
    let old_token = first.cancellation();
    assert!(!old_token.is_cancelled());

    let sink = events.clone();
    let notify = notify_tx;
    let second = service.start(new_request, move |event| {
        sink.lock().unwrap().push(event.clone());
        let _ = notify.send(event);
    });
    let second_id = second.id();
    assert!(second_id > first_id);
    assert!(old_token.is_cancelled(), "superseded run must be cancelled");
    // Starting consumed the delivery lock, so every event already recorded
    // belongs to an earlier point; no old-run callback may begin after this.
    let after_start = events.lock().unwrap().len();

    let finished_second = wait_for(
        &notify_rx,
        |event| matches!(event, SearchEvent::Finished { run, .. } if *run == second_id),
    );
    match finished_second {
        SearchEvent::Finished { result, .. } => {
            let summary = result.unwrap();
            assert_eq!(summary.matches, 1);
            assert_eq!(summary.files_matched, 1);
            assert_eq!(summary.files_scanned, 2);
        }
        _ => unreachable!(),
    }

    let recorded = events.lock().unwrap();
    assert!(
        recorded[after_start..]
            .iter()
            .all(|event| event.run() == second_id),
        "old events leaked after the new run started"
    );
    let second_hits: Vec<SearchHit> = recorded
        .iter()
        .filter_map(|event| match event {
            SearchEvent::Batch { run, hits } if *run == second_id => Some(hits.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(second_hits.len(), 1);
    assert_eq!(
        second_hits[0].target,
        SearchTarget::File(scratch.join("other.txt"))
    );
    assert_eq!((second_hits[0].line, second_hits[0].column), (1, 1));
    assert_eq!(&"second target\n"[second_hits[0].range.clone()], "second");
    assert!(second_hits[0].preview.contains("second"));
    // The old query's hits never appear under the new run id.
    assert!(recorded.iter().all(|event| match event {
        SearchEvent::Batch { run, hits } if *run == second_id => hits
            .iter()
            .all(|hit| hit.target == SearchTarget::File(scratch.join("other.txt"))),
        _ => true,
    }));

    // Cancel an actively streaming run: after cancel returns only its Finished
    // event may arrive, and the outcome is Cancelled.
    let (notify_tx, notify_rx) = mpsc::channel();
    let third_events = Arc::new(Mutex::new(Vec::<SearchEvent>::new()));
    let sink = third_events.clone();
    let notify = notify_tx;
    let third = service.start(old_request, move |event| {
        sink.lock().unwrap().push(event.clone());
        let _ = notify.send(event);
    });
    let third_id = third.id();
    wait_for(
        &notify_rx,
        |event| matches!(event, SearchEvent::Batch { run, .. } if *run == third_id),
    );
    assert!(third.cancel());
    let recorded_at_cancel = third_events.lock().unwrap().len();
    wait_for(
        &notify_rx,
        |event| matches!(event, SearchEvent::Finished { run, .. } if *run == third_id),
    );
    let third_recorded = third_events.lock().unwrap();
    assert!(
        third_recorded[recorded_at_cancel..]
            .iter()
            .all(|event| matches!(event, SearchEvent::Finished { .. })),
        "non-finished events arrived after cancel returned"
    );
    assert!(matches!(
        third_recorded.last(),
        Some(SearchEvent::Finished {
            run,
            result: Err(SearchError::Cancelled)
        }) if *run == third_id
    ));
    assert!(!service.is_running());
}

#[test]
fn t045_regex_in_files_and_invalid_pattern_diagnostics() {
    let scratch = Scratch::new("regex");
    let root = scratch.path();
    scratch.write("words.txt", "alpha 42\ncafé 7\n".as_bytes());
    scratch.write("ignored.txt", b"no digits here\n");

    let options = InFilesOptions::default().with_batch_size(1);
    let request =
        InFilesRequest::new(root, regex_query(r"(?<word>\w+)\s+(?<num>\d+)")).with_options(options);
    let mut recorded = Vec::new();
    let summary = search_folder(&request, &Cancellation::default(), |event| {
        recorded.push(event)
    })
    .unwrap();
    assert_eq!(summary.matches, 2);
    assert_eq!(summary.files_matched, 1);
    let hits: Vec<SearchHit> = recorded
        .into_iter()
        .filter_map(|event| match event {
            SearchEvent::Batch { hits, .. } => Some(hits),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(hits.len(), 2);
    assert_eq!(&"alpha 42\ncafé 7\n"[hits[0].range.clone()], "alpha 42");
    assert_eq!(&"alpha 42\ncafé 7\n"[hits[1].range.clone()], "café 7");
    assert_eq!((hits[0].line, hits[0].column), (1, 1));
    assert_eq!((hits[1].line, hits[1].column), (2, 1));
    assert_eq!(line_preview("alpha 42\ncafé 7\n", &hits[1].range), "café 7");

    // Invalid patterns fail before the folder is even walked.
    let missing = scratch.join("does-not-exist");
    let request = InFilesRequest::new(missing, regex_query("(unclosed"))
        .with_options(InFilesOptions::default());
    let result = search_folder(&request, &Cancellation::default(), |_| {});
    assert!(
        matches!(result, Err(SearchError::InvalidQuery(_))),
        "{result:?}"
    );
}

fn wait_for<F>(receiver: &mpsc::Receiver<SearchEvent>, predicate: F) -> SearchEvent
where
    F: Fn(&SearchEvent) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(Duration::default);
        match receiver.recv_timeout(remaining) {
            Ok(event) if predicate(&event) => return event,
            Ok(_) => {}
            Err(error) => panic!("timed out or disconnected waiting for event: {error:?}"),
        }
    }
}
