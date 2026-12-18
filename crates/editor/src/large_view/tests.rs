use super::*;
use std::cell::Cell;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t089-{tag}-{}-{}",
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
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn t089_one_gigabyte_sparse_open_and_cross_window_tail_copy() {
    const FILE_LEN: u64 = 1 << 30; // 1 GiB, sparse in the middle
    const TAIL_LEN: u64 = 150_000;
    const GLOBAL_BOUNDARY: u64 = FILE_LEN - 131_072; // a 64 KiB boundary in the tail
    let tail_start = FILE_LEN - TAIL_LEN;
    let boundary_rel = (GLOBAL_BOUNDARY - tail_start) as usize;

    let scratch = Scratch::new("one-gib");
    let path = scratch.path("one-gigabyte.log");

    // Head lines make the first viewport renderable without scanning the
    // sparse zero hole. The tail begins with a newline that closes the huge
    // middle line and then carries lines around a 64 KiB boundary, including a
    // multibyte scalar split exactly across that boundary, CRLF and no final
    // newline.
    let head = "head-α\r\nhead2\r\n";
    let mut tail = vec![b'a'; TAIL_LEN as usize];
    for (index, byte) in tail.iter_mut().enumerate() {
        if index == 0 || index % 97 == 0 {
            *byte = b'\n';
        }
    }
    let marker = "é🦀\r\ntail-İ-no-final";
    let marker_rel = boundary_rel - 1;
    let marker_bytes = marker.as_bytes();
    assert!(marker_rel + marker_bytes.len() < tail.len());
    assert_eq!(marker_bytes[0], 0xC3); // first byte of 'é' lands before boundary
    tail[marker_rel..marker_rel + marker_bytes.len()].copy_from_slice(marker_bytes);
    *tail.last_mut().unwrap() = b'x'; // deliberately missing final newline

    {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.set_len(FILE_LEN).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(head.as_bytes()).unwrap();
        file.seek(SeekFrom::Start(tail_start)).unwrap();
        file.write_all(&tail).unwrap();
        file.sync_all().unwrap();
    }
    assert_eq!(fs::metadata(&path).unwrap().len(), FILE_LEN);

    let config = LargeViewConfig::default()
        .with_window_bytes(1024)
        .with_viewport_lines(2)
        .with_overscan_lines(0)
        .with_max_render_line_bytes(4096)
        .with_max_copy_bytes(4096)
        .with_index_step_bytes(1024)
        .with_render_index_budget_bytes(4096);
    let mut document = LargeFileDocument::open(&path, config).unwrap();
    assert!(document.is_read_only());
    assert!(!document.is_editable());
    assert_eq!(document.journal_text(), None);
    assert_eq!(document.file_len(), FILE_LEN);

    // Rendering the first two lines touches only the head; it must not index
    // the 1 GiB sparse hole or allocate a full-file representation.
    let snapshot = document.render_viewport().unwrap();
    assert_eq!(snapshot.file_len, FILE_LEN);
    assert_eq!(
        snapshot.total_lines, None,
        "the huge middle line is not scanned yet"
    );
    assert_eq!(snapshot.lines.len(), 2);
    assert_eq!(snapshot.lines[0].text, "head-α");
    assert_eq!(snapshot.lines[1].text, "head2");
    assert_eq!(snapshot.first_line, 0);
    assert!(snapshot.lines.len() <= snapshot.budget.retained_line_limit);
    assert!(
        document.index_progress().bytes_scanned <= 4096,
        "initial render scanned {} bytes of a 1 GiB file",
        document.index_progress().bytes_scanned
    );
    assert!(
        document.peak_index_memory_bytes() < 256 * 1024,
        "index memory estimate unexpectedly large: {}",
        document.peak_index_memory_bytes()
    );

    // Select a range near the end that crosses both a 1024-byte read window
    // boundary sequence and the 64 KiB alignment boundary, including a UTF-8
    // scalar split across that boundary and CRLF bytes. No full index is
    // needed: selection and copy work in original byte offsets through bounded
    // windows.
    let selection_start_rel = boundary_rel - 1500;
    let selection_end_rel = boundary_rel + 500;
    let expected = std::str::from_utf8(&tail[selection_start_rel..selection_end_rel]).unwrap();
    assert!(
        expected.contains("é🦀\r\n"),
        "selection must span the boundary marker and CRLF"
    );
    let start = tail_start + selection_start_rel as u64;
    let end = tail_start + selection_end_rel as u64;
    document.select(start..end).unwrap();
    assert_eq!(document.selection(), Some(start..end));
    let copied = document.copy_selection().unwrap().unwrap();
    assert_eq!(copied, expected, "copy must preserve exact original bytes");
    assert!(
        copied.len() > 1024,
        "copy should span multiple read windows"
    );
    assert_eq!(document.text_range(start, end).unwrap(), expected);

    let status = document.status();
    assert!(status.is_read_only());
    assert!(status.status_text().contains("Read-only large-file viewer"));
    assert!(status.status_text().contains("1.0 GiB"));
    assert!(status.budget_text().contains("window 1.0 KiB"));
    assert_eq!(document.status_text(), status.status_text());
}

