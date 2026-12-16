//! Opt-in read-only follow mode for a live GtkSourceView (T061).
//!
//! [`FollowMode`] attaches a [`LogFollower`] to a view and its scrolled window.
//! It makes the view read-only, polls the file on the GTK main thread, and
//! applies only the changed text range so repeated updates never duplicate
//! lines. The watcher remains alive while paused or scroll-locked and is
//! dropped immediately by [`FollowMode::stop`] (or when the handle is dropped).
//!
//! Controls:
//!
//! * [`FollowMode::pause`] freezes the displayed text while the bounded
//!   follower keeps track of the file.
//! * [`FollowMode::resume`] applies the latest bounded snapshot and re-enables
//!   auto-scroll to the end.
//! * Scrolling up with the vertical adjustment automatically enables
//!   [`FollowMode::scroll_lock`], which stops auto-scroll while still updating
//!   the text in place. Scrolling back to the bottom releases the lock unless
//!   the user explicitly paused.
//! * [`FollowMode::stop`] releases the watcher and restores the view's previous
//!   editable/cursor state.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use rustpad_contracts::byte_to_char;

use super::stream::{FollowError, LogFollower, RetainLimits};

/// How often the live follow timer polls the watched file.
pub const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Read-only live follower handle. Clones share the same watcher and state.
#[derive(Clone)]
pub struct FollowMode {
    inner: Rc<FollowInner>,
}

struct FollowInner {
    path: PathBuf,
    view: sourceview5::View,
    adjustment: gtk::Adjustment,
    follower: RefCell<Option<LogFollower>>,
    running: Cell<bool>,
    paused: Cell<bool>,
    scroll_locked: Cell<bool>,
    applying: Cell<bool>,
    last_value: Cell<f64>,
    prior_editable: Cell<bool>,
    prior_cursor_visible: Cell<bool>,
    handlers: RefCell<Vec<glib::SignalHandlerId>>,
    last_error: RefCell<Option<String>>,
}

impl std::fmt::Debug for FollowMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FollowMode")
            .field("path", &self.inner.path)
            .field("following", &self.inner.running.get())
            .field("paused", &self.inner.paused.get())
            .field("scroll_locked", &self.inner.scroll_locked.get())
            .finish()
    }
}

impl FollowMode {
    /// Start following `path` in `view`, using `scrolled` to observe scrolling.
    /// Requires an initialised GTK main thread. A missing file is allowed and
    /// is picked up when it appears.
    pub fn start(
        path: impl AsRef<Path>,
        view: &sourceview5::View,
        scrolled: &gtk::ScrolledWindow,
    ) -> Result<Self, FollowError> {
        Self::start_with_options(path, view, scrolled, RetainLimits::default(), POLL_INTERVAL)
    }

    /// Start following with explicit bounded retention limits.
    pub fn start_with_limits(
        path: impl AsRef<Path>,
        view: &sourceview5::View,
        scrolled: &gtk::ScrolledWindow,
        limits: RetainLimits,
    ) -> Result<Self, FollowError> {
        Self::start_with_options(path, view, scrolled, limits, POLL_INTERVAL)
    }

