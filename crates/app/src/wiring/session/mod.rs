//! T065 wiring: session, encodings, split views, file watchers, recent files,
//! folder navigation, log following and read-only guards.
//!
//! The shared pieces (state/journal/recovery, watcher, conflict manager,
//! encoding controller, split workspace, log follower, recents and folder
//! panel) live in their own modules. This wiring connects them to the live
//! shell and guarantees one watcher, one conflict prompt and one recovery
//! record per document even when the document is shown in two views.

mod encoding;
mod files;
mod session;
mod views;

pub use encoding::{apply_current, apply_for_tab, install_encoding};
pub use files::install_files;
pub use session::{install_session, install_session_controller, SessionController};
pub use views::install_views;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;

use crate::conflicts::{
    ChangeOutcome, Conflict, ConflictChoice, ConflictDialog, ResolutionOutcome,
};
use crate::ports::{DocumentId, StatusKind};
use crate::shell::{Shell, Tab};

struct ConflictPrompt {
    window: gtk::Window,
    _dialog: Rc<ConflictDialog>,
}

/// Live file-mode wiring attached to one shell window.
pub struct FileModesWiring {
    pub(crate) shell: Weak<Shell>,
    prompts: RefCell<HashMap<DocumentId, Rc<ConflictPrompt>>>,
}

/// Install file modes, encodings, split actions, log following and watchers.
pub fn install_file_modes(shell: &Rc<Shell>) -> Rc<FileModesWiring> {
    if let Some(existing) = shell.file_modes() {
        return existing;
    }
    let wiring = Rc::new(FileModesWiring {
        shell: Rc::downgrade(shell),
        prompts: RefCell::default(),
    });
    shell.attach_file_modes(wiring.clone());
    encoding::install_encoding(shell);
    views::install_views(shell);
    files::install_files(shell);
    wiring.clone().install_watch_timer(shell);
    wiring
}

impl FileModesWiring {
    pub fn shell(&self) -> Option<Rc<Shell>> {
        self.shell.upgrade()
    }

    /// Present one conflict prompt per document. Repeated watch events merge
    /// into the existing prompt and just raise its window.
    pub fn present_conflict(self: &Rc<Self>, conflict: &Conflict) {
        let document = conflict.document;
        if let Some(existing) = self.prompts.borrow().get(&document).cloned() {
            existing.window.present();
            return;
        }
        let Some(shell) = self.shell() else {
            return;
        };
        let dialog = ConflictDialog::new();
        dialog.offer(conflict.clone());
        let window = gtk::Window::builder()
            .title("File changed on disk")
            .transient_for(shell.window())
            .modal(false)
            .destroy_with_parent(true)
            .default_width(620)
            .default_height(360)
            .build();
        window.set_child(Some(dialog.widget()));
        let weak = Rc::downgrade(self);
        dialog.connect_choice(move |choice| {
            if let Some(wiring) = weak.upgrade() {
                wiring.resolve_conflict(document, choice);
            }
        });
        let weak = Rc::downgrade(self);
        window.connect_close_request(move |_| {
            if let Some(wiring) = weak.upgrade() {
                wiring.remove_prompt(document);
            }
            glib::Propagation::Stop
        });
        self.prompts.borrow_mut().insert(
            document,
            Rc::new(ConflictPrompt {
                window: window.clone(),
                _dialog: dialog,
            }),
        );
        window.present();
    }

    pub fn has_prompt(&self, document: DocumentId) -> bool {
        self.prompts.borrow().contains_key(&document)
    }

    pub fn prompt_window(&self, document: DocumentId) -> Option<gtk::Window> {
        self.prompts
            .borrow()
            .get(&document)
            .map(|prompt| prompt.window.clone())
    }

    fn remove_prompt(&self, document: DocumentId) {
        let prompt = self.prompts.borrow_mut().remove(&document);
        if let Some(prompt) = prompt {
            prompt.window.set_visible(false);
            let window = prompt.window.clone();
            glib::idle_add_local_once(move || window.destroy());
        }
    }