#[test]
fn t089_large_log_jump_near_end_and_exact_cross_window_copy() {
    let scratch = Scratch::new("jump-copy");
    let path = scratch.path("large.log");

    const LINE_COUNT: usize = 12_000;
    let mut lines = Vec::with_capacity(LINE_COUNT);
    let mut text = String::new();
    for index in 0..LINE_COUNT {
        let line = format!("line-{index:05}-İstanbul-🦀-abcdefghij");
        text.push_str(&line);
        if index + 1 < LINE_COUNT {
            text.push_str("\r\n");
        }
        lines.push(line);
    }
    assert!(!text.ends_with('\n'));
    fs::write(&path, text.as_bytes()).unwrap();

    let config = LargeViewConfig::default()
        .with_window_bytes(2048)
        .with_viewport_lines(6)
        .with_overscan_lines(2)
        .with_max_render_line_bytes(1024)
        .with_max_copy_bytes(8192)
        .with_index_step_bytes(16 * 1024)
        .with_render_index_budget_bytes(64 * 1024);
    let mut document = LargeFileDocument::open(&path, config).unwrap();

    // Jumping near the end auto-completes the sparse index with bounded reads
    // and lands the viewport on the requested line.
    let target = (LINE_COUNT - 3) as u64;
    let snapshot = document.jump_to_line(target).unwrap();
    assert_eq!(snapshot.total_lines, Some(LINE_COUNT as u64));
    assert_eq!(snapshot.first_line, target);
    assert_eq!(snapshot.visible_line_count, 3);
    let visible = snapshot.visible_lines();
    assert_eq!(visible.len(), 3);
    for (offset, rendered) in visible.iter().enumerate() {
        assert_eq!(rendered.line, target + offset as u64);
        assert_eq!(rendered.text, lines[target as usize + offset]);
    }
    assert!(
        snapshot.lines.len() <= snapshot.budget.retained_line_limit,
        "retained lines {} exceed budget {}",
        snapshot.lines.len(),
        snapshot.budget.retained_line_limit
    );
    assert_eq!(
        document.line_span(target).unwrap().unwrap().line,
        target,
        "line spans remain in original line coordinates"
    );

    // Scrolling and page movement operate on line numbers and clamp at zero.
    let up = document.scroll_lines(-2).unwrap();
    assert_eq!(up.first_line, target - 2);
    let page = document.scroll_pages(-1).unwrap();
    assert_eq!(page.first_line, target - 8);
    let bottom = document.scroll_lines(1_000_000).unwrap();
    assert_eq!(bottom.first_line, LINE_COUNT as u64 - 1);
    let top = document.scroll_lines(-1_000_000).unwrap();
    assert_eq!(top.first_line, 0);
    let bounded = document.scroll_to_line(50).unwrap();
    assert_eq!(bounded.first_line, 50);
    assert_eq!(bounded.visible_lines()[0].text, lines[50]);
    assert!(matches!(
        document.scroll_to_line(LINE_COUNT as u64),
        Err(LargeViewError::LineOutOfRange { .. })
    ));
    assert!(matches!(
        document.jump_to_line(LINE_COUNT as u64 + 5),
        Err(LargeViewError::LineOutOfRange { .. })
    ));

    // Select across several 2048-byte read windows, including CRLF and
    // multibyte scalars. Copy must return the exact original slice.
    let boundary = 65_536usize;
    let mut start = boundary - 1500;
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = boundary + 5000;
    while !text.is_char_boundary(end) {
        end += 1;
    }
    assert!(end <= text.len());
    document.select(start as u64..end as u64).unwrap();
    let copied = document.copy_selection().unwrap().unwrap();
    assert_eq!(copied, &text[start..end]);
    assert!(copied.len() > 2048);
    assert!(copied.contains("\r\n"));
    assert!(copied.contains("İstanbul-🦀"));

    // The final line has no newline; copying to EOF must not invent one.
    let last_line_start = text.len() - lines[LINE_COUNT - 1].len();
    document
        .select(last_line_start as u64..text.len() as u64)
        .unwrap();
    assert_eq!(
        document.copy_selection().unwrap().unwrap(),
        lines[LINE_COUNT - 1]
    );

    // A boundary inside a multibyte scalar is rejected without changing the
    // previous selection.
    let inside = text.find('İ').unwrap() + 1;
    let before = document.selection();
    match document.select(inside as u64..(inside + 2) as u64) {
        Err(LargeViewError::InvalidSelectionBoundary { offset }) => {
            assert_eq!(offset, inside as u64);
        }
        other => panic!("expected boundary error, got {other:?}"),
    }
    assert_eq!(document.selection(), before);
}

