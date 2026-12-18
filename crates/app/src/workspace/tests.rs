use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::prelude::*;

use super::*;
use crate::jobs::{Cancellation, JobBudget, JobSpec};
use crate::ports::gtk_thread;
use crate::shell::Shell;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "rustpad-t062-{}-{}-{}",
            std::process::id(),
            name,
            id
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, bytes).unwrap();
        path
    }

    fn mkdir(&self, relative: &str) -> PathBuf {
        let path = self.path.join(relative);
        fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn pump_until(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(8);
    let context = glib::MainContext::default();
    while Instant::now() < deadline {
        while context.iteration(false) {}
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    condition()
}

#[test]
fn t062_directory_enumeration_is_bounded_sorted_and_hides_dotfiles() {
    let scratch = TempDir::new("enumeration");
    scratch.mkdir("dir_b");
    scratch.mkdir("dir_a");
    scratch.write("z_file.txt", b"z");
    scratch.write("A_file.txt", b"a");
    scratch.write(".hidden.txt", b"hidden");
    for index in 0..40 {
        scratch.write(&format!("many_{index:03}.txt"), b"x");
    }

    let options = EnumerationOptions::default()
        .with_max_entries(10)
        .with_max_scanned(100);
    let listing = list_directory(scratch.path(), &options).unwrap();
    assert_eq!(listing.entries.len(), 10);
    assert!(
        listing.truncated,
        "more entries exist than the bound allows"
    );
    assert!(listing.scanned <= 100);
    assert!(listing.hidden_skipped <= listing.scanned);
    assert!(!listing
        .entries
        .iter()
        .any(|entry| entry.name == ".hidden.txt"));
    let first_file = listing
        .entries
        .iter()
        .position(|entry| entry.kind == EntryKind::File)
        .unwrap();
    assert!(
        listing.entries[..first_file]
            .iter()
            .all(|entry| entry.kind.is_directory()),
        "directories sort before files"
    );
    assert_eq!(listing.entries[0].name, "dir_a");
    assert_eq!(listing.entries[1].name, "dir_b");

    let with_hidden = list_directory(
        scratch.path(),
        &EnumerationOptions::default()
            .with_include_hidden(true)
            .with_max_entries(200),
    )
    .unwrap();
    assert!(with_hidden
        .entries
        .iter()
        .any(|entry| entry.name == ".hidden.txt" && entry.hidden));

    let missing = scratch.path().join("does-not-exist");
    assert_eq!(
        list_directory(&missing, &EnumerationOptions::default()),
        Err(WorkspaceError::NotFound(missing))
    );
    let a_file = scratch.path().join("A_file.txt");
    assert_eq!(
        list_directory(&a_file, &EnumerationOptions::default()),
        Err(WorkspaceError::NotDirectory(a_file))
    );
}

#[test]
fn t062_missing_paths_symlink_loops_and_open_validation() {
    let scratch = TempDir::new("links");
    let file = scratch.write("real/file.txt", b"hello");
    let real = scratch.path().join("real");
    let self_loop = scratch.path().join("self-loop");
    let missing_link = scratch.path().join("broken");
    let file_link = scratch.path().join("file-link");
    let dir_loop = real.join("back-to-root");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(scratch.path().join("self-loop"), &self_loop).unwrap();
        symlink(scratch.path().join("missing-target"), &missing_link).unwrap();
        symlink(&file, &file_link).unwrap();
        symlink(scratch.path(), &dir_loop).unwrap();
    }

    let listing = list_directory(scratch.path(), &EnumerationOptions::default()).unwrap();
    let real_listing = list_directory(&real, &EnumerationOptions::default()).unwrap();
    #[cfg(unix)]
    {
        let kind_of = |listing: &DirectoryListing, path: &Path| {
            listing
                .entries
                .iter()
                .find(|entry| entry.path == path)
                .map(|entry| entry.kind)
        };
        assert_eq!(kind_of(&listing, &self_loop), Some(EntryKind::SymlinkLoop));
        assert_eq!(
            kind_of(&listing, &missing_link),
            Some(EntryKind::BrokenSymlink)
        );
        assert_eq!(kind_of(&listing, &file_link), Some(EntryKind::SymlinkFile));
        assert_eq!(
            kind_of(&real_listing, &dir_loop),
            Some(EntryKind::SymlinkDirectory)
        );
        assert_eq!(
            list_directory(&self_loop, &EnumerationOptions::default()),
            Err(WorkspaceError::SymlinkLoop(self_loop.clone()))
        );
        assert_eq!(
            check_openable(&file_link),
            Ok(()),
            "a symlink to a regular file is openable"
        );
        assert!(matches!(
            check_openable(&self_loop),
            Err(WorkspaceError::SymlinkLoop(_))
        ));
        assert!(matches!(
            check_openable(&missing_link),
            Err(WorkspaceError::NotFound(_))
        ));
    }

    assert_eq!(check_openable(&file), Ok(()));
    assert_eq!(
        check_openable(&real),
        Err(WorkspaceError::NotDirectory(real.clone()))
    );
    let missing = scratch.path().join("not-here");
    assert_eq!(
        check_openable(&missing),
        Err(WorkspaceError::NotFound(missing))
    );

    let mut model = FolderModel::new(scratch.path());
    model.expand(scratch.path()).unwrap();
    model.expand(&real).unwrap();
    #[cfg(unix)]
    assert_eq!(
        model.expand(&dir_loop),
        Err(WorkspaceError::SymlinkLoop(dir_loop.clone()))
    );
    #[cfg(unix)]
    {
        let rows = model.visible_rows();
        let loop_row = rows
            .iter()
            .find(|row| row.path == dir_loop)
            .expect("symlink directory row");
        assert!(loop_row.error.is_some());
    }
}

#[test]
fn t062_hidden_toggle_and_reveal_are_predictable() {
    let scratch = TempDir::new("hidden-reveal");
    scratch.write(".hidden.txt", b"secret");
    scratch.write("visible.txt", b"visible");
    scratch.write("sub/.secret", b"secret");
    scratch.write("sub/inner.txt", b"inner");
    let leaf = scratch.write("sub/deep/leaf.txt", b"leaf");

    let mut model = FolderModel::new(scratch.path());
    model.expand(scratch.path()).unwrap();
    let visible = model.visible_rows();
    assert!(visible.iter().any(|row| row.name == "visible.txt"));
    assert!(!visible.iter().any(|row| row.hidden));
    assert!(!visible.iter().any(|row| row.name == ".hidden.txt"));

    model.reveal(&leaf).unwrap();
    assert_eq!(model.selected(), Some(leaf.as_path()));
    let rows = model.visible_rows();
    let leaf_row = rows
        .iter()
        .find(|row| row.path == leaf)
        .expect("revealed leaf row");
    assert_eq!(leaf_row.depth, 2);
    assert!(!leaf_row.hidden);
    assert!(model.is_expanded(&scratch.path().join("sub")));
    assert!(model.is_expanded(&scratch.path().join("sub/deep")));

    model.set_include_hidden(true);
    let with_hidden = model.visible_rows();
    assert!(with_hidden.iter().any(|row| row.name == ".hidden.txt"));
    assert!(with_hidden.iter().any(|row| row.name == ".secret"));
    // Revealed expanded state survives the hidden-files reload.
    assert!(with_hidden.iter().any(|row| row.path == leaf));
    assert_eq!(model.selected(), Some(leaf.as_path()));

    model.set_include_hidden(false);
    let filtered = model.visible_rows();
    assert!(!filtered.iter().any(|row| row.hidden));
    assert!(!filtered.iter().any(|row| row.name == ".hidden.txt"));
    assert!(filtered.iter().any(|row| row.path == leaf));

    let missing = scratch.path().join("sub/missing.txt");
    assert_eq!(
        model.reveal(&missing),
        Err(WorkspaceError::NotFound(missing))
    );
    let outside = scratch.path().parent().unwrap().join("elsewhere.txt");
    assert_eq!(
        model.reveal(&outside),
        Err(WorkspaceError::OutsideRoot(normalize_absolute(&outside)))
    );
    assert_eq!(
        model.selected(),
        Some(leaf.as_path()),
        "failed reveal keeps the previous selection"
    );
}

#[test]
fn t062_large_directory_expands_without_freezing_gtk_thread() {
    gtk_thread::run(|| {
        let scratch = TempDir::new("large");
        let huge = scratch.mkdir("huge");
        for index in 0..1500 {
            fs::write(huge.join(format!("file_{index:04}.txt")), b"").unwrap();
        }

        let panel = WorkspacePanel::new(scratch.path());
        assert!(
            pump_until(|| panel.with_model(|model| model.listing_for(scratch.path()).is_some())),
            "root listing should finish"
        );

        let started = Instant::now();
        panel.expand_path(&huge).unwrap();
        let call_time = started.elapsed();
        assert!(
            call_time < Duration::from_millis(500),
            "expand_path must return immediately, took {call_time:?}"
        );
        assert!(
            panel.is_loading(&huge),
            "the worker result is applied only after the GTK loop runs"
        );

        let mut iterations = 0usize;
        let finished = pump_until(|| {
            iterations += 1;
            !panel.is_loading(&huge) && panel.with_model(|model| model.listing_for(&huge).is_some())
        });
        assert!(finished, "large directory should finish loading");
        assert!(iterations > 0, "GTK loop stayed responsive while loading");

        let listing = panel
            .with_model(|model| model.listing_for(&huge).cloned())
            .unwrap();
        assert_eq!(listing.entries.len(), DEFAULT_MAX_ENTRIES);
        assert!(listing.truncated);
        assert!(panel.visible_paths().contains(&huge));
        let rows = panel.visible_rows();
        assert!(rows.len() <= DEFAULT_MAX_VISIBLE_ROWS);
        let first_child = rows
            .iter()
            .find(|row| row.path.starts_with(&huge) && row.path != huge);
        assert!(first_child.is_some(), "bounded children are visible");
    });
}

#[test]
fn t062_panel_open_reveal_refresh_hidden_and_missing_paths() {
    gtk_thread::run(|| {
        let scratch = TempDir::new("panel");
        let visible = scratch.write("visible.txt", b"visible");
        let hidden = scratch.write(".hidden.txt", b"hidden");
        let inner = scratch.write("sub/inner.txt", b"inner");
        let sub = scratch.path().join("sub");
        let link_file = scratch.path().join("file-link.txt");
        let loop_link = sub.join("back-to-root");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&visible, &link_file).unwrap();
            symlink(scratch.path(), &loop_link).unwrap();
        }

        let panel = WorkspacePanel::new(scratch.path());
        let opened: Rc<RefCell<Vec<PathBuf>>> = Rc::default();
        let opened_clone = opened.clone();
        panel.set_open_handler(move |path| {
            opened_clone.borrow_mut().push(path.to_path_buf());
            Ok(())
        });
        assert!(
            pump_until(|| panel.with_model(|model| model.listing_for(scratch.path()).is_some())),
            "root should load"
        );
        assert!(!panel.visible_paths().contains(&hidden));

        panel.open_in_tab(&visible).unwrap();
        assert_eq!(*opened.borrow(), vec![visible.clone()]);
        let missing = scratch.path().join("missing.txt");
        assert!(panel.open_in_tab(&missing).is_err());
        assert_eq!(opened.borrow().len(), 1);
        assert!(panel.open_in_tab(&sub).is_err());
        assert_eq!(opened.borrow().len(), 1);
        assert!(panel.status_text().contains("folder"));
        #[cfg(unix)]
        {
            panel.open_in_tab(&link_file).unwrap();
            assert_eq!(opened.borrow().len(), 2);
        }

        panel.set_include_hidden(true);
        assert!(panel.include_hidden());
        assert!(panel.hidden_button().is_active());
        assert!(
            pump_until(|| panel.visible_paths().contains(&hidden)),
            "hidden files appear after the reload"
        );
        panel.toggle_hidden();
        assert!(!panel.include_hidden());
        assert!(
            !panel.visible_paths().contains(&hidden),
            "turning hidden off filters existing rows immediately"
        );

        panel.reveal_active_file(&inner).unwrap();
        assert!(panel.visible_paths().contains(&inner));
        assert_eq!(panel.selected_path(), Some(inner.clone()));
        assert!(panel.expanded_paths().contains(&sub));
        assert!(panel.reveal_active_file(&missing).is_err());
        assert_eq!(panel.selected_path(), Some(inner.clone()));

        let new_file = scratch.write("new-after-refresh.txt", b"new");
        panel.refresh();
        assert!(
            pump_until(|| panel.visible_paths().contains(&new_file)),
            "refresh finds newly created files"
        );

        #[cfg(unix)]
        {
            panel.expand_path(&loop_link).unwrap();
            assert!(
                pump_until(
                    || panel.with_model(|model| model.error_for(&loop_link).is_some())
                        && !panel.is_loading(&loop_link)
                ),
                "symlink loop reports an error instead of recursing"
            );
            let error = panel
                .with_model(|model| model.error_for(&loop_link))
                .unwrap();
            assert!(error.contains("symbolic link loop"), "{error}");
        }

        assert!(!panel.is_collapsed());
        assert!(panel.is_body_visible());
        panel.toggle_collapsed();
        assert!(panel.is_collapsed());
        assert!(!panel.is_body_visible());
        panel.toggle_collapsed();
        assert!(!panel.is_collapsed());
        assert!(panel.is_body_visible());

        let missing_root = scratch.path().join("no-such-root");
        let broken_panel = WorkspacePanel::new(&missing_root);
        assert!(
            pump_until(|| broken_panel.with_model(|model| model.root_error().is_some())),
            "missing root reports an error"
        );
        assert!(broken_panel.visible_paths().is_empty());
        assert!(broken_panel.status_text().contains("no-such-root"));
    });
}

