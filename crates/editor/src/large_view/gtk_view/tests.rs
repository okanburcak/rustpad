use super::*;
use crate::gtk_thread;
use rustpad_storage::line_index::LineIndexConfig;
use std::fs::{self, File};
use std::io::Write;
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

/// Regression (T091): a bounded scroll into the unindexed area must never
/// scan the whole file in the input event, and the requested line must be
/// painted as soon as incremental indexing reaches it rather than only after
/// the complete file has been indexed.
#[test]
fn t091_bounded_scroll_into_unindexed_area_renders_before_full_index() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("bounded-scroll");
        let path = scratch.path("bounded.log");
        const LINE_COUNT: usize = 20_000;
        let mut text = String::new();
        for index in 0..LINE_COUNT {
            text.push_str(&format!("line-{index:06}-padding-to-make-it-longer\n"));
        }
        fs::write(&path, text.as_bytes()).unwrap();
        let file_len = text.len() as u64;

        let step = 4 * 1024;
        let config = LargeViewConfig::default()
            .with_window_bytes(4096)
            .with_viewport_lines(5)
            .with_overscan_lines(1)
            .with_index_step_bytes(step)
            .with_render_index_budget_bytes(step);
        let viewer = LargeFileViewer::open_with_config(&path, config).unwrap();
        let before = viewer.index_progress().bytes_scanned;

        // About 10% into the file: far beyond one render budget.
        let target = 2_000u64;
        let error = viewer.scroll_to_line(target).unwrap_err();
        assert!(error.is_index_incomplete(), "unexpected error: {error}");
        let after = viewer.index_progress();
        assert!(
            after.bytes_scanned - before <= 2 * step,
            "one bounded scroll scanned {} bytes",
            after.bytes_scanned - before
        );
        assert!(!after.complete);
        assert!(viewer.has_pending_scroll());
        assert_eq!(viewer.first_line(), target);

        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while viewer.rendered_first_line() != Some(target) {
            assert!(
                std::time::Instant::now() < deadline,
                "pending scroll never rendered (progress {:?})",
                viewer.index_progress()
            );
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let progress = viewer.index_progress();
        assert!(
            !progress.complete && progress.bytes_scanned < file_len,
            "target must render before the whole file is indexed: {progress:?}"
        );
        assert!(!viewer.has_pending_scroll());
        assert!(viewer
            .displayed_text()
            .starts_with(&format!("line-{target:06}-")));
        assert_eq!(viewer.source_version().len, file_len);
        assert_eq!(viewer.file_len(), file_len);
    });
}