    /// Full constructor with explicit retention limits and polling interval.
    pub fn start_with_options(
        path: impl AsRef<Path>,
        view: &sourceview5::View,
        scrolled: &gtk::ScrolledWindow,
        limits: RetainLimits,
        interval: Duration,
    ) -> Result<Self, FollowError> {
        let path = path.as_ref().to_path_buf();
        let follower = LogFollower::open_with_limits(&path, limits)?;
        let initial = follower.text().to_owned();
        let adjustment = scrolled.vadjustment();
        let prior_editable = view.is_editable();
        let prior_cursor_visible = view.is_cursor_visible();
        view.set_editable(false);
        view.set_cursor_visible(false);

        let inner = Rc::new(FollowInner {
            path,
            view: view.clone(),
            adjustment,
            follower: RefCell::new(Some(follower)),
            running: Cell::new(true),
            paused: Cell::new(false),
            scroll_locked: Cell::new(false),
            applying: Cell::new(false),
            last_value: Cell::new(0.0),
            prior_editable: Cell::new(prior_editable),
            prior_cursor_visible: Cell::new(prior_cursor_visible),
            handlers: RefCell::new(Vec::new()),
            last_error: RefCell::new(None),
        });

        inner.set_initial_text(&initial);
        inner.scroll_to_end();

        // Scrolling up pauses auto-scroll; scrolling back to the bottom
        // resumes it unless the user explicitly paused.
        let weak = Rc::downgrade(&inner);
        let value_handler = inner.adjustment.connect_value_changed(move |adjustment| {
            if let Some(inner) = weak.upgrade() {
                inner.on_value_changed(adjustment);
            }
        });
        // The layout grows asynchronously after buffer changes. Whenever the
        // adjustment's bounds change while auto-scroll is active, stay at the
        // end. (`changed` covers upper/page-size updates, not value changes.)
        let weak = Rc::downgrade(&inner);
        let bounds_handler = inner.adjustment.connect_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                if !inner.applying.get() && inner.auto_scroll_enabled() {
                    inner.scroll_to_end();
                }
            }
        });
        inner.handlers.borrow_mut().push(value_handler);
        inner.handlers.borrow_mut().push(bounds_handler);

        let weak = Rc::downgrade(&inner);
        let _ = glib::timeout_add_local(interval, move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !inner.running.get() {
                return glib::ControlFlow::Break;
            }
            if let Err(error) = inner.tick() {
                *inner.last_error.borrow_mut() = Some(error.to_string());
            }
            if inner.running.get() {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });

        Ok(Self { inner })
    }

    /// Convenience constructor for an [`crate::split::EditorPane`].
    pub fn start_with_pane(
        path: impl AsRef<Path>,
        pane: &crate::split::EditorPane,
    ) -> Result<Self, FollowError> {
        Self::start(path, pane.view(), pane.scrolled_window())
    }

    /// Convenience constructor for an engine's view and a scrolled window.
    pub fn start_with_engine(
        path: impl AsRef<Path>,
        engine: &crate::SourceEngine,
        scrolled: &gtk::ScrolledWindow,
    ) -> Result<Self, FollowError> {
        Self::start(path, engine.view(), scrolled)
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    pub fn view(&self) -> sourceview5::View {
        self.inner.view.clone()
    }

    /// True until [`FollowMode::stop`] is called or the handle is dropped.
    pub fn is_following(&self) -> bool {
        self.inner.running.get() && self.inner.follower.borrow().is_some()
    }

    /// The bounded snapshot currently held by the watcher, even when paused.
    pub fn retained_text(&self) -> String {
        self.inner
            .follower
            .borrow()
            .as_ref()
            .map_or_else(String::new, |follower| follower.text().to_owned())
    }

    /// Text currently displayed in the read-only view.
    pub fn displayed_text(&self) -> String {
        self.inner.buffer_text()
    }

    /// Last polling error, if the timer observed one.
    pub fn last_error(&self) -> Option<String> {
        self.inner.last_error.borrow().clone()
    }

    /// Freeze displayed updates while the watcher keeps its bounded snapshot.
    pub fn pause(&self) {
        if self.inner.running.get() {
            self.inner.paused.set(true);
        }
    }

    /// Apply the latest snapshot and re-enable auto-scroll.
    pub fn resume(&self) {
        if !self.inner.running.get() {
            return;
        }
        self.inner.paused.set(false);
        self.inner.scroll_locked.set(false);
        let _ = self.inner.tick();
        self.inner.apply_latest();
    }

    pub fn is_paused(&self) -> bool {
        self.inner.paused.get()
    }

    /// Enable or release the scroll lock without an explicit pause.
    pub fn set_scroll_lock(&self, locked: bool) {
        if !self.inner.running.get() {
            return;
        }
        self.inner.scroll_locked.set(locked);
        if !locked && !self.inner.paused.get() {
            self.inner.apply_latest();
            self.inner.scroll_to_end();
        }
    }

    pub fn scroll_lock(&self) -> bool {
        self.inner.scroll_locked.get()
    }

    /// Alias used by callers naming the lock state explicitly.
    pub fn is_scroll_locked(&self) -> bool {
        self.inner.scroll_locked.get()
    }

    /// True when neither paused nor scroll-locked and the watcher is running.
    pub fn auto_scroll_enabled(&self) -> bool {
        self.inner.auto_scroll_enabled()
    }

    /// Poll the file immediately and apply any update. Returns true when the
    /// retained model changed. This is also what the timer calls.
    pub fn tick(&self) -> Result<bool, FollowError> {
        self.inner.tick()
    }

    /// Stop following, release the watcher and restore the view state. The
    /// displayed text stays in the buffer. Returns false if already stopped.
    pub fn stop(&self) -> bool {
        self.inner.release()
    }
}

impl FollowInner {
    fn auto_scroll_enabled(&self) -> bool {
        self.running.get() && !self.paused.get() && !self.scroll_locked.get()
    }

    fn buffer_text(&self) -> String {
        let buffer = self.view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .to_string()
    }