#[test]
fn t062_live_side_panel_installs_actions_and_opens_tabs() {
    gtk_thread::run(|| {
        let scratch = TempDir::new("shell");
        let file = scratch.write("note.txt", b"hello");
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        shell.present();
        let _ = glib::MainContext::default().iteration(false);

        let wiring = install_at(&shell, scratch.path());
        let panel = wiring.panel().clone();
        assert!(
            panel.widget().parent().is_some(),
            "panel is attached to the live window"
        );
        assert!(
            pump_until(|| panel.with_model(|model| model.listing_for(scratch.path()).is_some())),
            "installed panel loads its root"
        );
        assert!(panel.visible_paths().contains(&file));

        panel.open_in_tab(&file).unwrap();
        let tab = shell.current().unwrap();
        assert_eq!(tab.path(), Some(file.clone()));
        assert_eq!(shell.tabs().len(), 1, "pristine tab reused for opened file");

        window
            .activate_action(&format!("win.{TOGGLE_ACTION}"), None)
            .unwrap();
        assert!(panel.is_collapsed());
        window
            .activate_action(&format!("win.{TOGGLE_ACTION}"), None)
            .unwrap();
        assert!(!panel.is_collapsed());

        window
            .activate_action(&format!("win.{REFRESH_ACTION}"), None)
            .unwrap();
        assert!(
            pump_until(|| !panel.is_loading(scratch.path())),
            "refresh action reloads"
        );

        window
            .activate_action(&format!("win.{REVEAL_ACTION}"), None)
            .unwrap();
        assert!(
            pump_until(|| panel.selected_path() == Some(file.clone())),
            "reveal-active-file selects the active tab file"
        );

        window
            .activate_action(&format!("win.{HIDDEN_ACTION}"), None)
            .unwrap();
        assert!(panel.include_hidden());
        assert!(
            pump_until(|| !panel.is_loading(scratch.path())),
            "hidden toggle reload finishes"
        );

        window.destroy();
    });
}