/// Regression (T091 fix-02): Cancel must stop the bounded indexing timer, it
/// must stay stopped when the viewer is shown again, the observer must see
/// the Started/Stopped lifecycle, and explicit navigation resumes from the
/// kept progress.
#[test]
fn t091_cancel_indexing_stops_timer_until_navigation_resumes_it() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("cancel-index");
        let path = scratch.path("cancel.log");
        let mut text = String::new();
        for index in 0..40_000 {
            text.push_str(&format!("row-{index:06}-some-padding-text-here\n"));
        }
        fs::write(&path, text.as_bytes()).unwrap();

        let step = 2 * 1024;
        let config = LargeViewConfig::default()
            .with_window_bytes(2048)
            .with_viewport_lines(5)
            .with_index_step_bytes(step)
            .with_render_index_budget_bytes(step);
        let viewer = LargeFileViewer::open_with_config(&path, config).unwrap();
        let events = Rc::new(RefCell::new(Vec::<IndexingEvent>::new()));
        {
            let events = events.clone();
            viewer.set_indexing_observer(Some(Rc::new(move |event: IndexingEvent| {
                events.borrow_mut().push(event);
            })));
        }
        let window = gtk::Window::new();
        window.set_child(Some(viewer.container()));
        window.present();
        let context = glib::MainContext::default();
        for _ in 0..5 {
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(viewer.is_indexing(), "indexing runs after open");
        assert!(!viewer.index_progress().complete);

        assert!(viewer.cancel_indexing());
        assert!(!viewer.is_indexing());
        assert!(viewer.is_indexing_paused());
        assert!(matches!(
            events.borrow().last(),
            Some(IndexingEvent::Stopped(_))
        ));
        assert!(viewer.status_text().contains("indexing cancelled"));
        let frozen = viewer.index_progress().bytes_scanned;
        for _ in 0..20 {
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            viewer.index_progress().bytes_scanned,
            frozen,
            "cancelled indexing must not keep scanning"
        );
        // Hiding and re-showing the viewer does not silently restart it.
        window.set_child(None::<&gtk::Widget>);
        window.set_child(Some(viewer.container()));
        for _ in 0..10 {
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!viewer.is_indexing());
        assert_eq!(viewer.index_progress().bytes_scanned, frozen);
        // A second cancel is a no-op.
        assert!(!viewer.cancel_indexing());

        // Explicit navigation continues from the kept progress.
        let _ = viewer.scroll_lines(1);
        assert!(!viewer.is_indexing_paused());
        assert!(viewer.is_indexing());
        assert!(matches!(
            events.borrow().last(),
            Some(IndexingEvent::Started(_))
        ));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while viewer.index_progress().bytes_scanned <= frozen {
            assert!(
                std::time::Instant::now() < deadline,
                "indexing did not resume"
            );
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(viewer.index_progress().bytes_scanned >= frozen);
        window.destroy();
    });
}

