use super::*;
use crate::gtk_thread;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t089-gtk-{tag}-{}-{}",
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
fn t089_gtk_viewer_renders_only_viewport_and_copies_exact_text() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("viewer");
        let path = scratch.path("viewer.log");
        const LINE_COUNT: usize = 2000;
        let mut lines = Vec::with_capacity(LINE_COUNT);
        let mut text = String::new();
        for index in 0..LINE_COUNT {
            let line = format!("row-{index:04}-İstanbul-🦀-abcdefghij");
            text.push_str(&line);
            if index + 1 < LINE_COUNT {
                text.push_str("\r\n");
            }
            lines.push(line);
        }
        fs::write(&path, text.as_bytes()).unwrap();
        assert!(text.len() > 64 * 1024);

        let config = LargeViewConfig::default()
            .with_window_bytes(2048)
            .with_viewport_lines(6)
            .with_overscan_lines(2)
            .with_max_render_line_bytes(2048)
            .with_max_copy_bytes(16 * 1024)
            .with_index_step_bytes(256 * 1024)
            .with_render_index_budget_bytes(1024 * 1024);
        let viewer = LargeFileViewer::open_with_config(&path, config).unwrap();
        assert!(viewer.is_read_only());
        assert!(viewer
            .read_only_status()
            .contains("Read-only large-file viewer"));
        assert!(viewer.status_text().contains("Read-only large-file viewer"));
        assert!(viewer.status_text().contains("window 2.0 KiB"));
        assert_eq!(viewer.displayed_line_numbers().lines().count(), 6);

        let initial = viewer.displayed_text();
        assert_eq!(initial, lines[..6].join("\n"));
        let initial_chars = viewer.displayed_buffer_char_count();
        assert!(
            initial_chars < 1024,
            "visible GTK buffer unexpectedly large: {initial_chars} chars"
        );
        assert!(
            initial_chars < text.chars().count() / 10,
            "the GTK buffer must not hold the whole file"
        );

        // Jump near the end: the displayed buffer still contains only the
        // visible lines and the virtual scrollbar reports the real line count.
        viewer.jump_to_line(1995).unwrap();
        let near_end = viewer.displayed_text();
        assert_eq!(near_end, lines[1995..].join("\n"));
        assert_eq!(viewer.displayed_line_numbers().lines().count(), 5);
        assert!(viewer.displayed_buffer_char_count() < 1024);
        let snapshot = viewer.viewport_snapshot().unwrap();
        assert_eq!(snapshot.first_line, 1995);
        assert_eq!(snapshot.total_lines, Some(LINE_COUNT as u64));
        assert!(viewer.index_progress().complete);
        let status = viewer.status();
        assert_eq!(status.total_lines, Some(LINE_COUNT as u64));
        assert_eq!(status.first_line, 1995);
        assert_eq!(status.visible_end_line, LINE_COUNT as u64);
        assert!(viewer.status_text().contains("lines 1996-2000 of 2000"));

        viewer.scroll_lines(-3).unwrap();
        assert_eq!(
            viewer.displayed_text(),
            lines[1992..1998].join("\n"),
            "scrolling replaces only the retained viewport"
        );
        assert_eq!(viewer.displayed_line_numbers().lines().count(), 6);

        // Select across multiple 2048-byte read windows around the 64 KiB
        // boundary and copy exact original bytes (including CRLF and multibyte
        // content), even though the selection is outside the visible viewport.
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
        viewer.select_bytes(start as u64..end as u64).unwrap();
        let copied = viewer.copy_selection().unwrap().unwrap();
        assert_eq!(copied, &text[start..end]);
        assert!(copied.contains("\r\n"));
        assert!(copied.contains("İstanbul-🦀"));
        assert_eq!(viewer.selection_text().unwrap().unwrap(), copied);

        // The highlight becomes clipped when its full file range spans the
        // viewport. Copy must still use the full original selection.
        let selection_line = text[..start].bytes().filter(|byte| *byte == b'\n').count();
        viewer.jump_to_line(selection_line as u64).unwrap();
        let copied = viewer.copy_selection().unwrap().unwrap();
        assert!(
            copied == text[start..end],
            "expected {} exact source bytes, copied {}",
            end - start,
            copied.len()
        );
        assert_eq!(viewer.selection(), Some(start as u64..end as u64));

        // Native visible-buffer selection maps back to original file offsets;
        // copy uses the exact source bytes rather than the normalized display.
        viewer.jump_to_line(0).unwrap();
        let buffer = viewer.text_view().buffer();
        let start_iter = buffer.iter_at_offset(2);
        let end_iter = buffer.iter_at_offset(8);
        buffer.select_range(&start_iter, &end_iter);
        let expected_native: String = lines[0].chars().skip(2).take(6).collect();
        assert_eq!(viewer.copy_selection().unwrap().unwrap(), expected_native);
        assert_eq!(viewer.selection(), Some(2..8));

        // Native selection across the displayed newline restores the original
        // CRLF terminator from the source bytes.
        let line0_chars = lines[0].chars().count();
        let cross_start = buffer.iter_at_offset(0);
        let cross_end = buffer.iter_at_offset((line0_chars + 1 + 3) as i32);
        buffer.select_range(&cross_start, &cross_end);
        let expected_cross = format!("{}\r\n{}", lines[0], &lines[1][..3]);
        assert_eq!(viewer.copy_selection().unwrap().unwrap(), expected_cross);

        // A changed source rejects the cached viewport and clears stale text
        // from the visible buffer instead of silently showing old lines.
        let replacement = scratch.path("replacement.log");
        fs::write(&replacement, "replacement\n").unwrap();
        fs::rename(&replacement, &path).unwrap();
        let error = viewer.refresh().unwrap_err();
        assert!(error.is_stale(), "unexpected error: {error}");
        assert_eq!(viewer.displayed_text(), "");
        assert!(viewer.status_text().contains("source file changed"));
        assert!(viewer.status_text().contains("Read-only large-file viewer"));

        // An explicit reopen recovers from the stale failure with the new file.
        viewer.reopen().unwrap();
        assert_eq!(viewer.displayed_text(), "replacement\n");
        assert!(viewer.selection().is_none());
        assert!(!viewer.status_text().contains("source file changed"));
        assert!(viewer.status_text().contains("Read-only large-file viewer"));
    });
}