#[test]
fn t062_directory_listing_honors_cancellation() {
    let scratch = TempDir::new("listing-cancel");
    scratch.write("one.txt", b"one");
    scratch.write("two.txt", b"two");

    let cancelled = Cancellation::default();
    cancelled.cancel();
    assert_eq!(
        list_directory_cancellable(scratch.path(), &EnumerationOptions::default(), &cancelled),
        Err(WorkspaceError::Cancelled)
    );

    let listing = list_directory_cancellable(
        scratch.path(),
        &EnumerationOptions::default(),
        &Cancellation::default(),
    )
    .unwrap();
    assert_eq!(listing.entries.len(), 2);
}

#[test]
fn t062_folder_panel_shared_cancel_clears_multiple_pending_requests() {
    gtk_thread::run(|| {
        let scratch = TempDir::new("shared-cancel");
        let mut dirs = Vec::new();
        for index in 0..5 {
            let dir = scratch.mkdir(&format!("dir_{index}"));
            scratch.write(&format!("dir_{index}/inside.txt"), b"inside");
            dirs.push(dir);
        }

        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let policy = crate::wiring::performance::PerformancePolicy {
            job_budget: JobBudget {
                max_workers: 1,
                interactive_reserve: 0,
                max_pending_jobs: 16,
                ..JobBudget::default()
            },
            ..crate::wiring::performance::PerformancePolicy::default()
        };
        let performance = crate::wiring::performance::install_performance_with(&shell, policy);
        crate::wiring::core::install_wiring(&shell);
        shell.present();

        let workspace = shell.workspace().expect("production workspace installed");
        workspace.set_root(scratch.path()).unwrap();
        let panel = workspace.panel().clone();
        assert_eq!(panel.scheduler().stats().workers, 1);
        assert!(pump_until(|| {
            panel.with_model(|model| model.listing_for(scratch.path()).is_some())
        }));

        // Occupy the single bounded worker so the following requests queue.
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let blocker = performance
            .scheduler()
            .submit(JobSpec::background("test-blocker"), move |ctx| {
                let _ = started_tx.send(());
                while !ctx.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            })
            .unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("blocker started");

        let submitted = performance.scheduler().stats().submitted;
        for dir in &dirs {
            panel.expand_path(dir).unwrap();
            assert!(panel.is_loading(dir));
        }
        assert_eq!(
            performance.scheduler().stats().submitted,
            submitted + dirs.len() as u64,
            "production panel submits to the performance scheduler"
        );
        assert_eq!(panel.pending_count(), dirs.len());
        assert!(performance.jobs_ui().is_active());
        assert!(performance.jobs_ui().cancel_button().is_sensitive());
        assert!(performance.jobs_ui().activity_count() >= dirs.len());
        assert!(performance
            .jobs_ui()
            .status_text()
            .contains("Loading folder"));

        performance.jobs_ui().cancel_button().emit_clicked();
        for dir in &dirs {
            assert!(!panel.is_loading(dir), "cancel clears loading state");
            assert!(
                panel.with_model(|model| model.listing_for(dir).is_none()),
                "cancelled requests never apply results"
            );
        }
        assert_eq!(panel.pending_count(), 0);
        assert!(!panel.is_expanded(&dirs[0]));
        assert!(!panel.status_text().contains("Loading"));
        assert!(!performance.jobs_ui().is_active());
        assert!(!performance.jobs_ui().cancel_button().is_sensitive());
        assert_eq!(performance.jobs_ui().status_text(), "");

        assert!(pump_until(|| {
            let stats = performance.scheduler().stats();
            stats.pending == 0 && stats.running == 0
        }));
        let _ = blocker.wait_timeout(Duration::from_secs(2));
        for _ in 0..10 {
            while glib::MainContext::default().iteration(false) {}
            std::thread::sleep(Duration::from_millis(2));
        }
        for dir in &dirs {
            assert!(!panel.is_loading(dir));
            assert!(panel.with_model(|model| model.listing_for(dir).is_none()));
        }

        // The panel remains usable after the shared Cancel.
        panel.expand_path(&dirs[0]).unwrap();
        assert!(pump_until(|| {
            panel.with_model(|model| {
                model.listing_for(&dirs[0]).is_some() && !model.is_loading(&dirs[0])
            })
        }));
        window.destroy();
    });
}