/// Regression (T091 fix-14): the default 40 rendered viewport lines were laid
/// out without a clipping container, so their height became the viewer's
/// minimum height and opening a large file grew the toplevel window (960x680
/// became 960x994 in the benchmark). The viewer must keep its minimum height
/// independent of the rendered lines, keep the painted viewport at its first
/// line, and drive the virtual viewport from wheel input with bounded line
/// scrolls.
#[test]
fn t091_viewer_does_not_impose_rendered_lines_height_and_wheel_scrolls_viewport() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("viewer-height");
        let path = scratch.path("height.log");
        let mut text = String::new();
        for index in 0..2_000 {
            text.push_str(&format!("wheel-{index:05} alpha beta gamma\n"));
        }
        fs::write(&path, text.as_bytes()).unwrap();
        let viewer = LargeFileViewer::open_with_config(&path, LargeViewConfig::default()).unwrap();
        viewer.index_all().unwrap();
        assert_eq!(
            viewer.config().viewport_lines,
            super::super::DEFAULT_VIEWPORT_LINES
        );
        let window = gtk::Window::new();
        window.set_default_size(960, 300);
        window.set_child(Some(viewer.container()));
        window.present();
        let context = glib::MainContext::default();
        for _ in 0..5 {
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(viewer.rendered_first_line(), Some(0));

        let (text_min, _, _, _) = viewer.text_view().measure(gtk::Orientation::Vertical, -1);
        assert!(text_min > 0, "rendered viewport lines have a height");
        let (root_min, _, _, _) = viewer.container().measure(gtk::Orientation::Vertical, 960);
        assert!(
            root_min < text_min,
            "viewer minimum height {root_min} must not include the rendered lines ({text_min})"
        );
        let (window_min, _, _, _) = window.measure(gtk::Orientation::Vertical, 960);
        assert!(
            window_min < text_min,
            "toplevel minimum height {window_min} grew to the rendered lines ({text_min})"
        );

        // The real wheel controller on the clipping scroller drives the
        // virtual viewport (3 lines per step, fractional steps accumulate).
        let controllers = viewer.inner.text_scroller.observe_controllers();
        let wheel = (0..controllers.n_items())
            .filter_map(|index| controllers.item(index))
            .find_map(|item| item.downcast::<gtk::EventControllerScroll>().ok())
            .expect("viewer installs a wheel controller");
        assert_eq!(wheel.propagation_phase(), gtk::PropagationPhase::Capture);
        let handled: bool = wheel.emit_by_name("scroll", &[&0.0f64, &1.0f64]);
        assert!(handled, "vertical wheel input is consumed by the viewer");
        assert_eq!(viewer.first_line(), 3);
        assert_eq!(viewer.rendered_first_line(), Some(3));
        assert!(viewer.displayed_text().starts_with("wheel-00003 "));
        let _: bool = wheel.emit_by_name("scroll", &[&0.0f64, &0.5f64]);
        assert_eq!(viewer.first_line(), 4, "1.5 lines applies one line");
        let _: bool = wheel.emit_by_name("scroll", &[&0.0f64, &(-1.0f64)]);
        assert_eq!(
            viewer.first_line(),
            2,
            "remainder carries into the next step"
        );
        assert_eq!(viewer.rendered_first_line(), Some(2));
        assert!(viewer.displayed_text().starts_with("wheel-00002 "));
        // Wheel past the top is clamped by the bounded scroll.
        for _ in 0..4 {
            let _: bool = wheel.emit_by_name("scroll", &[&0.0f64, &(-1.0f64)]);
        }
        assert_eq!(viewer.first_line(), 0);
        assert_eq!(
            viewer.inner.text_scroller.vadjustment().value(),
            0.0,
            "painted viewport starts at its first line"
        );
        // A Page Down must start after the last fully visible row, even
        // when GTK clips most of the rendered model viewport.
        // The wheel drove several renders synchronously. Let GTK lay out the
        // last visible text before sending the keyboard action.
        for _ in 0..5 {
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let page = viewer.inner.page_lines() as u64;
        assert!(page > 0 && page < viewer.config().viewport_lines as u64);
        let height = viewer.inner.text_scroller.vadjustment().page_size() as i32;
        let last = viewer
            .text_view()
            .buffer()
            .iter_at_line(page as i32 - 1)
            .unwrap();
        let next = viewer
            .text_view()
            .buffer()
            .iter_at_line(page as i32)
            .unwrap();
        let (last_y, last_height) = viewer.text_view().line_yrange(&last);
        let (next_y, next_height) = viewer.text_view().line_yrange(&next);
        assert!(last_y + last_height <= height);
        assert!(next_y + next_height > height);
        assert_eq!(
            viewer.scrollbar().adjustment().page_increment(),
            page as f64
        );
        let response = viewer
            .inner
            .on_key_pressed(gtk::gdk::Key::Page_Down, gtk::gdk::ModifierType::empty());
        assert_eq!(response, glib::Propagation::Stop);
        assert_eq!(viewer.first_line(), page);
        assert!(viewer
            .displayed_text()
            .starts_with(&format!("wheel-{page:05} ")));
        viewer.scroll_pages(-1).unwrap();
        assert_eq!(viewer.first_line(), 0);
        let (window_min, _, _, _) = window.measure(gtk::Orientation::Vertical, 960);
        assert!(window_min < text_min);
        window.destroy();
    });
}