    fn set_initial_text(&self, text: &str) {
        let buffer = self.view.buffer();
        self.applying.set(true);
        buffer.begin_irreversible_action();
        buffer.set_text(text);
        buffer.end_irreversible_action();
        buffer.set_modified(false);
        self.applying.set(false);
    }

    fn tick(&self) -> Result<bool, FollowError> {
        if !self.running.get() {
            return Ok(false);
        }
        let update = {
            let mut slot = self.follower.borrow_mut();
            let Some(follower) = slot.as_mut() else {
                return Ok(false);
            };
            follower.poll()?
        };
        if !self.running.get() {
            return Ok(false);
        }
        let Some(update) = update else {
            return Ok(false);
        };
        if self.paused.get() {
            // The watcher stayed current; resume will apply the latest snapshot.
            return Ok(true);
        }
        let auto_scroll = !self.scroll_locked.get();
        Ok(self.render_text(update.text(), auto_scroll))
    }

    fn apply_latest(&self) -> bool {
        let text = {
            let slot = self.follower.borrow();
            match slot.as_ref() {
                Some(follower) => follower.text().to_owned(),
                None => return false,
            }
        };
        let auto_scroll = self.auto_scroll_enabled();
        self.render_text(&text, auto_scroll)
    }

    /// Render `new_text` by replacing only the changed byte range. Returns true
    /// when the buffer changed. This keeps scroll position stable for locked
    /// views and avoids rewriting (or duplicating) unchanged lines.
    fn render_text(&self, new_text: &str, auto_scroll: bool) -> bool {
        let buffer = self.view.buffer();
        let old_text = self.buffer_text();
        if old_text == new_text {
            if auto_scroll {
                self.scroll_to_end();
            }
            return false;
        }

        let mut prefix = old_text
            .as_bytes()
            .iter()
            .zip(new_text.as_bytes())
            .take_while(|(a, b)| a == b)
            .count();
        while prefix > 0
            && (!old_text.is_char_boundary(prefix) || !new_text.is_char_boundary(prefix))
        {
            prefix -= 1;
        }

        let mut suffix = 0_usize;
        let old_remaining = old_text.len() - prefix;
        let new_remaining = new_text.len() - prefix;
        while suffix < old_remaining && suffix < new_remaining {
            let old_byte = old_text.as_bytes()[old_text.len() - 1 - suffix];
            let new_byte = new_text.as_bytes()[new_text.len() - 1 - suffix];
            if old_byte != new_byte {
                break;
            }
            suffix += 1;
        }
        while suffix > 0
            && (!old_text.is_char_boundary(old_text.len() - suffix)
                || !new_text.is_char_boundary(new_text.len() - suffix))
        {
            suffix -= 1;
        }

        let old_end = old_text.len() - suffix;
        let new_end = new_text.len() - suffix;
        let start_char = byte_to_char(&old_text, prefix).unwrap_or(0);
        let end_char = byte_to_char(&old_text, old_end).unwrap_or(start_char);
        let insertion = &new_text[prefix..new_end];
        let preserved_value = if auto_scroll {
            None
        } else {
            Some(self.adjustment.value())
        };

        let delete_range = if end_char > start_char {
            match (i32::try_from(start_char), i32::try_from(end_char)) {
                (Ok(first), Ok(last)) => Some((first, last)),
                _ => None,
            }
        } else {
            None
        };
        let insert_offset = if insertion.is_empty() {
            None
        } else {
            i32::try_from(start_char).ok()
        };

        self.applying.set(true);
        buffer.begin_irreversible_action();
        if let Some((first, last)) = delete_range {
            let mut start = buffer.iter_at_offset(first);
            let mut end = buffer.iter_at_offset(last);
            buffer.delete(&mut start, &mut end);
        }
        if let Some(offset) = insert_offset {
            let mut at = buffer.iter_at_offset(offset);
            buffer.insert(&mut at, insertion);
        }
        buffer.end_irreversible_action();
        buffer.set_modified(false);
        self.applying.set(false);

        if let Some(value) = preserved_value {
            let lower = self.adjustment.lower();
            let max = (self.adjustment.upper() - self.adjustment.page_size()).max(lower);
            self.applying.set(true);
            self.adjustment.set_value(value.clamp(lower, max));
            self.applying.set(false);
            self.last_value.set(self.adjustment.value());
        } else if auto_scroll {
            self.scroll_to_end();
        }
        true
    }