#[test]
fn t062_folder_panel_queue_rejection_and_eviction_clear_pending_state() {
    gtk_thread::run(|| {
        let scratch = TempDir::new("queue-reject");
        let root = scratch.mkdir("root");
        scratch.write("root/file.txt", b"file");
        let target = scratch.mkdir("root/target");
        scratch.write("root/target/inside.txt", b"inside");

        let scheduler = crate::jobs::JobScheduler::new(
            JobBudget {
                max_workers: 1,
                interactive_reserve: 0,
                max_pending_jobs: 1,
                ..JobBudget::default()
            }
            .normalized(),
        );
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let blocker = scheduler
            .submit(JobSpec::background("blocker"), move |ctx| {
                let _ = started_tx.send(());
                while !ctx.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            })
            .unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("blocker started");

        // Root load occupies the only pending queue slot behind the blocker.
        let panel =
            WorkspacePanel::with_scheduler(&root, EnumerationOptions::default(), scheduler.clone());
        assert!(panel.is_loading(&root));

        // A second request is rejected by the bounded queue and clears its
        // pending state instead of leaving a stale loading row forever.
        panel.expand_path(&target).unwrap();
        assert!(!panel.is_loading(&target));
        let error = panel
            .with_model(|model| model.error_for(&target))
            .expect("queue rejection recorded");
        assert!(error.contains("queue is full"), "{error}");
        assert_eq!(panel.pending_count(), 1);

        // An interactive submission evicts the queued root job; the poll
        // notices the Rejected outcome and clears pending UI without applying.
        let interactive = scheduler
            .submit(JobSpec::interactive("evictor"), |_ctx| Ok(()))
            .unwrap();
        assert!(pump_until(|| !panel.is_loading(&root)));
        let root_error = panel
            .with_model(|model| model.root_error())
            .expect("eviction recorded on root");
        assert!(root_error.contains("evicted"), "{root_error}");
        assert!(panel.with_model(|model| model.listing_for(&root).is_none()));
        assert_eq!(panel.pending_count(), 0);

        assert!(scheduler.cancel(blocker.id()));
        let _ = blocker.wait_timeout(Duration::from_secs(2));
        assert_eq!(
            interactive.wait_timeout(Duration::from_secs(2)),
            Some(crate::jobs::JobOutcome::Completed)
        );
        assert!(pump_until(|| {
            let stats = scheduler.stats();
            stats.pending == 0 && stats.running == 0
        }));

        panel.expand_path(&target).unwrap();
        assert!(pump_until(|| {
            panel.with_model(|model| {
                model.listing_for(&target).is_some() && !model.is_loading(&target)
            })
        }));
    });
}