/// Regression (T091 fix-02): the viewer's capture-phase key controller must
/// not steal Ctrl+C or arrow keys from a text field placed in its container.
#[test]
fn t091_viewer_keys_do_not_hijack_a_focused_entry() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("entry-keys");
        let path = scratch.path("keys.log");
        let mut text = String::new();
        for index in 0..200 {
            text.push_str(&format!("line {index}\n"));
        }
        fs::write(&path, text.as_bytes()).unwrap();
        let viewer = LargeFileViewer::open_with_config(
            &path,
            LargeViewConfig::default().with_viewport_lines(5),
        )
        .unwrap();
        let entry = gtk::Entry::new();
        viewer.container().prepend(&entry);
        let window = gtk::Window::new();
        window.set_child(Some(viewer.container()));
        window.present();
        let context = glib::MainContext::default();
        while context.iteration(false) {}
        viewer.select_bytes(0..4).unwrap();
        let _ = entry.grab_focus();
        while context.iteration(false) {}
        assert!(viewer.inner.focus_is_editable());
        let before = viewer.first_line();
        assert!(
            matches!(
                viewer
                    .inner
                    .on_key_pressed(gtk::gdk::Key::Down, gtk::gdk::ModifierType::empty()),
                glib::Propagation::Proceed
            ),
            "Down in the entry belongs to the entry"
        );
        assert!(
            matches!(
                viewer
                    .inner
                    .on_key_pressed(gtk::gdk::Key::c, gtk::gdk::ModifierType::CONTROL_MASK),
                glib::Propagation::Proceed
            ),
            "Ctrl+C in the entry belongs to the entry"
        );
        assert_eq!(viewer.first_line(), before);

        // With focus in the viewer text, the same keys still scroll/copy.
        viewer.focus();
        while context.iteration(false) {}
        assert!(!viewer.inner.focus_is_editable());
        assert!(matches!(
            viewer
                .inner
                .on_key_pressed(gtk::gdk::Key::Down, gtk::gdk::ModifierType::empty()),
            glib::Propagation::Stop
        ));
        assert_eq!(viewer.first_line(), before + 1);
        window.destroy();
    });
}