#[test]
fn t089_bounded_indexing_cancellation_and_stale_viewport_rejected() {
    let scratch = Scratch::new("index-stale");
    let path = scratch.path("bounded.log");
    let mut text = String::new();
    for index in 0..400 {
        text.push_str(&format!("bounded line {index:04} café\r\n"));
    }
    fs::write(&path, text.as_bytes()).unwrap();
    let old_len = text.len() as u64;

    let index_config = LineIndexConfig::default()
        .with_line_stride(4)
        .with_byte_stride(128)
        .with_read_bytes(64)
        .with_max_anchors(8)
        .with_progress_step_bytes(64);
    let config = LargeViewConfig::default()
        .with_window_bytes(128)
        .with_viewport_lines(500)
        .with_overscan_lines(0)
        .with_max_render_line_bytes(1024)
        .with_max_copy_bytes(1024)
        .with_index_step_bytes(64)
        .with_render_index_budget_bytes(512)
        .with_index_config(index_config);
    let mut document = LargeFileDocument::open(&path, config).unwrap();

    // The first render is bounded to 512 bytes and reports that more indexing
    // is needed rather than scanning the whole file.
    match document.render_viewport() {
        Err(LargeViewError::IndexIncomplete {
            needed_line,
            progress,
            budget_bytes,
        }) => {
            assert_eq!(needed_line, 499);
            assert_eq!(budget_bytes, 512);
            assert!(progress.bytes_scanned > 0);
            assert!(progress.bytes_scanned <= 512, "{progress:?}");
            assert!(!progress.complete);
        }
        other => panic!("expected IndexIncomplete, got {other:?}"),
    }

    // Cancellation interrupts an indexing step but keeps committed progress.
    let calls = Cell::new(0usize);
    let error = document
        .index_step_cancellable(Some(1024), || {
            let next = calls.get() + 1;
            calls.set(next);
            next >= 3
        })
        .unwrap_err();
    assert!(error.is_cancelled(), "unexpected error: {error}");
    let partial = document.index_progress();
    assert!(partial.bytes_scanned > 0);
    assert!(!partial.complete);

    // A line jump that needs to finish the index is cancellable too and keeps
    // partial indexing progress.
    let jump_calls = Cell::new(0usize);
    let jump_error = document
        .jump_to_line_cancellable(5, || {
            let next = jump_calls.get() + 1;
            jump_calls.set(next);
            next >= 2
        })
        .unwrap_err();
    assert!(jump_error.is_cancelled(), "unexpected error: {jump_error}");
    assert!(!document.index_progress().complete);
    assert_eq!(document.first_line(), 0);

    let mut rounds = 0usize;
    while !document.index_progress().complete {
        document.index_step(Some(4096)).unwrap();
        rounds += 1;
        assert!(rounds < 1000, "bounded indexing did not finish");
    }
    assert_eq!(document.total_lines(), Some(401));

    let snapshot = document.render_viewport().unwrap();
    assert_eq!(snapshot.total_lines, Some(401));
    assert_eq!(snapshot.lines.len(), 401);
    assert_eq!(snapshot.lines[0].text, "bounded line 0000 café");
    assert_eq!(snapshot.lines[400].text, "");
    document.select(0..7).unwrap();

    // Replace the file after the viewport and selection were cached. Both the
    // cached viewport and the selected byte range must be rejected as stale.
    let replacement = scratch.path("replacement.log");
    fs::write(&replacement, "new-α\r\nsecond\r\n").unwrap();
    fs::rename(&replacement, &path).unwrap();
    let stale_view = document.render_viewport().unwrap_err();
    assert!(stale_view.is_stale(), "unexpected error: {stale_view}");
    let stale_copy = document.copy_selection().unwrap_err();
    assert!(stale_copy.is_stale(), "unexpected error: {stale_copy}");
    assert_eq!(document.file_len(), old_len);

    // Reopen adopts the new file version, clears the old selection and renders
    // only the new content.
    document.reopen().unwrap();
    assert_eq!(document.selection(), None);
    let fresh = document.render_viewport().unwrap();
    assert_eq!(fresh.file_len, 16);
    assert_eq!(fresh.total_lines, Some(3));
    assert_eq!(fresh.lines[0].text, "new-α");
    assert_eq!(fresh.lines[1].text, "second");
    assert_eq!(fresh.lines[2].text, "");
    assert!(!fresh.lines[0].text.contains("bounded"));

    // Truncation of the currently open descriptor version is also rejected
    // instead of serving a cached viewport or stale line span.
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(8)
        .unwrap();
    let truncated = document.render_viewport().unwrap_err();
    assert!(truncated.is_stale(), "unexpected error: {truncated}");
}