#[test]
fn t062_folder_panel_stale_refresh_and_collapse_discard_old_results() {
    gtk_thread::run(|| {
        let scratch = TempDir::new("stale-collapse");
        let root = scratch.mkdir("root");
        scratch.write("root/old.txt", b"old");
        scratch.write("root/sub/inside.txt", b"inside");
        let sub = root.join("sub");

        let scheduler = crate::jobs::JobScheduler::new(
            JobBudget {
                max_workers: 1,
                interactive_reserve: 0,
                max_pending_jobs: 8,
                ..JobBudget::default()
            }
            .normalized(),
        );
        let panel =
            WorkspacePanel::with_scheduler(&root, EnumerationOptions::default(), scheduler.clone());

        // Let the initial root listing finish in the worker while the GTK poll
        // has not run yet, so an old result is waiting to be applied.
        let deadline = Instant::now() + Duration::from_secs(3);
        while scheduler.stats().completed == 0 {
            assert!(Instant::now() < deadline, "initial listing never finished");
            std::thread::sleep(Duration::from_millis(1));
        }

        // Occupy the worker so the refreshed request cannot finish yet.
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let blocker = scheduler
            .submit(JobSpec::background("refresh-blocker"), move |ctx| {
                let _ = started_tx.send(());
                while !ctx.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            })
            .unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("blocker started");

        let old = root.join("old.txt");
        scratch.write("root/new.txt", b"new");
        fs::remove_file(&old).unwrap();
        panel.refresh();
        assert!(panel.is_loading(&root));
        for _ in 0..5 {
            while glib::MainContext::default().iteration(false) {}
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            panel.with_model(|model| model.listing_for(&root).is_none()),
            "stale pre-refresh result must not be applied"
        );

        assert!(scheduler.cancel(blocker.id()));
        let _ = blocker.wait_timeout(Duration::from_secs(2));
        assert!(pump_until(|| {
            panel.with_model(|model| model.listing_for(&root).is_some() && !model.is_loading(&root))
        }));
        let names: Vec<String> = panel
            .with_model(|model| model.listing_for(&root).cloned())
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert!(names.contains(&"new.txt".to_owned()), "{names:?}");
        assert!(!names.contains(&"old.txt".to_owned()), "{names:?}");

        // Collapsing a directory while its load is pending cancels the job,
        // clears the pending state and never re-expands when it would finish.
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let blocker = scheduler
            .submit(JobSpec::background("collapse-blocker"), move |ctx| {
                let _ = started_tx.send(());
                while !ctx.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            })
            .unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("blocker started");
        panel.expand_path(&sub).unwrap();
        assert!(panel.is_loading(&sub));
        assert!(panel.expanded_paths().contains(&sub));
        panel.collapse_path(&sub);
        assert!(!panel.is_loading(&sub));
        assert!(!panel.expanded_paths().contains(&sub));
        assert_eq!(panel.pending_count(), 0);

        assert!(scheduler.cancel(blocker.id()));
        let _ = blocker.wait_timeout(Duration::from_secs(2));
        for _ in 0..10 {
            while glib::MainContext::default().iteration(false) {}
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!panel.is_loading(&sub));
        assert!(!panel.expanded_paths().contains(&sub));
        assert!(panel.with_model(|model| model.listing_for(&sub).is_none()));
    });
}

#[test]
fn t062_folder_panel_uses_standalone_bounded_scheduler() {
    gtk_thread::run(|| {
        let scratch = TempDir::new("standalone-bounded");
        scratch.write("file.txt", b"file");
        let panel = WorkspacePanel::new(scratch.path());
        assert_eq!(
            panel.scheduler().stats().workers,
            JobBudget::default().max_workers,
            "standalone panel uses a bounded default worker pool"
        );
        assert!(pump_until(|| {
            panel.with_model(|model| model.listing_for(scratch.path()).is_some())
        }));
    });
}