/// Regression (T091 fix-06): a search jump selects a file range while focus is
/// still in the search entry. GTK collapses a buffer selection when PRIMARY
/// ownership changes, so an unfocused viewer collapse must not discard the
/// model selection used by Find Next/Previous and Copy.
#[test]
fn t091_viewer_selection_survives_primary_clipboard_changes() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("selection-primary");
        let path = scratch.path("selection.log");
        let text = "alpha NEEDLE beta\nsecond line\n";
        fs::write(&path, text.as_bytes()).unwrap();
        let viewer = LargeFileViewer::open_with_config(
            &path,
            LargeViewConfig::default().with_viewport_lines(4),
        )
        .unwrap();

        let entry = gtk::Entry::new();
        viewer.container().prepend(&entry);
        let window = gtk::Window::new();
        window.set_child(Some(viewer.container()));
        window.present();
        let context = glib::MainContext::default();
        for _ in 0..5 {
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let _ = entry.grab_focus();
        while context.iteration(false) {}
        let focused = gtk::prelude::RootExt::focus(&window);
        assert!(
            focused.is_some_and(|widget| {
                widget == *entry.upcast_ref::<gtk::Widget>() || widget.is_ancestor(&entry)
            }),
            "the search field owns focus"
        );
        assert!(viewer.inner.primary_content.borrow().is_none());

        let range = 6u64..12u64;
        viewer.select_bytes(range.clone()).unwrap();
        assert_eq!(viewer.selection(), Some(range.clone()));

        // Another focused editable field owns/changes PRIMARY while the viewer
        // keeps its selection.
        entry.set_text("NEEDLE");
        entry.select_region(0, -1);
        for _ in 0..5 {
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(viewer.selection(), Some(range.clone()));

        // Simulate GTK collapsing the unfocused viewer buffer (as it does on
        // clipboard ownership loss). The model selection must be restored.
        let buffer = viewer.text_view().buffer();
        buffer.place_cursor(&buffer.start_iter());
        for _ in 0..5 {
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(viewer.selection(), Some(range.clone()));
        assert_eq!(viewer.copy_selection().unwrap().unwrap(), "NEEDLE");

        // A remote PRIMARY owner can arrive after focus returns and a new
        // result is painted. Losing PRIMARY must not clear that result.
        viewer.focus();
        while context.iteration(false) {}
        assert!(viewer.text_view().is_focus());
        let clipboard = viewer.text_view().primary_clipboard();
        let published = viewer.inner.primary_content.borrow().clone().unwrap();
        assert_eq!(clipboard.content().as_ref(), Some(&published));
        clipboard.set_text("another clipboard owner");
        while context.iteration(false) {}
        assert_ne!(clipboard.content().as_ref(), Some(&published));
        assert_eq!(viewer.selection(), Some(range.clone()));
        assert_eq!(viewer.copy_selection().unwrap().as_deref(), Some("NEEDLE"));

        // Moving the caret in the focused viewer still clears its selection.
        let buffer = viewer.text_view().buffer();
        buffer.place_cursor(&buffer.start_iter());
        assert_eq!(viewer.selection(), None);
        assert!(clipboard.content().is_some());
        window.destroy();
    });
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

/// Regression (T091 review): native Ctrl+A on the viewer selects the whole
/// original-file byte range (not only the visible buffer), Ctrl+C reports the
/// copy budget in the viewer status, and the search entry keeps native editing.
#[test]
fn t091_native_ctrl_a_routes_viewer_and_search_entry_keeps_editing() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("ctrl-a");
        let path = scratch.path("ctrl-a.log");
        let mut text = String::new();
        for index in 0..120 {
            text.push_str(&format!("line-{index:03}-abcdefghij\r\n"));
        }
        fs::write(&path, text.as_bytes()).unwrap();
        let file_len = text.len() as u64;

        let config = LargeViewConfig::default()
            .with_window_bytes(1024)
            .with_viewport_lines(5)
            .with_overscan_lines(1)
            .with_max_render_line_bytes(512)
            .with_max_copy_bytes(256)
            .with_index_step_bytes(64 * 1024)
            .with_render_index_budget_bytes(1024 * 1024);
        let viewer = LargeFileViewer::open_with_config(&path, config).unwrap();
        let entry = gtk::Entry::new();
        viewer.container().prepend(&entry);
        let window = gtk::Window::new();
        window.set_child(Some(viewer.container()));
        window.present();
        let context = glib::MainContext::default();
        for _ in 0..5 {
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        // Native Ctrl+A on the focused viewer selects all original bytes.
        viewer.focus();
        while context.iteration(false) {}
        assert!(!viewer.inner.focus_is_editable());
        assert!(viewer.text_view().is_focus());
        let full = 0..file_len;
        assert!(matches!(
            viewer
                .inner
                .on_key_pressed(gtk::gdk::Key::a, gtk::gdk::ModifierType::CONTROL_MASK),
            glib::Propagation::Stop
        ));
        assert_eq!(viewer.selection(), Some(full.clone()));
        assert!(
            viewer.displayed_buffer_char_count() < text.chars().count(),
            "Ctrl+A must keep the GTK buffer viewport-bounded"
        );
        assert_eq!(
            viewer.text_view().primary_clipboard().content(),
            *viewer.inner.primary_content.borrow()
        );
        assert!(viewer.inner.primary_content.borrow().is_some());
        let buffer = viewer.text_view().buffer();
        let (sel_start, sel_end) = buffer.selection_bounds().expect("visible selection");
        assert_eq!(
            buffer.text(&sel_start, &sel_end, true).to_string(),
            viewer.displayed_text(),
            "the visible selection mirrors the whole-file model selection"
        );

        // Copying the whole file exceeds the configured budget and reports it.
        assert!(matches!(
            viewer
                .inner
                .on_key_pressed(gtk::gdk::Key::c, gtk::gdk::ModifierType::CONTROL_MASK),
            glib::Propagation::Stop
        ));
        assert!(viewer.status_text().contains("copy budget"));
        assert_eq!(viewer.selection(), Some(full.clone()));

        // With focus in the search entry, Ctrl+A stays the entry's own action
        // and the viewer selection is untouched; the page is not hijacked.
        let _ = entry.grab_focus();
        entry.set_text("needle in entry");
        entry.select_region(0, 0);
        while context.iteration(false) {}
        assert!(viewer.inner.focus_is_editable());
        assert!(matches!(
            viewer
                .inner
                .on_key_pressed(gtk::gdk::Key::a, gtk::gdk::ModifierType::CONTROL_MASK),
            glib::Propagation::Proceed
        ));
        // The native action belongs to the entry's focused inner GtkText.
        let editable = gtk::prelude::GtkWindowExt::focus(&window).expect("entry text has focus");
        assert!(editable
            .activate_action("selection.select-all", None)
            .is_ok());
        assert_eq!(
            entry.selection_bounds(),
            Some((0, "needle in entry".len() as i32))
        );
        assert_eq!(viewer.selection(), Some(full));
        assert_eq!(entry.text().as_str(), "needle in entry");
        // The viewer no longer owns PRIMARY while the search entry is focused;
        // its model selection survives and is restored on refocus.
        assert!(viewer.inner.primary_content.borrow().is_none());
        viewer.focus();
        while context.iteration(false) {}
        assert_eq!(
            viewer.text_view().primary_clipboard().content(),
            *viewer.inner.primary_content.borrow()
        );
        assert!(viewer.inner.primary_content.borrow().is_some());
        assert_eq!(viewer.selection(), Some(0..file_len));
        window.destroy();
    });
}