    fn scroll_to_end(&self) {
        let adjustment = &self.adjustment;
        let lower = adjustment.lower();
        let max = (adjustment.upper() - adjustment.page_size()).max(lower);
        self.applying.set(true);
        if (adjustment.value() - max).abs() > 0.01 {
            adjustment.set_value(max);
        }
        self.applying.set(false);
        self.last_value.set(adjustment.value());
    }

    fn on_value_changed(&self, adjustment: &gtk::Adjustment) {
        let value = adjustment.value();
        let lower = adjustment.lower();
        let max = (adjustment.upper() - adjustment.page_size()).max(lower);
        let at_bottom = max <= lower + 0.5 || value >= max - 1.0;

        if self.applying.get() {
            self.last_value.set(value);
            return;
        }
        let previous = self.last_value.get();
        if !self.paused.get() {
            if !at_bottom && value + 0.5 < previous {
                // The user scrolled up: lock auto-scroll.
                self.scroll_locked.set(true);
            } else if at_bottom && self.scroll_locked.get() {
                // Back at the bottom: release the lock and catch up/scroll.
                self.scroll_locked.set(false);
                self.apply_latest();
                self.scroll_to_end();
            }
        }
        self.last_value.set(value);
    }

    fn release(&self) -> bool {
        self.release_inner()
    }
}

impl Drop for FollowInner {
    fn drop(&mut self) {
        self.release_inner();
    }
}