#[test]
fn t089_long_line_render_and_copy_budgets() {
    let scratch = Scratch::new("long-line");
    let path = scratch.path("long.txt");
    let unit = "abé🦀";
    let long_len = 2 * 1024 * 1024usize;
    assert_eq!(long_len % unit.len(), 0);
    let repeats = long_len / unit.len();
    let chunk_units = 4096usize;
    let chunk = unit.repeat(chunk_units);
    {
        let mut file = File::create(&path).unwrap();
        let mut written = 0usize;
        while written < repeats {
            let take = chunk_units.min(repeats - written);
            file.write_all(&chunk.as_bytes()[..take * unit.len()])
                .unwrap();
            written += take;
        }
        file.write_all(b"\r\nsecond").unwrap();
        file.sync_all().unwrap();
    }
    let total_len = (long_len + 2 + 6) as u64;
    assert_eq!(fs::metadata(&path).unwrap().len(), total_len);

    let index_config = LineIndexConfig::default()
        .with_line_stride(2)
        .with_byte_stride(64 * 1024)
        .with_read_bytes(4096)
        .with_max_anchors(96)
        .with_progress_step_bytes(32 * 1024);
    let config = LargeViewConfig::default()
        .with_window_bytes(4096)
        .with_viewport_lines(4)
        .with_overscan_lines(0)
        .with_max_render_line_bytes(1024)
        .with_max_copy_bytes(2048)
        .with_index_step_bytes(64 * 1024)
        .with_index_config(index_config);
    let mut document = LargeFileDocument::open(&path, config).unwrap();
    let progress = document.index_to_eof().unwrap();
    assert!(progress.complete);
    assert_eq!(progress.total_bytes, total_len);
    assert_eq!(document.total_lines(), Some(2));
    assert!(
        document.peak_index_memory_bytes() <= 256 * 1024,
        "index peak memory estimate {} bytes",
        document.peak_index_memory_bytes()
    );

    let snapshot = document.render_viewport().unwrap();
    assert_eq!(snapshot.lines.len(), 2);
    let first = &snapshot.lines[0];
    assert_eq!(first.line, 0);
    assert_eq!(first.content_len(), long_len as u64);
    assert!(
        first.truncated,
        "a multi-megabyte line must render truncated"
    );
    assert_eq!(first.text.len(), 1024);
    assert_eq!(first.text, unit.repeat(1024 / unit.len()));
    assert_eq!(snapshot.lines[1].text, "second");
    assert_eq!(snapshot.lines[1].end, total_len); // no invented final newline

    let status = document.status();
    assert!(status.status_text().contains("Read-only large-file viewer"));
    assert!(status.budget_text().contains("render line ≤ 1.0 KiB"));
    assert!(status.budget_text().contains("copy ≤ 2.0 KiB"));

    // Copying inside a bounded line range is exact even though rendering was
    // truncated, while a boundary inside 'é' is rejected.
    let emoji_start = unit.find('🦀').unwrap() as u64;
    document.select(emoji_start..emoji_start + 4).unwrap();
    assert_eq!(document.copy_selection().unwrap(), Some("🦀".to_owned()));
    let e_continuation = 3u64;
    assert!(matches!(
        document.select(e_continuation..e_continuation + 1),
        Err(LargeViewError::InvalidSelectionBoundary { offset }) if offset == e_continuation
    ));
    assert_eq!(document.text_range(0, 2000).unwrap(), unit.repeat(250));

    // A copy over the byte budget is rejected before reading or allocating.
    document.select(0..long_len as u64).unwrap();
    match document.copy_selection() {
        Err(LargeViewError::CopyBudgetExceeded { requested, max }) => {
            assert_eq!(requested, long_len as u64);
            assert_eq!(max, 2048);
        }
        other => panic!("expected copy budget error, got {other:?}"),
    }
    assert!(matches!(
        document.text_range(0, 2049),
        Err(LargeViewError::CopyBudgetExceeded {
            requested: 2049,
            max: 2048,
        })
    ));
}