/// Regression (T091 fix-19): GTK rejects text containing U+0000, so a file
/// with NUL bytes used to leave the viewport blank (line numbers only), break
/// the display-to-file selection map and truncate Copy at the NUL while
/// reporting success. NUL bytes are now painted as U+2400. Selections map
/// through the symbol to exact offsets, and Copy preserves the original bytes.
#[test]
fn t091_live_large_view_nul_bytes_display_select_and_copy_exactly() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("nul-bytes");
        let path = scratch.path("nul.log");
        let text = "head\0tail\r\nsecond\0\0line\nend\n";
        fs::write(&path, text.as_bytes()).unwrap();

        let config = LargeViewConfig::default()
            .with_window_bytes(1024)
            .with_viewport_lines(5)
            .with_overscan_lines(0)
            .with_index_step_bytes(64 * 1024)
            .with_render_index_budget_bytes(1024 * 1024);
        let viewer = LargeFileViewer::open_with_config(&path, config).unwrap();

        // The viewport is painted, with NUL made visible and never inserted.
        let displayed = viewer.displayed_text();
        assert!(
            displayed.starts_with("head\u{2400}tail\nsecond\u{2400}\u{2400}line\nend"),
            "viewport must be painted with visible NUL symbols: {displayed:?}"
        );
        assert!(!displayed.contains('\0'));
        assert_eq!(
            viewer.displayed_line_numbers().lines().count(),
            displayed.split('\n').count(),
            "the final empty document line still has a line number"
        );
        let snapshot = viewer.viewport_snapshot().unwrap();
        assert_eq!(
            snapshot.lines[0].text, "head\0tail",
            "model keeps original bytes"
        );

        // Native selection after the NUL symbols maps to exact file offsets.
        let buffer = viewer.text_view().buffer();
        let line1_char = "head\u{2400}tail\n".chars().count();
        let start = buffer.iter_at_offset((line1_char + 8) as i32);
        let end = buffer.iter_at_offset((line1_char + 12) as i32);
        buffer.select_range(&start, &end);
        assert_eq!(viewer.selection(), Some(19..23));
        assert_eq!(viewer.copy_selection().unwrap().unwrap(), "line");

        // Selection across a NUL line and its CRLF restores original bytes.
        let start = buffer.iter_at_offset(5);
        let end = buffer.iter_at_offset((line1_char + 2) as i32);
        buffer.select_range(&start, &end);
        assert_eq!(viewer.selection(), Some(5..13));
        assert_eq!(viewer.copy_selection().unwrap().unwrap(), "tail\r\nse");

        // Model selection (search hits, Go to Line) paints the right chars.
        viewer.select_bytes(19..23).unwrap();
        let (sel_start, sel_end) = buffer.selection_bounds().expect("visible selection");
        assert_eq!(
            (sel_start.offset(), sel_end.offset()),
            ((line1_char + 8) as i32, (line1_char + 12) as i32)
        );
        assert_eq!(buffer.text(&sel_start, &sel_end, true).as_str(), "line");

        // A selection containing NUL keeps all bytes in the clipboard payload.
        let start = buffer.iter_at_offset(2);
        let end = buffer.iter_at_offset(7);
        buffer.select_range(&start, &end);
        assert_eq!(viewer.selection(), Some(2..7));
        assert_eq!(viewer.selection_text().unwrap().unwrap(), "ad\0ta");
        assert_eq!(viewer.copy_selection().unwrap().as_deref(), Some("ad\0ta"));

        // The standalone Ctrl+C path advertises the same byte-backed format.
        viewer.select_bytes(11..19).unwrap();
        assert!(matches!(
            viewer
                .inner
                .on_key_pressed(gtk::gdk::Key::c, gtk::gdk::ModifierType::CONTROL_MASK),
            glib::Propagation::Stop
        ));
        assert!(viewer
            .text_view()
            .clipboard()
            .formats()
            .mime_types()
            .iter()
            .any(|mime| mime.as_str() == CLIPBOARD_UTF8_MIME));

        // The ordinary text path still works afterwards.
        viewer.select_bytes(0..4).unwrap();
        assert_eq!(viewer.copy_selection().unwrap().unwrap(), "head");
    });
}