    /// Close a stale conflict prompt after a deliberate save or reload
    /// resolved the document.
    pub fn clear_conflict(&self, document: DocumentId) {
        self.remove_prompt(document);
    }

    /// Apply a user choice to a pending conflict and update the shell. Never
    /// writes to disk; Keep Local and Reload both keep the pending conflict
    /// state coherent with the watcher baseline.
    pub fn resolve_conflict(self: &Rc<Self>, document: DocumentId, choice: ConflictChoice) {
        let Some(shell) = self.shell() else {
            return;
        };
        let Some(tab) = shell.tabs().tab(document) else {
            self.remove_prompt(document);
            return;
        };
        let outcome =
            shell.with_conflicts(|manager| manager.resolve(document, choice, tab.engine()));
        match outcome {
            Ok(ResolutionOutcome::Compared(_)) => {
                // The dialog already displays the side-by-side comparison.
            }
            Ok(ResolutionOutcome::Cancelled { .. }) => {
                // Keep the conflict pending; only close the prompt.
                self.remove_prompt(document);
            }
            Ok(ResolutionOutcome::KeptLocal { path, .. }) => {
                shell.show_status(
                    StatusKind::Info,
                    format!(
                        "Kept the local buffer for {}; the disk version was acknowledged",
                        path.display()
                    ),
                );
                self.remove_prompt(document);
                shell.tabs().changed();
                shell.schedule_state_after_change();
            }
            Ok(ResolutionOutcome::Reloaded { disk, .. }) => {
                tab.adopt_disk_version(&disk.path, &disk.text, disk.format);
                shell.show_status(
                    StatusKind::Info,
                    format!("Reloaded {}", disk.path.display()),
                );
                self.remove_prompt(document);
                shell.tabs().changed();
                shell.schedule_state_after_change();
            }
            Err(error) => {
                shell.show_status(StatusKind::Error, error.to_string());
            }
        }
    }

    fn install_watch_timer(self: Rc<Self>, shell: &Rc<Shell>) {
        let weak_shell = Rc::downgrade(shell);
        let weak_self = Rc::downgrade(&self);
        let _ = glib::timeout_add_local(Duration::from_millis(150), move || {
            let (Some(shell), Some(wiring)) = (weak_shell.upgrade(), weak_self.upgrade()) else {
                return glib::ControlFlow::Break;
            };
            wiring.poll_watchers(&shell);
            glib::ControlFlow::Continue
        });
    }

    /// Poll the shared per-document watcher of every open tab once.
    pub fn poll_watchers(self: &Rc<Self>, shell: &Shell) {
        let tabs: Vec<Rc<Tab>> = shell.tabs().tabs();
        for tab in tabs {
            if tab.is_following() {
                // FollowMode owns the log reader and replaces the buffer
                // itself; conflict prompts would duplicate its updates.
                continue;
            }
            let Some(watcher) = tab.watcher() else {
                continue;
            };
            let Some(path) = tab.path() else {
                continue;
            };
            let document = tab.id();
            let dirty = tab.is_dirty();
            let store = shell.store();
            let outcome = shell.with_conflicts(|manager| {
                manager.poll_document(
                    document,
                    &path,
                    tab.engine(),
                    dirty,
                    store.as_ref(),
                    &watcher,
                )
            });
            match outcome {
                None => {}
                Some(ChangeOutcome::Reloaded { disk, .. }) => {
                    tab.adopt_disk_version(&disk.path, &disk.text, disk.format);
                    shell.tabs().changed();
                    shell.show_status(
                        StatusKind::Info,
                        format!("Reloaded {} after an external change", disk.path.display()),
                    );
                    shell.schedule_state_after_change();
                }
                Some(ChangeOutcome::Renamed { to, disk, .. }) => {
                    tab.adopt_disk_version(&to, &disk.text, disk.format);
                    shell.tabs().changed();
                    shell.show_status(
                        StatusKind::Info,
                        format!("Followed rename to {}", to.display()),
                    );
                    shell.schedule_state_after_change();
                }
                Some(ChangeOutcome::NeedsChoice(conflict)) => {
                    self.present_conflict(&conflict);
                    shell.show_status(
                        StatusKind::Error,
                        format!(
                            "{} changed on disk; both versions are kept until you choose",
                            conflict.path.display()
                        ),
                    );
                }
            }
        }
    }
}