/// Regression (T091 review): Go to Line past EOF is reported instead of being
/// silently clamped, impossible targets are rejected from the known file size
/// before scanning, pending jumps are validated at EOF, and failures leave the
/// previous location and selection intact.
#[test]
fn t091_navigation_rejects_past_eof_and_keeps_prior_location() {
    let scratch = Scratch::new("nav-eof");
    let path = scratch.path("lines.log");
    const LINE_COUNT: usize = 400;
    let mut text = String::new();
    for index in 0..LINE_COUNT {
        text.push_str(&format!("row-{index:04}-abcdefghij"));
        if index + 1 < LINE_COUNT {
            text.push_str("\r\n");
        }
    }
    fs::write(&path, text.as_bytes()).unwrap();
    let file_len = text.len() as u64;

    let index_config = LineIndexConfig::default()
        .with_line_stride(16)
        .with_byte_stride(256)
        .with_read_bytes(64)
        .with_max_anchors(16)
        .with_progress_step_bytes(64);
    let config = LargeViewConfig::default()
        .with_window_bytes(128)
        .with_viewport_lines(2)
        .with_overscan_lines(0)
        .with_max_render_line_bytes(1024)
        .with_max_copy_bytes(256)
        .with_index_step_bytes(64)
        .with_render_index_budget_bytes(128)
        .with_index_config(index_config);
    let mut document = LargeFileDocument::open(&path, config).unwrap();

    let initial = document.render_viewport().unwrap();
    assert_eq!(initial.first_line, 0);
    assert_eq!(initial.lines[0].text, "row-0000-abcdefghij");
    assert!(!document.index_progress().complete);

    // A line beyond the maximum possible line count for the known byte
    // length is rejected without scanning or moving the viewport.
    let before_reject = document.index_progress();
    let impossible = document.scroll_to_line(file_len + 10).unwrap_err();
    assert!(
        matches!(
            impossible,
            LargeViewError::LineOutOfRange { line, total_lines: 0 }
                if line == file_len + 10
        ),
        "unexpected error: {impossible}"
    );
    assert!(impossible.to_string().contains("outside"));
    assert_eq!(document.first_line(), 0);
    assert_eq!(document.index_progress(), before_reject);
    let impossible_jump = document.jump_to_line(file_len + 10).unwrap_err();
    assert!(
        matches!(
            impossible_jump,
            LargeViewError::LineOutOfRange {
                line,
                total_lines: 0
            } if line == file_len + 10
        ),
        "unexpected error: {impossible_jump}"
    );
    assert_eq!(document.first_line(), 0);
    assert_eq!(document.index_progress(), before_reject);

    // A plausible line that is still past EOF while indexing stays pending...
    let target = 1_000u64;
    assert!(target < file_len);
    let pending = document.scroll_to_line(target).unwrap_err();
    assert!(pending.is_index_incomplete(), "unexpected error: {pending}");
    assert_eq!(document.first_line(), target);
    assert!(!document.index_progress().complete);

    // ...and once indexing reaches EOF it is reported, not clamped, and the
    // previous location is restored.
    document.index_to_eof().unwrap();
    assert_eq!(document.total_lines(), Some(LINE_COUNT as u64));
    let rejected = document.render_viewport().unwrap_err();
    match rejected {
        LargeViewError::LineOutOfRange { line, total_lines } => {
            assert_eq!(line, target);
            assert_eq!(total_lines, LINE_COUNT as u64);
        }
        other => panic!("expected LineOutOfRange, got {other:?}"),
    }
    assert_eq!(document.first_line(), 0);
    let restored = document.render_viewport().unwrap();
    assert_eq!(restored.first_line, 0);
    assert_eq!(restored.lines[0].text, "row-0000-abcdefghij");

    // Complete-index navigation past EOF rejects and leaves the prior line.
    let located = document.scroll_to_line(5).unwrap();
    assert_eq!(located.first_line, 5);
    assert_eq!(located.lines[0].text, "row-0005-abcdefghij");
    let past_end = document.scroll_to_line(LINE_COUNT as u64).unwrap_err();
    match past_end {
        LargeViewError::LineOutOfRange { line, total_lines } => {
            assert_eq!(line, LINE_COUNT as u64);
            assert_eq!(total_lines, LINE_COUNT as u64);
        }
        other => panic!("expected LineOutOfRange, got {other:?}"),
    }
    assert_eq!(document.first_line(), 5);
    assert_eq!(document.render_viewport().unwrap().first_line, 5);

    // Impossible byte ranges are rejected using the known file size without
    // changing the previous selection.
    document.select(0..4).unwrap();
    let before_selection = document.selection();
    let bad_range = document.select(0..file_len + 1).unwrap_err();
    assert!(
        matches!(
            bad_range,
            LargeViewError::InvalidSelectionRange {
                end,
                file_len: len,
                ..
            } if end == file_len + 1 && len == file_len
        ),
        "unexpected error: {bad_range}"
    );
    assert_eq!(document.selection(), before_selection);
    let reversed = document
        .select(std::ops::Range { start: 8, end: 4 })
        .unwrap_err();
    assert!(matches!(
        reversed,
        LargeViewError::InvalidSelectionRange { .. }
    ));
    assert_eq!(document.selection(), before_selection);
}
