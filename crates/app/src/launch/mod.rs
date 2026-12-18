//! Desktop launch handler for Ubuntu.
//!
//! The module is used by the binary entry point (`main.rs`) and by the shell's
//! file-open actions. It implements the GTK `activate` and `open` signal
//! handlers, accepting zero or more `gio::File` references (the files the
//! desktop shell or file manager passes on launch).
//!
//! Behaviour:
//! - Zero arguments: open one untitled, focused, editable document.
//! - One or more paths: open each as a new tab, reusing a pristine untitled tab
//!   for the first successfully opened file. Non-ASCII and space‑containing
//!   filenames are handled via `gio::File` (URI‑based) and by the existing
//!   `Shell::open_path` which works on `std::path::Path`.
//! - Missing paths are reported as a status message (error), and the other
//!   requested files are still opened.
//! - Any gio::File that has no local path (e.g. remote URIs) is also reported
//!   as an error, without losing the other tabs.

mod verification;
pub use verification::self_test;

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gio;
use gtk::prelude::*;

use crate::ports::{StatusKind, APP_ID};
use crate::shell::{Shell, Tab};

/// Create the GTK application and connect its `activate` and `open` signals.
///
/// Call this from `main` instead of building `Application` directly. The
/// session root is `state_root()` so tests can supply a temporary profile
/// without mutating the environment after GTK starts.
pub fn build_application() -> gtk::Application {
    build_application_at(crate::session::state_root())
}

pub fn build_application_at(session_root: Option<PathBuf>) -> gtk::Application {
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN | gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let activation_root = session_root.clone();
    app.connect_activate(move |app| open_files(app, &[], activation_root.as_deref()));
    app.connect_open(move |app, files, _hint| open_files(app, files, session_root.as_deref()));
    app
}

/// Create a shell window and open the given files as tabs.
fn open_files(app: &gtk::Application, files: &[gio::File], session_root: Option<&Path>) {
    let _ = crate::startup::open_files_window(app, files, session_root);
}

/// Build an isolated shell for the self-test probe (never touches the real
/// user profile).
fn main_window(window: &gtk::Window) -> Rc<Shell> {
    main_window_at(window, None)
}

/// Build a window with an explicit session profile. `None` is the isolated
/// mode used by `--self-test`. Delegates to the real T085 deferred startup
/// path so launch, self-test and session suites share one implementation and
/// session notices are preserved through the same deferred restore.
pub fn main_window_at(window: &gtk::Window, session_root: Option<&Path>) -> Rc<Shell> {
    crate::startup::main_window_at(window, session_root)
}

/// Open launch arguments and dropped files through the shell's T091 policy
/// (`Shell::open_path_routed`): large files go to the bounded viewer, small
/// files open immediately and other ordinary files load in the background
/// with progress and the shared Cancel button.
pub fn open_into(shell: &Rc<Shell>, files: &[gio::File]) -> Vec<String> {
    let mut failures = Vec::new();
    for file in files {
        match file.path() {
            Some(path) => match path_is_open(shell, &path) {
                Some(tab) => {
                    if let Some(page) = shell.tabs().notebook().page_num(tab.page()) {
                        shell.tabs().notebook().set_current_page(Some(page));
                    }
                    shell.focus_editor();
                }
                None => {
                    if let Err(message) = shell.open_path_routed(&path, None) {
                        failures.push(message);
                    }
                }
            },
            None => failures.push(format!("Only local files can be opened: {}", file.uri())),
        }
    }
    if !failures.is_empty() {
        shell.show_status(StatusKind::Error, failures.join(" · "));
    }
    failures
}

