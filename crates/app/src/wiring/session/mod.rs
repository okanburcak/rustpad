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
#[path = "session.rs"]
mod session_controller;
mod views;

pub use encoding::{apply_current, apply_for_tab, install_encoding};
pub use files::install_files;
pub use session_controller::{install_session, install_session_controller, SessionController};
pub use views::install_views;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;

use crate::conflicts::{
    ChangeOutcome, Conflict, ConflictChoice, ConflictDialog, ResolutionOutcome, WatchDocument,
};
use crate::ports::{DocumentId, EditorEngine, StatusKind};
use crate::shell::{LargeViewInstallError, Shell, Tab};

struct ConflictPrompt {
    window: gtk::Window,
    dialog: Rc<ConflictDialog>,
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
            // A newer external change (for example a deleted file that was
            // recreated) replaces the retained disk version in the pending
            // conflict and must update the already-open prompt as well.
            existing.dialog.offer(conflict.clone());
            if self.shell().is_some_and(|shell| {
                shell.with_conflicts(|manager| manager.is_save_as_conflict(document))
            }) {
                existing.dialog.reload_button().set_sensitive(false);
            }
            existing.window.present();
            return;
        }
        let Some(shell) = self.shell() else {
            return;
        };
        let dialog = ConflictDialog::new();
        dialog.offer(conflict.clone());
        if shell.with_conflicts(|manager| manager.is_save_as_conflict(document)) {
            // The blocked Save As target is not this tab's file; reloading it
            // would replace the tab's own unsaved text and recovery record.
            dialog.reload_button().set_sensitive(false);
        }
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
                dialog,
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

    /// The live conflict dialog for `document`, if a prompt is open.
    pub fn prompt_dialog(&self, document: DocumentId) -> Option<Rc<ConflictDialog>> {
        self.prompts
            .borrow()
            .get(&document)
            .map(|prompt| prompt.dialog.clone())
    }

    fn remove_prompt(&self, document: DocumentId) {
        let prompt = self.prompts.borrow_mut().remove(&document);
        if let Some(prompt) = prompt {
            prompt.window.set_visible(false);
            // The parent can close before the deferred callback runs.
            prompt.window.set_destroy_with_parent(false);
            prompt.window.set_transient_for(None::<&gtk::Window>);
            glib::idle_add_local_once(move || prompt.window.destroy());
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
        // The exact external version shown in the prompt, captured before
        // the choice is applied (Keep Local acknowledges only this version).
        let shown_disk = shell.with_conflicts(|manager| {
            manager
                .pending(document)
                .and_then(|conflict| conflict.disk.clone())
        });
        let save_as_target = shell.with_conflicts(|manager| manager.is_save_as_conflict(document));
        let too_large = shell.with_conflicts(|manager| {
            manager
                .pending(document)
                .filter(|conflict| conflict.disk_too_large())
                .map(|conflict| {
                    (
                        conflict.path.clone(),
                        conflict.destination_path().to_path_buf(),
                    )
                })
        });
        if let Some((tab_path, disk_path)) = too_large.filter(|_| !save_as_target) {
            if self.resolve_oversized_conflict(&shell, &tab, choice, &tab_path, &disk_path) {
                return;
            }
        }
        let outcome =
            shell.with_conflicts(|manager| manager.resolve(document, choice, tab.engine()));
        match outcome {
            Ok(ResolutionOutcome::Compared(comparison)) => {
                // Compare must show the current buffer text and the latest
                // retained external version, not the snapshot captured when
                // the prompt first opened.
                let dialog = self
                    .prompts
                    .borrow()
                    .get(&document)
                    .map(|prompt| prompt.dialog.clone());
                if let Some(dialog) = dialog {
                    dialog.show_comparison(&comparison);
                }
            }
            Ok(ResolutionOutcome::Cancelled { .. }) => {
                // Keep the conflict pending; only close the prompt.
                self.remove_prompt(document);
            }
            Ok(ResolutionOutcome::KeptLocal { path, .. }) if save_as_target => {
                // A blocked Save As target: keep the buffer, its own file
                // binding, baseline and recovery record exactly as they are.
                shell.show_status(
                    StatusKind::Info,
                    format!(
                        "Kept the local buffer; {} was not replaced. Choose Save As again to replace it",
                        path.display()
                    ),
                );
                self.remove_prompt(document);
                shell.tabs().changed();
            }
            Ok(ResolutionOutcome::KeptLocal { path, .. }) => {
                // Acknowledging the disk version makes it the baseline for the
                // next deliberate save, including exact bytes for documents in
                // a custom encoding.
                if tab.path().as_deref() == Some(path.as_path()) {
                    // Acknowledge exactly the disk version shown in the
                    // prompt; a write after it must still be caught.
                    match shown_disk.as_ref().filter(|disk| disk.path == path) {
                        Some(disk) => tab.acknowledge_disk_version(&path, &disk.text, disk.format),
                        None => {
                            let _ = tab.acknowledge_current_disk(&path);
                        }
                    }
                } else {
                    // A rename conflict always moves the tab to the
                    // destination path, even when the new path is unreadable.
                    // Prefer the exact version shown in the prompt; otherwise
                    // acknowledge the current raw bytes (which also works for
                    // undecodable content) or clear the baseline if it is gone.
                    let bytes = shown_disk
                        .as_ref()
                        .filter(|disk| disk.path == path)
                        .map(|disk| tab.disk_version_bytes(&disk.text, disk.format))
                        .or_else(|| {
                            shell.with_conflicts(|manager| {
                                manager
                                    .baseline(document)
                                    .filter(|baseline| baseline.path == path)
                                    .map(|baseline| {
                                        tab.disk_version_bytes(&baseline.text, baseline.format)
                                    })
                            })
                        })
                        .or_else(|| rustpad_storage::files::read_exact(&path).ok());
                    match bytes {
                        Some(bytes) => tab.rebind_renamed_draft(&path, bytes),
                        None => tab.rebind_renamed_draft_missing(&path),
                    }
                }
                // Keep Local updated the disk baseline (and possibly the
                // path). Journal that metadata at the same editor revision so
                // a forced exit does not classify the draft against a stale
                // baseline or path.
                if let Some(runtime) = shell.session() {
                    runtime.submit_journal(&tab);
                }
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
                if let Some(runtime) = shell.session() {
                    runtime.discard_draft(&tab);
                }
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
            // A chmod that does not change file content is not a watcher
            // event, so re-read the path's restriction on every poll.
            if tab.refresh_filesystem_read_only() {
                shell.tabs().changed();
            }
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
            let encoding = tab.watch_encoding();
            let store = shell.store();
            // Share the viewer limit with the watcher and the decoder so a
            // growing file stays bounded even if it changes between opens.
            let large_view_bytes = shell.large_view_threshold();
            let had_save_as_conflict =
                shell.with_conflicts(|manager| manager.is_save_as_conflict(document));
            let outcome = shell.with_conflicts(|manager| {
                manager.poll_document_with_encoding(
                    WatchDocument {
                        id: document,
                        path: &path,
                        engine: tab.engine(),
                        dirty,
                        encoding,
                        large_view_bytes: Some(large_view_bytes),
                        native_disk: shell.uses_direct_disk(),
                    },
                    store.as_ref(),
                    &watcher,
                )
            });
            if outcome.is_some() && had_save_as_conflict {
                // A change to the tab's own file superseded a stale blocked
                // Save As target conflict; its prompt describes another file.
                self.remove_prompt(document);
            }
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
                Some(ChangeOutcome::TooLarge {
                    path: large_path,
                    len,
                    ..
                }) => {
                    self.switch_clean_tab_to_large_view(shell, &tab, &path, &large_path, len);
                }
                Some(ChangeOutcome::NeedsChoice(conflict)) if conflict.disk_too_large() => {
                    self.present_conflict(&conflict);
                    shell.show_status(
                        StatusKind::Error,
                        format!(
                            "{} grew past the large-file viewer limit; your unsaved text is kept and the disk version was not loaded",
                            conflict.path.display()
                        ),
                    );
                }
                Some(ChangeOutcome::NeedsChoice(conflict)) => {
                    self.present_conflict(&conflict);
                    let path = conflict.path.display();
                    let message = match conflict.disk_error.as_deref() {
                        Some(reason) => format!("{path} changed on disk. {reason}"),
                        None => format!(
                            "{path} changed on disk. Both versions are kept until you choose"
                        ),
                    };
                    shell.show_status(StatusKind::Error, message);
                }
            }
        }
    }

    /// Resolve a conflict whose external version is above the viewer
    /// threshold without reading it. Returns `false` for choices that the
    /// ordinary path already handles without disk reads (Compare, Cancel).
    fn resolve_oversized_conflict(
        self: &Rc<Self>,
        shell: &Rc<Shell>,
        tab: &Rc<Tab>,
        choice: ConflictChoice,
        tab_path: &std::path::Path,
        disk_path: &std::path::Path,
    ) -> bool {
        let document = tab.id();
        match choice {
            ConflictChoice::Compare | ConflictChoice::Cancel => false,
            ConflictChoice::ReloadDisk => {
                if shell.large_view_applicable(disk_path).is_none() {
                    self.poll_watchers(shell);
                    shell.show_status(StatusKind::Info, "The disk version changed again. Review the updated conflict before reloading");
                    return true;
                }
                match self.install_large_view_for(shell, tab, disk_path) {
                    Ok(()) => shell.show_status(
                        StatusKind::Info,
                        format!(
                            "Reloaded {} in the read-only large-file viewer; the local edits were discarded",
                            disk_path.display()
                        ),
                    ),
                    Err(error) => shell.show_status(
                        StatusKind::Error,
                        format!(
                            "Could not open {} in the large-file viewer: {error}; your text is kept",
                            disk_path.display()
                        ),
                    ),
                }
                true
            }
            ConflictChoice::KeepLocal => {
                if tab_path == disk_path {
                    // Keep the oversized marker and the old baselines: the
                    // unread disk version is not acknowledged, so a plain
                    // Save stays blocked until the user chooses Save As or
                    // the file shrinks back below the limit.
                    shell.with_conflicts(|manager| manager.take_pending(document));
                    shell.show_status(
                        StatusKind::Info,
                        format!(
                            "Kept the local buffer for {}; the large disk version was not read. Use Save As to keep your text in another file",
                            tab_path.display()
                        ),
                    );
                } else {
                    // A rename onto a large file: keep the text under its
                    // original name instead of following into a file that was
                    // never read. The old path is gone, so a later save
                    // recreates it; the large file is left untouched.
                    shell.with_conflicts(|manager| manager.forget_document(document));
                    if !tab_path.exists() {
                        tab.acknowledge_missing_disk(tab_path);
                    }
                    shell.show_status(
                        StatusKind::Info,
                        format!(
                            "Kept the local buffer as {}; the renamed file {} is too large to compare and was not followed",
                            tab_path.display(),
                            disk_path.display()
                        ),
                    );
                }
                if let Some(runtime) = shell.session() {
                    runtime.submit_journal(tab);
                }
                self.remove_prompt(document);
                shell.tabs().changed();
                shell.schedule_state_after_change();
                true
            }
        }
    }

    /// Replace an editor tab with the read-only large-file viewer for
    /// `large_path` without reading the file into a buffer. Any recovery
    /// record of the tab is discarded only after the viewer is installed, the
    /// same as an ordinary reload. Returns the error when the viewer could
    /// not be opened (the tab is then left untouched).
    fn install_large_view_for(
        &self,
        shell: &Shell,
        tab: &Rc<Tab>,
        large_path: &std::path::Path,
    ) -> Result<(), LargeViewInstallError> {
        let draft = tab.draft_id();
        let encoding = tab.watch_encoding();
        shell.install_large_view_into_typed(tab, large_path, encoding)?;
        if let Some(runtime) = shell.session() {
            if draft.is_some() {
                tab.set_draft_id(draft);
                runtime.discard_draft(tab);
                tab.set_draft_id(None);
            }
        }
        let document = tab.id();
        shell.with_conflicts(|manager| manager.forget_document(document));
        self.remove_prompt(document);
        shell.tabs().changed();
        if shell
            .current()
            .is_some_and(|active| active.id() == document)
        {
            shell.focus_editor();
        }
        shell.schedule_state_after_change();
        Ok(())
    }

    /// A clean tab's file grew past the viewer threshold: switch it to the
    /// viewer. When the viewer cannot be used (for example a non-UTF-8 codec)
    /// keep the small buffer and report the size instead of reading the file.
    fn switch_clean_tab_to_large_view(
        self: &Rc<Self>,
        shell: &Shell,
        tab: &Rc<Tab>,
        tab_path: &std::path::Path,
        large_path: &std::path::Path,
        len: u64,
    ) {
        let has_draft = tab.draft_id().is_some();
        if !has_draft
            && shell.with_conflicts(|manager| manager.wait_for_stable_viewer_size(tab.id()))
        {
            return;
        }
        let failure = if has_draft {
            None
        } else {
            match self.install_large_view_for(shell, tab, large_path) {
                Ok(()) => {
                    shell.show_status(
                        StatusKind::Info,
                        format!(
                            "{} grew to {len} bytes after an external change; it is now shown in the read-only large-file viewer",
                            large_path.display()
                        ),
                    );
                    return;
                }
                Err(error)
                    if error.is_stale()
                        && shell.with_conflicts(|manager| {
                            manager.defer_stale_viewer_open(tab.id())
                        }) =>
                {
                    return;
                }
                Err(error) => Some(error.to_string()),
            }
        };
        let change = if large_path == tab_path {
            crate::conflicts::ExternalChange::Modified
        } else {
            crate::conflicts::ExternalChange::Renamed {
                to: large_path.to_path_buf(),
            }
        };
        let conflict = shell.with_conflicts(|manager| {
            manager.retain_oversized_conflict(
                tab.id(),
                tab_path,
                change,
                tab.engine().text(),
                tab.is_dirty() || has_draft,
                failure.as_deref(),
            )
        });
        self.present_conflict(&conflict);
        let message = match failure {
            Some(error) => format!(
                "{} grew to {len} bytes and was not loaded; the large-file viewer could not open it: {error}",
                large_path.display()
            ),
            None => format!(
                "{} grew past the large-file viewer limit; your unsaved text is kept",
                tab_path.display()
            ),
        };
        shell.show_status(StatusKind::Error, message);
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
        let Some(shell) = weak.upgrade() else {
            return;
        };
        if !shell.guard_large_view_action(name) {
            return;
        }
        run(&shell);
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
        if !shell.guard_large_view_parameterized_action(name, Some(&target)) {
            return;
        }
        run(&shell, &target);
    });
    shell.actions().add_action(&action);
}