/// Install the complete T065 file-mode wiring (called by `wiring::core`).
pub fn install(shell: &Rc<Shell>) -> Rc<FileModesWiring> {
    install_file_modes(shell)
}

/// Add a parameterless `win.<name>` action if it is not already registered.
pub(crate) fn add_action(
    shell: &Rc<Shell>,
    name: &'static str,
    run: impl Fn(&Rc<Shell>) + 'static,
) {
    if shell.registry().spec(name).is_some() {
        let weak = Rc::downgrade(shell);
        let _ = shell.registry().set_handler(
            name,
            Rc::new(move || {
                if let Some(shell) = weak.upgrade() {
                    run(&shell);
                }
            }),
        );
        return;
    }
    if shell.actions().lookup_action(name).is_some() {
        return;
    }
    let action = gtk::gio::SimpleAction::new(name, None);
    let weak = Rc::downgrade(shell);
    action.connect_activate(move |_, _| {
        if let Some(shell) = weak.upgrade() {
            run(&shell);
        }
    });
    shell.actions().add_action(&action);
}

/// Add a string-parameter `win.<name>` action if it is not already registered.
#[allow(dead_code)]
pub(crate) fn add_string_action(
    shell: &Rc<Shell>,
    name: &'static str,
    run: impl Fn(&Rc<Shell>, &str) + 'static,
) {
    if shell.actions().lookup_action(name).is_some() {
        return;
    }
    let action = gtk::gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
    let weak = Rc::downgrade(shell);
    action.connect_activate(move |_, parameter| {
        let Some(shell) = weak.upgrade() else {
            return;
        };
        let target = parameter
            .and_then(|value| value.get::<String>())
            .unwrap_or_default();
        run(&shell, &target);
    });
    shell.actions().add_action(&action);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conflicts::ConflictChoice;
    use crate::ports::{gtk_thread, EditorEngine};
    use rustpad_contracts::Edit;
    use rustpad_storage::codec::Encoding;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t065-wiring-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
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
        let context = glib::MainContext::default();
        for _ in 0..8 {
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(4);
        while !condition() && Instant::now() < deadline {
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(condition(), "condition was not reached before timeout");
    }

    fn new_shell(scratch: &Scratch) -> (gtk::Window, Rc<Shell>) {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        let profile = scratch.path("profile");
        let recents = crate::recents::install_with(
            &shell,
            crate::recents::Recents::load(profile.join(crate::recents::RECENT_FILE_NAME))
                .unwrap_or_default(),
        );
        shell.attach_recents(recents);
        crate::wiring::core::install_wiring(&shell);
        shell.present();
        pump();
        (window, shell)
    }

    #[test]
    fn t065_encoding_roundtrip_and_read_only_guard() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("encoding");
            let (window, shell) = new_shell(&scratch);
            let path = scratch.path("turkce.txt");
            let text = "İzmir ışık\n";
            fs::write(&path, text).unwrap();
            let tab = shell.open_path(&path).unwrap();
            window
                .activate_action("win.convert-encoding", Some(&"windows-1254".to_variant()))
                .unwrap();
            assert!(tab.is_dirty(), "encoding conversion marks format dirty");
            shell.save_current();
            assert_eq!(
                fs::read(&path).unwrap(),
                Encoding::Windows1254.encode(text).unwrap()
            );
            assert!(!tab.is_dirty());

            window
                .activate_action(
                    "win.reopen-with-encoding",
                    Some(&"windows-1254".to_variant()),
                )
                .unwrap();
            assert_eq!(tab.engine().text(), text);

            window
                .activate_action("win.toggle-read-only", None)
                .unwrap();
            assert!(tab.is_read_only());
            assert!(!tab.engine().view().is_editable());
            shell.save_current();
            assert!(shell.status_label().text().contains("read-only"));
            assert_eq!(
                fs::read(&path).unwrap(),
                Encoding::Windows1254.encode(text).unwrap()
            );
            assert_eq!(tab.engine().text(), text);
            window
                .activate_action("win.toggle-read-only", None)
                .unwrap();
            assert!(!tab.is_read_only());
            window.destroy();
        });
    }

    #[test]
    fn t065_split_views_share_watcher_and_single_conflict_prompt() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("split-watch");
            let (window, shell) = new_shell(&scratch);
            let path = scratch.path("doc.txt");
            fs::write(&path, "base\n").unwrap();
            let tab = shell.open_path(&path).unwrap();
            window
                .activate_action("win.split-horizontal", None)
                .unwrap();
            assert!(tab.is_split());
            let workspace = tab.split_workspace().expect("split workspace");
            assert_eq!(workspace.panes().len(), 2);
            assert_eq!(
                workspace.primary().unwrap().buffer().as_ptr(),
                tab.engine().buffer().as_ptr(),
                "split views share one buffer and undo history"
            );
            assert!(tab.watcher().is_some());

            let version = tab.engine().version();
            tab.engine()
                .replace(
                    version,
                    &Edit {
                        range: 0..0,
                        replacement: "local ".into(),
                    },
                )
                .unwrap();
            fs::write(&path, "external\n").unwrap();
            let modes = shell.file_modes().unwrap();
            modes.poll_watchers(&shell);
            assert_eq!(shell.conflict_manager().pending_conflicts().len(), 1);
            assert!(modes.has_prompt(tab.id()));
            // A second poll must not create a second prompt or conflict.
            modes.poll_watchers(&shell);
            assert_eq!(shell.conflict_manager().pending_conflicts().len(), 1);
            assert!(tab.engine().text().starts_with("local "));

            modes.resolve_conflict(tab.id(), ConflictChoice::KeepLocal);
            assert!(shell.conflict_manager().pending_conflicts().is_empty());
            assert!(!modes.has_prompt(tab.id()));
            window.destroy();
        });
    }

    #[test]
    fn t065_follow_rotated_log_is_read_only_and_bounded() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("follow");
            let (window, shell) = new_shell(&scratch);
            let path = scratch.path("app.log");
            fs::write(&path, "one\n").unwrap();
            let tab = shell.open_path(&path).unwrap();
            window.activate_action("win.follow-log", None).unwrap();
            assert!(tab.is_following());
            assert!(tab.is_read_only());
            assert!(!tab.engine().view().is_editable());

            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(b"two \xC4").unwrap();
            file.sync_all().unwrap();
            drop(file);
            wait_until(|| tab.engine().text().contains("two"));
            assert!(!tab.engine().text().contains('\u{FFFD}'));

            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(b"\xB0\n").unwrap();
            file.sync_all().unwrap();
            drop(file);
            wait_until(|| tab.engine().text().contains("İ"));
            assert_eq!(
                tab.engine()
                    .text()
                    .lines()
                    .filter(|l| *l == "two İ")
                    .count(),
                1
            );

            fs::rename(&path, scratch.path("app.log.1")).unwrap();
            fs::write(&path, "rotated\n").unwrap();
            wait_until(|| tab.engine().text() == "rotated\n");
            assert!(tab.is_read_only());
            window.activate_action("win.follow-stop", None).unwrap();
            assert!(!tab.is_following());
            assert!(!tab.is_read_only());
            window.destroy();
        });
    }
}