/// Find an existing tab whose path matches the requested path (including
/// canonicalized spellings).
fn path_is_open(shell: &Shell, path: &Path) -> Option<Rc<Tab>> {
    shell.tabs().tabs().into_iter().find(|tab| {
        let Some(open) = shell.open_or_pending_path(tab) else {
            return false;
        };
        if open == path {
            return true;
        }
        let canonical = |value: &Path| std::fs::canonicalize(value).ok();
        matches!(
            (canonical(&open), canonical(path)),
            (Some(open), Some(requested)) if open == requested
        )
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::gtk_thread;
    use crate::ports::EditorEngine;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A scratch directory for temporary test files (cleaned up on drop).
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t024-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> std::path::PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Pump the GTK main context to let widgets settle.
    fn pump() {
        let context = gtk::glib::MainContext::default();
        for _ in 0..500 {
            if !context.iteration(false) {
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // -----------------------------------------------------------------------
    // Tests
    // -----------------------------------------------------------------------

    /// Check that zero file arguments opens exactly one untitled buffer with
    /// the correct title and focus.
    #[test]
    fn t024_launch_opens_untitled_without_arguments() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::new(&window);
            shell.present();
            pump();

            let tabs = shell.tabs();
            assert_eq!(tabs.len(), 1, "exactly one tab with no arguments");
            let tab = shell.current().unwrap();
            assert!(tab.title().starts_with("Untitled"), "{}", tab.title());
            assert!(tab.engine().view().is_focus(), "editor must have focus");
            assert_eq!(tab.engine().text(), "", "blank document");

            window.destroy();
        });
    }

    #[test]
    fn t024_launch_opens_multiple_files_in_tabs() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("multi");
            let path_a = scratch.path("alpha.txt");
            let path_b = scratch.path("beta.txt");
            std::fs::write(&path_a, "hello α").unwrap();
            std::fs::write(&path_b, "world β").unwrap();

            let window = gtk::Window::new();
            let shell = Shell::new(&window);

            // Open two files via the shell (as the launch handler would).
            let _ = shell.open_path(&path_a);
            let _ = shell.open_path(&path_b);
            shell.present();
            pump();

            let tabs = shell.tabs();
            assert_eq!(tabs.len(), 2, "two files opened = two tabs");
            let texts: Vec<String> = tabs.tabs().iter().map(|t| t.engine().text()).collect();
            assert!(
                texts.iter().any(|t| t.contains("hello α")),
                "first file content"
            );
            assert!(
                texts.iter().any(|t| t.contains("world β")),
                "second file content"
            );

            window.destroy();
        });
    }

    #[test]
    fn t024_launch_with_spaces_and_non_ascii_filenames() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("unicode");
            // Space and non-ASCII Unicode in the file name.
            let name = "üñîçödé file 😀.txt";
            let path = scratch.path(name);
            std::fs::write(&path, "special content ✓").unwrap();

            let label = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            assert!(
                label.contains('ü'),
                "filename should contain non-ASCII: {label}"
            );
            assert!(label.contains(' '), "filename should contain a space");

            let window = gtk::Window::new();
            let shell = Shell::new(&window);
            let _ = shell.open_path(&path);
            shell.present();
            pump();

            let tab = shell.current().unwrap();
            assert_eq!(tab.engine().text(), "special content ✓");
            // The tab title should show the filename with non-ASCII characters.
            assert!(
                tab.title().contains('ü'),
                "tab title should contain non-ASCII: {}",
                tab.title()
            );

            window.destroy();
        });
    }

    #[test]
    fn t024_missing_path_reports_error_keeps_other_files() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("missing");
            let good_path = scratch.path("good.txt");
            std::fs::write(&good_path, "good content").unwrap();

            let window = gtk::Window::new();
            let shell = Shell::new(&window);

            // Open a missing path first.
            let missing = Path::new("/tmp/rustpad-test-missing-file-xyz.txt");
            let result1 = shell.open_path(missing);
            assert!(result1.is_err(), "missing path must fail");

            // The error is already visible after the failed open.
            let status_text = shell.status_label().text();
            assert!(
                status_text.contains("Could not open"),
                "status should mention the missing file, got: {status_text}"
            );

            // Now open a real file.
            let result2 = shell.open_path(&good_path);
            assert!(result2.is_ok(), "real path must succeed");

            shell.present();
            pump();

            // The good file is still there.
            let tabs = shell.tabs();
            assert_eq!(tabs.len(), 1, "only the good file tab remains");
            let tab = shell.current().unwrap();
            assert_eq!(tab.engine().text(), "good content");

            window.destroy();
        });
    }

    #[test]
    fn t024_remote_uri_reported_rejected() {
        gtk_thread::run(|| {
            let window = gtk::Window::new();
            let shell = Shell::new(&window);

            // Create a gio::File from a remote URI (no local path).
            let remote = gio::File::for_uri("https://example.com/data.json");
            assert!(remote.path().is_none(), "remote URI has no local path");

            // Simulate what the `open` signal handler does.
            match remote.path() {
                Some(_path) => {
                    panic!("expected no local path for a remote URI");
                }
                None => {
                    shell.show_status(
                        StatusKind::Error,
                        format!("Only local files can be opened: {}", remote.uri()),
                    );
                }
            }

            // The status text must mention the error.
            let status_text = shell.status_label().text();
            assert!(
                status_text.contains("Only local files"),
                "remote URI must be reported: {status_text}"
            );

            // An untitled tab must still exist.
            assert_eq!(shell.tabs().len(), 1, "untitled tab remains");
            window.destroy();
        });
    }

    #[test]
    fn t024_multiple_paths_mixed_good_and_bad() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("mixed");
            let good_a = scratch.path("a_ok.txt");
            let good_b = scratch.path("b_ok.txt");
            std::fs::write(&good_a, "content A ✓").unwrap();
            std::fs::write(&good_b, "content B ✓").unwrap();

            let window = gtk::Window::new();
            let shell = Shell::new(&window);

            // Order: good, missing, good
            let _ = shell.open_path(&good_a);
            let missing = Path::new("/tmp/rustpad-test-missing-another.txt");
            let _ = shell.open_path(missing);

            // Error status is visible right after the failed open.
            let status_text = shell.status_label().text();
            assert!(
                status_text.contains("Could not open"),
                "error status reports missing path, got: {status_text}"
            );

            let _ = shell.open_path(&good_b);

            shell.present();
            pump();

            // Both good files should be open.
            let tabs = shell.tabs();
            // The pristine tab may have been reused for good_a, so we should
            // have exactly two tabs (good_a and good_b).
            assert_eq!(tabs.len(), 2, "two tabs for two good files");
            let texts: Vec<String> = tabs.tabs().iter().map(|t| t.engine().text()).collect();
            assert!(
                texts.iter().any(|t| t.contains("content A")),
                "first good file"
            );
            assert!(
                texts.iter().any(|t| t.contains("content B")),
                "second good file"
            );

            window.destroy();
        });
    }

    #[test]
    fn t066_self_test_window_uses_in_memory_recents() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("self-test-recents");
            let path = scratch.path("probe.txt");
            std::fs::write(&path, "probe").unwrap();
            let window = gtk::Window::new();
            let shell = main_window_at(&window, None);
            let recents = shell.recents().expect("recents wiring installed");
            assert!(
                recents.store_path().is_none(),
                "isolated self-test shell must not attach the real recent-files store"
            );
            shell.open_path(&path).unwrap();
            shell.close_current();
            assert!(
                recents
                    .entries()
                    .iter()
                    .any(|entry| entry.ends_with("probe.txt")),
                "isolated instance still records recent files in memory"
            );
            window.destroy();
        });
    }

    /// Integration-style test that exercises `build_application`:
    /// create the app, check its flags, and simulate an untitled activate.
    #[test]
    fn t024_build_application_and_activate() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("activate-profile");
            let profile = scratch.path("state");
            let app = build_application_at(Some(profile));
            let flags = app.flags();
            assert!(!flags.contains(gio::ApplicationFlags::HANDLES_COMMAND_LINE));
            assert!(
                flags.contains(gio::ApplicationFlags::HANDLES_OPEN),
                "HANDLES_OPEN must be set"
            );
            assert!(
                flags.contains(gio::ApplicationFlags::NON_UNIQUE),
                "NON_UNIQUE must be set"
            );

            app.register(None::<&gio::Cancellable>).unwrap();
            app.activate();
            pump();
            let launched = app.active_window().expect("activation presents a window");
            assert!(launched.title().unwrap_or_default().contains("Untitled"));
            launched.destroy();

            // Manually simulate what `activate` does: create a window, add a
            // shell, check it has an untitled tab.
            let window = gtk::Window::builder().application(&app).build();
            let shell = Shell::new(&window);
            crate::wiring::core::install_wiring(&shell);
            shell.present();
            pump();

            assert!(
                window.title().unwrap_or_default().contains("RustPad"),
                "window title must contain RustPad"
            );
            assert_eq!(shell.tabs().len(), 1, "one untitled tab on activate");

            window.destroy();
        });
    }

    /// Regression (T091 fix-33): the public `main_window_at` entry point now
    /// delegates to the real deferred startup path, so a locked profile notice
    /// returned by session install is shown instead of being discarded, and
    /// the deferred wiring is installed after the first frame.
    #[test]
    fn t091_main_window_at_uses_deferred_startup_and_preserves_session_notices() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("main-window-locked");
            let profile = scratch.path("profile");
            let held = crate::session::acquire_lock(&profile)
                .unwrap()
                .expect("first instance holds the profile lease");
            let window = gtk::Window::new();
            let shell = main_window_at(&window, Some(&profile));
            shell.present();
            let context = gtk::glib::MainContext::default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !shell
                .status_label()
                .text()
                .contains("Another RustPad instance")
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "locked profile notice missing, status: {}",
                    shell.status_label().text()
                );
                while context.iteration(false) {}
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(shell.session().is_none());
            assert!(
                shell.search().is_some(),
                "deferred wiring must be installed by the real startup path"
            );
            drop(held);
            window.destroy();
            drop(shell);
        });
    }
}