impl FollowInner {
    fn release_inner(&self) -> bool {
        if !self.running.replace(false) {
            return false;
        }
        for handler in self.handlers.borrow_mut().drain(..) {
            self.adjustment.disconnect(handler);
        }
        self.follower.borrow_mut().take();
        self.view.set_editable(self.prior_editable.get());
        self.view
            .set_cursor_visible(self.prior_cursor_visible.get());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gtk_thread;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t061-live-{tag}-{}-{}",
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

    fn pump() {
        let context = gtk::glib::MainContext::default();
        for _ in 0..8 {
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn pump_for(duration: Duration) {
        let context = gtk::glib::MainContext::default();
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let context = gtk::glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !condition() && Instant::now() < deadline {
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn append(path: &Path, text: &str) {
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file.sync_all().unwrap();
        drop(file);
    }

    fn make_window(engine: &crate::SourceEngine, scrolled: &gtk::ScrolledWindow) -> gtk::Window {
        let window = gtk::Window::builder()
            .title("RustPad follow test")
            .default_width(520)
            .default_height(220)
            .child(scrolled)
            .build();
        window.present();
        pump();
        let _ = engine;
        window
    }

    #[test]
    fn t061_follow_is_read_only_pauses_on_scroll_and_releases_watcher() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("control");
            let path = scratch.path("grow.log");
            let initial: String = (0..180)
                .map(|i| format!("line {i:03} padding padding padding\n"))
                .collect();
            fs::write(&path, &initial).unwrap();

            let engine = crate::SourceEngine::new();
            let view = engine.view().clone();
            let scrolled = gtk::ScrolledWindow::new();
            scrolled.set_child(Some(&view));
            let window = make_window(&engine, &scrolled);

            // Use a long timer interval so the explicit tick() calls below are
            // deterministic; timer-driven polling has its own focused test.
            let mode = FollowMode::start_with_options(
                &path,
                &view,
                &scrolled,
                RetainLimits::default(),
                Duration::from_secs(30),
            )
            .unwrap();
            assert!(mode.is_following());
            assert!(!view.is_editable(), "follow mode must be read-only");
            assert!(!view.is_cursor_visible());
            assert!(!engine.buffer().is_modified());
            assert!(
                !engine.buffer().can_undo(),
                "follow display is not undoable"
            );
            assert_eq!(mode.displayed_text(), initial);

            let adjustment = scrolled.vadjustment();
            let max_value =
                || (adjustment.upper() - adjustment.page_size()).max(adjustment.lower());
            wait_until(|| adjustment.upper() > adjustment.page_size());
            mode.inner.scroll_to_end();
            pump();
            assert!(
                adjustment.value() >= max_value() - 1.0,
                "follow starts at the bottom ({} vs {})",
                adjustment.value(),
                max_value()
            );
            assert!(mode.auto_scroll_enabled());

            // Append: appears once and keeps auto-scrolling.
            append(&path, "appended one\n");
            assert!(mode.tick().unwrap());
            pump();
            assert_eq!(
                mode.displayed_text()
                    .lines()
                    .filter(|line| *line == "appended one")
                    .count(),
                1
            );
            assert_eq!(mode.displayed_text(), format!("{initial}appended one\n"));
            assert!(adjustment.value() >= max_value() - 1.0);

            // Scrolling up pauses auto-scroll while updates still arrive.
            let target = (max_value() * 0.25).max(1.0);
            assert!(target < max_value() - 1.0);
            adjustment.set_value(target);
            pump();
            assert!(mode.scroll_lock(), "scrolling up must lock auto-scroll");
            assert!(mode.is_scroll_locked());
            assert!(!mode.auto_scroll_enabled());
            let before = adjustment.value();

            append(&path, "appended while locked\n");
            assert!(mode.tick().unwrap());
            pump();
            assert_eq!(
                mode.displayed_text()
                    .lines()
                    .filter(|line| *line == "appended while locked")
                    .count(),
                1,
                "locked view still updates once without duplicates"
            );
            assert!(!mode.displayed_text().contains('\u{FFFD}'));
            assert!(
                adjustment.value() < max_value() - 1.0,
                "locked view must not jump to the bottom"
            );
            assert!(
                (adjustment.value() - before).abs() < 30.0,
                "scroll position drift while locked: {} vs {}",
                adjustment.value(),
                before
            );

            // Scrolling back to the bottom releases the lock.
            adjustment.set_value(max_value());
            pump();
            assert!(!mode.scroll_lock());
            assert!(mode.auto_scroll_enabled());

            append(&path, "appended three\n");
            assert!(mode.tick().unwrap());
            pump();
            assert!(adjustment.value() >= max_value() - 1.0);

            // Explicit pause freezes the display but keeps the bounded model.
            mode.pause();
            assert!(mode.is_paused());
            assert!(!mode.auto_scroll_enabled());
            append(&path, "held while paused\n");
            assert!(mode.tick().unwrap());
            pump();
            assert!(!mode.displayed_text().contains("held while paused"));
            assert!(mode.retained_text().contains("held while paused"));

            mode.resume();
            pump();
            assert!(!mode.is_paused());
            assert!(mode.auto_scroll_enabled());
            assert_eq!(
                mode.displayed_text()
                    .lines()
                    .filter(|line| *line == "held while paused")
                    .count(),
                1
            );
            assert!(adjustment.value() >= max_value() - 1.0);

            // Stopping releases the watcher and restores editability.
            assert!(mode.stop());
            assert!(!mode.is_following());
            assert!(
                mode.inner.follower.borrow().is_none(),
                "stop must drop the file watcher"
            );
            assert!(view.is_editable(), "previous editability restored");
            let frozen = mode.displayed_text();
            append(&path, "after stop\n");
            assert!(!mode.tick().unwrap());
            pump_for(Duration::from_millis(150));
            assert_eq!(mode.displayed_text(), frozen);
            assert!(!frozen.contains("after stop"));
            assert!(!mode.stop(), "second stop is a no-op");
            window.destroy();
        });
    }

    #[test]
    fn t061_timer_follows_rotation_and_stops_releasing_watcher() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("timer");
            let path = scratch.path("timed.log");
            fs::write(&path, "first\nsecond\n").unwrap();

            let engine = crate::SourceEngine::new();
            let view = engine.view().clone();
            let scrolled = gtk::ScrolledWindow::new();
            scrolled.set_child(Some(&view));
            let window = make_window(&engine, &scrolled);

            let mode = FollowMode::start_with_options(
                &path,
                &view,
                &scrolled,
                RetainLimits::new(20, 4096),
                Duration::from_millis(10),
            )
            .unwrap();
            assert_eq!(mode.displayed_text(), "first\nsecond\n");

            append(&path, "timer append 🦀\n");
            wait_until(|| mode.displayed_text().contains("timer append 🦀"));
            assert_eq!(mode.displayed_text(), "first\nsecond\ntimer append 🦀\n");
            assert_eq!(
                mode.displayed_text()
                    .lines()
                    .filter(|line| *line == "timer append 🦀")
                    .count(),
                1
            );
            assert!(!mode.displayed_text().contains('\u{FFFD}'));

            // Rotate while the timer is running: old content disappears.
            fs::rename(&path, scratch.path("timed.log.1")).unwrap();
            fs::write(&path, "rotated\n").unwrap();
            wait_until(|| mode.displayed_text() == "rotated\n");
            assert_eq!(mode.displayed_text(), "rotated\n");

            mode.stop();
            assert!(!mode.is_following());
            assert!(mode.inner.follower.borrow().is_none());
            append(&path, "ignored after stop\n");
            pump_for(Duration::from_millis(120));
            assert_eq!(mode.displayed_text(), "rotated\n");
            window.destroy();
        });
    }
}