/// Find the top-level GTK menu model for `slot` so later wiring can add real
/// menu entries alongside the registry items.
pub(crate) fn slot_menu(shell: &Shell, slot: crate::shell::MenuSlot) -> Option<gtk::gio::Menu> {
    let model = shell.menu_model();
    let wanted = slot.label();
    let bare = wanted.trim_start_matches('_');
    for index in 0..model.n_items() {
        let matches = model
            .item_attribute_value(index, "label", None)
            .and_then(|value| value.str().map(str::to_owned))
            .is_some_and(|label| label == wanted || label.trim_start_matches('_') == bare);
        if matches {
            return model
                .item_link(index, "submenu")
                .and_then(|link| link.downcast::<gtk::gio::Menu>().ok());
        }
    }
    None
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

    /// A shell with a small large-file viewer threshold so the watcher can be
    /// driven past it with a few KiB.
    fn new_shell_with_viewer_threshold(threshold: u64) -> (gtk::Window, Rc<Shell>) {
        let window = gtk::Window::new();
        let shell = Shell::new(&window);
        crate::wiring::performance::install_performance_with(
            &shell,
            crate::wiring::performance::PerformancePolicy {
                large_file_bytes: threshold,
                large_view_bytes: threshold,
                window_bytes: 1024,
                ..crate::wiring::performance::PerformancePolicy::default()
            },
        );
        crate::wiring::core::install_wiring(&shell);
        shell.present();
        pump();
        (window, shell)
    }

    /// Regression (T091 fix-17): a clean watched file that grows past the
    /// viewer threshold switches to the large-file viewer. When the viewer
    /// cannot open it (an explicit non-UTF-8 codec), the oversized conflict
    /// must keep the tab's real buffer text as its local side, present one
    /// prompt and report why, without reading the large file. Keep Local then
    /// clears the prompt and leaves the text untouched.
    #[test]
    fn t091_watched_growth_switches_to_viewer_or_keeps_local_text() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("grow-large");
            let threshold = 4096u64;
            let (window, shell) = new_shell_with_viewer_threshold(threshold);
            let modes = shell.file_modes().expect("file modes installed");

            // UTF-8: the clean tab becomes the bounded viewer.
            let utf8 = scratch.path("grow.log");
            fs::write(&utf8, "small\n").unwrap();
            let tab = shell.open_path(&utf8).unwrap();
            assert!(!tab.is_large_view());
            assert!(!tab.is_dirty());
            let grown = "grown line alpha beta\n".repeat(512);
            assert!(grown.len() as u64 > threshold);
            fs::write(&utf8, &grown).unwrap();
            modes.poll_watchers(&shell);
            assert!(
                !tab.is_large_view(),
                "the first observation keeps the existing buffer"
            );
            assert_eq!(tab.engine().text(), "small\n");
            modes.poll_watchers(&shell);
            assert!(tab.is_large_view(), "grown clean file switches to viewer");
            assert_eq!(
                tab.large_view().unwrap().viewer().file_len(),
                grown.len() as u64
            );
            assert!(tab.engine().text().is_empty(), "no full GTK buffer");
            assert!(shell.conflict_manager().pending(tab.id()).is_none());
            assert!(!modes.has_prompt(tab.id()));
            assert!(shell
                .status_label()
                .text()
                .contains("read-only large-file viewer"));

            // Windows-1254: the viewer refuses the codec, so the tab keeps its
            // buffer and the conflict carries that buffer as local text.
            let legacy = scratch.path("turkce.txt");
            let text = "İzmir ışık\n";
            fs::write(&legacy, Encoding::Windows1254.encode(text).unwrap()).unwrap();
            let tab = shell
                .open_path_with_encoding(&legacy, Some(Encoding::Windows1254))
                .unwrap();
            assert_eq!(tab.engine().text(), text);
            assert!(!tab.is_dirty());
            let big = Encoding::Windows1254.encode(&text.repeat(1024)).unwrap();
            assert!(big.len() as u64 > threshold);
            fs::write(&legacy, &big).unwrap();
            modes.poll_watchers(&shell);
            modes.poll_watchers(&shell);
            assert!(!tab.is_large_view(), "viewer must not replace the tab");
            assert_eq!(tab.engine().text(), text, "buffer kept");
            {
                let manager = shell.conflict_manager();
                let conflict = manager
                    .pending(tab.id())
                    .expect("oversized conflict retained");
                assert!(conflict.disk_too_large());
                assert!(conflict.disk.is_none(), "large file was not read");
                assert_eq!(conflict.local, text, "local side is the buffer text");
                assert!(!conflict.dirty);
                assert!(conflict
                    .disk_error
                    .as_deref()
                    .is_some_and(|message| message.contains("UTF-8 only")));
            }
            assert!(modes.has_prompt(tab.id()));
            assert!(shell
                .status_label()
                .text()
                .contains("the large-file viewer could not open it"));

            // A repeated poll neither duplicates the conflict nor re-reads.
            modes.poll_watchers(&shell);
            assert_eq!(shell.conflict_manager().pending_conflicts().len(), 1);

            modes.resolve_conflict(tab.id(), ConflictChoice::KeepLocal);
            assert!(shell.conflict_manager().pending(tab.id()).is_none());
            assert!(!modes.has_prompt(tab.id()));
            assert_eq!(tab.engine().text(), text);
            assert!(!tab.is_large_view());
            window.destroy();
        });
    }

    #[test]
    fn t086_closing_documents_releases_saved_disk_baselines() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("close-baselines");
            let (window, shell) = new_shell(&scratch);
            let path = scratch.path("doc.txt");
            fs::write(&path, "original\n".repeat(8192)).unwrap();

            for _ in 0..4 {
                let tab = shell.open_path(&path).unwrap();
                let document = tab.id();
                assert!(shell.conflict_manager().baseline(document).is_some());
                window.activate_action("win.close-tab", None).unwrap();
                assert!(shell.tabs().tab(document).is_none());
                assert!(shell.conflict_manager().baseline(document).is_none());
                assert!(shell.conflict_manager().pending(document).is_none());
            }
            window.destroy();
        });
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