/// Regression (T091 review): reload treats bounded indexing as normal progress
/// after replacing the file, while actual reopen errors are still reported.
#[test]
fn t091_gtk_reopen_treats_index_incomplete_as_progress() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("reopen-progress");
        let path = scratch.path("reopen.log");
        fs::write(&path, "old line one\nold line two\n").unwrap();

        let step = 4 * 1024;
        let config = LargeViewConfig::default()
            .with_window_bytes(512)
            .with_viewport_lines(3)
            .with_overscan_lines(0)
            .with_max_render_line_bytes(1024)
            .with_index_step_bytes(step)
            .with_render_index_budget_bytes(256);
        let viewer = LargeFileViewer::open_with_config(&path, config).unwrap();
        let window = gtk::Window::new();
        window.set_child(Some(viewer.container()));
        window.present();
        viewer.focus();
        let context = glib::MainContext::default();
        while context.iteration(false) {}
        viewer.index_all().unwrap();
        assert_eq!(viewer.displayed_text(), "old line one\nold line two\n");
        viewer.select_bytes(0..3).unwrap();
        let clipboard = viewer.text_view().primary_clipboard();
        let old_selection = viewer.inner.primary_content.borrow().clone().unwrap();
        assert_eq!(clipboard.content().as_ref(), Some(&old_selection));

        // The replacement needs several bounded indexing steps before its
        // first viewport can render.
        let mut replacement = String::new();
        for index in 0..400 {
            replacement.push_str(&format!("new-{index:04}-{}\n", "x".repeat(80)));
        }
        let mut file = File::create(&path).unwrap();
        file.write_all(replacement.as_bytes()).unwrap();
        file.sync_all().unwrap();

        viewer
            .reopen()
            .expect("incomplete indexing is normal reopen progress");
        assert!(viewer.selection().is_none());
        assert!(viewer.inner.primary_content.borrow().is_none());
        assert_ne!(clipboard.content().as_ref(), Some(&old_selection));
        assert!(viewer.is_indexing(), "indexing continues in the background");
        assert!(!viewer.index_progress().complete);
        assert!(
            !viewer.status_text().contains("source file changed"),
            "status after reload: {}",
            viewer.status_text()
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while viewer.rendered_first_line() != Some(0)
            || !viewer.displayed_text().starts_with("new-0000-")
        {
            assert!(
                std::time::Instant::now() < deadline,
                "reloaded file never rendered (progress {:?})",
                viewer.index_progress()
            );
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!viewer.displayed_text().contains("old line"));

        // An actual reopen failure is preserved (not mistaken for progress)
        // and does not discard the last good viewport.
        fs::remove_file(&path).unwrap();
        let error = viewer.reopen().unwrap_err();
        assert!(!error.is_index_incomplete(), "unexpected error: {error}");
        let status = viewer.status_text();
        assert!(
            status.contains("No such file")
                || status.contains("os error")
                || status.contains("reopen.log"),
            "actual reopen error must remain visible: {status}"
        );
        assert!(viewer.displayed_text().starts_with("new-0000-"));

        // Recreating the file lets a later reload recover.
        fs::write(&path, "fixed\n").unwrap();
        viewer.reopen().expect("recreated file reopens");
        assert_eq!(viewer.displayed_text(), "fixed\n");
        window.destroy();
    });
}

