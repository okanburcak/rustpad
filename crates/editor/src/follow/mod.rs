//! T061: opt-in read-only log following.
//!
//! The module has two layers:
//!
//! * [`LogFollower`] – a headless, bounded incremental reader for one growing
//!   UTF-8 log. It handles append, rotation (identity change / atomic replace /
//!   rename-and-recreate), truncation, in-place rewrite, and multibyte
//!   characters split across writes. Reads are chunked and cancellable, and
//!   retention is bounded by line and byte limits.
//! * [`FollowMode`] – attaches [`LogFollower`] to a live GtkSourceView and its
//!   scrolled window. It enforces read-only display, polls on the GTK main
//!   thread, offers pause/resume and automatic scroll lock when the user
//!   scrolls up, and releases the watcher immediately on `stop` or drop.
//!
//! Typical use:
//!
//! ```ignore
//! let follow = FollowMode::start(&path, &view, &scrolled)?;
//! follow.pause();
//! follow.resume();
//! follow.stop(); // releases the watcher
//! ```
//!
//! Routing the application's Follow menu action and tab lifecycle to
//! [`FollowMode`] is left to the shell wiring; this module owns the complete
//! follower, read-only guard and GTK scroll tracking.

mod live;
mod stream;

pub use live::{FollowMode, POLL_INTERVAL};
pub use stream::{
    FollowError, FollowResetReason, FollowUpdate, LogFollower, RetainLimits, DEFAULT_MAX_BYTES,
    DEFAULT_MAX_LINES, READ_CHUNK,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A small end-to-end check that the root re-exports point at the working
    /// implementations and that a temporary log can be followed from the
    /// module's public surface.
    #[test]
    fn t061_public_module_follows_appended_rotated_and_truncated_log() {
        let dir = std::env::temp_dir().join(format!(
            "rustpad-t061-root-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("root.log");
        fs::write(&path, "a\n").unwrap();

        let mut follower = LogFollower::open(&path).unwrap();
        fs::write(&path, "a\nb\n").unwrap();
        let update = follower.poll().unwrap().expect("append");
        assert_eq!(update.appended(), "b\n");
        assert_eq!(follower.text(), "a\nb\n");

        fs::write(&path, "a\nb\nc\n").unwrap();
        assert_eq!(follower.poll().unwrap().unwrap().appended(), "c\n");
        assert_eq!(follower.text().lines().collect::<Vec<_>>(), ["a", "b", "c"]);

        fs::rename(&path, dir.join("root.log.1")).unwrap();
        fs::write(&path, "new\n").unwrap();
        let update = follower.poll().unwrap().expect("rotation");
        assert_eq!(update.reason(), Some(FollowResetReason::Rotation));
        assert_eq!(follower.text(), "new\n");

        fs::write(&path, "t\n").unwrap();
        let update = follower.poll().unwrap().expect("truncation");
        assert_eq!(update.reason(), Some(FollowResetReason::Truncation));
        assert_eq!(follower.text(), "t\n");

        let _ = fs::remove_dir_all(&dir);
    }
}