/// Regression (T091 review): on a giant single-line fixture, a pending jump to
/// a second line is validated at EOF instead of silently clamping, restores
/// the prior line, and reports the invalid line.
#[test]
fn t091_gtk_giant_single_line_navigation_rejects_pending_past_eof() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("giant-single-line");
        let path = scratch.path("giant-line.log");
        let unit = "aé🦀";
        let repeats = (2 * 1024 * 1024) / unit.len();
        let text = unit.repeat(repeats);
        assert!(!text.contains('\n'));
        fs::write(&path, text.as_bytes()).unwrap();
        let file_len = text.len() as u64;

        let index_config = LineIndexConfig::default()
            .with_line_stride(16)
            .with_byte_stride(1024)
            .with_read_bytes(1024)
            .with_max_anchors(64)
            .with_progress_step_bytes(32 * 1024);
        let step = 32 * 1024;
        let config = LargeViewConfig::default()
            .with_window_bytes(1024)
            .with_viewport_lines(3)
            .with_overscan_lines(0)
            .with_max_render_line_bytes(256)
            .with_max_copy_bytes(1024)
            .with_index_step_bytes(step)
            .with_render_index_budget_bytes(64 * 1024)
            .with_index_config(index_config);
        let viewer = LargeFileViewer::open_with_config(&path, config).unwrap();
        assert_eq!(viewer.file_len(), file_len);
        assert!(!viewer.index_progress().complete);

        let pending = viewer.scroll_to_line(1).unwrap_err();
        assert!(pending.is_index_incomplete(), "unexpected error: {pending}");
        assert_eq!(viewer.first_line(), 1);
        assert!(viewer.has_pending_scroll());

        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !viewer.index_progress().complete || viewer.has_pending_scroll() {
            assert!(
                std::time::Instant::now() < deadline,
                "giant line never reached EOF (progress {:?})",
                viewer.index_progress()
            );
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(viewer.first_line(), 0, "prior location restored");
        let status = viewer.status_text();
        assert!(
            status.contains("outside the file") && status.contains("line 2"),
            "pending past-EOF jump must report the invalid line: {status}"
        );
        let displayed = viewer.displayed_text();
        assert!(!displayed.is_empty(), "prior line is painted again");
        assert!(displayed.len() <= 256, "rendered line stays bounded");
        assert!(displayed.starts_with('a'));
        assert!(viewer.displayed_buffer_char_count() < 1024);

        // A direct jump/navigation past the single-line EOF now fails too and
        // leaves the location intact.
        let direct = viewer.scroll_to_line(1).unwrap_err();
        match direct {
            LargeViewError::LineOutOfRange { line, total_lines } => {
                assert_eq!(line, 1);
                assert_eq!(total_lines, 1);
            }
            other => panic!("expected LineOutOfRange, got {other:?}"),
        }
        assert_eq!(viewer.first_line(), 0);
        let jump = viewer.jump_to_line(1).unwrap_err();
        assert!(matches!(jump, LargeViewError::LineOutOfRange { .. }));
        assert_eq!(viewer.first_line(), 0);
    });
}
