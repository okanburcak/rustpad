//! Session listeners and debounced background persistence (T065).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;

use crate::ports::{DocumentId, StatusKind};
use crate::shell::{Shell, Tab};

/// Live controller connecting a shell's tabs and buffers to the session
/// runtime. It only queues background snapshots; disk I/O never runs on the
/// GTK thread during editing.
pub struct SessionController {
    pending_state: Cell<bool>,
    pending_journal: RefCell<HashSet<DocumentId>>,
    attached: RefCell<HashSet<DocumentId>>,
}

/// Restore the session profile at `root` into `shell` and start listeners.
pub fn install_session(shell: &Rc<Shell>, root: Option<&Path>) -> Vec<String> {
    let messages = crate::session::restore_shell(shell, root);
    install_session_controller(shell);
    messages
}

/// Attach the session controller to an already-created shell (idempotent).
pub fn install_session_controller(shell: &Rc<Shell>) -> Rc<SessionController> {
    if let Some(existing) = shell.session_controller() {
        return existing;
    }
    let controller = Rc::new(SessionController {
        pending_state: Cell::new(false),
        pending_journal: RefCell::default(),
        attached: RefCell::default(),
    });
    shell.attach_session_controller(controller.clone());
    controller.start(shell);
    controller
}

impl SessionController {
    fn start(self: &Rc<Self>, shell: &Rc<Shell>) {
        for tab in shell.tabs().tabs() {
            self.attach_tab(shell, &tab);
        }

        let weak_shell = Rc::downgrade(shell);
        let weak_self = Rc::downgrade(self);
        shell
            .tabs()
            .notebook()
            .connect_page_added(move |_, page, _| {
                let (Some(shell), Some(controller)) = (weak_shell.upgrade(), weak_self.upgrade())
                else {
                    return;
                };
                if let Some(tab) = shell.tabs().tab_for_page(page) {
                    controller.attach_tab(&shell, &tab);
                }
                controller.schedule_state(&shell);
            });

        for signal in 0..3 {
            let weak_shell = Rc::downgrade(shell);
            let weak_self = Rc::downgrade(self);
            match signal {
                0 => {
                    shell.tabs().notebook().connect_switch_page(move |_, _, _| {
                        if let (Some(shell), Some(controller)) =
                            (weak_shell.upgrade(), weak_self.upgrade())
                        {
                            controller.schedule_state(&shell);
                        }
                    });
                }
                1 => {
                    shell
                        .tabs()
                        .notebook()
                        .connect_page_reordered(move |_, _, _| {
                            if let (Some(shell), Some(controller)) =
                                (weak_shell.upgrade(), weak_self.upgrade())
                            {
                                controller.schedule_state(&shell);
                            }
                        });
                }
                _ => {
                    shell
                        .tabs()
                        .notebook()
                        .connect_page_removed(move |_, _, _| {
                            if let (Some(shell), Some(controller)) =
                                (weak_shell.upgrade(), weak_self.upgrade())
                            {
                                controller.schedule_state(&shell);
                            }
                        });
                }
            }
        }

        let weak_shell = Rc::downgrade(shell);
        shell.tabs().set_close_listener(Rc::new(move |tab| {
            if let Some(shell) = weak_shell.upgrade() {
                close_tab_hooks(&shell, tab);
            }
        }));

        // Poll journal writer events on the GTK thread without blocking.
        let weak_shell = Rc::downgrade(shell);
        let _ = glib::timeout_add_local(Duration::from_millis(100), move || {
            let Some(shell) = weak_shell.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if let Some(runtime) = shell.session() {
                if let Some(warning) = runtime.poll_journal_events() {
                    shell.show_status(StatusKind::Error, warning);
                }
            }
            glib::ControlFlow::Continue
        });
    }

    fn attach_tab(self: &Rc<Self>, shell: &Rc<Shell>, tab: &Rc<Tab>) {
        if !self.attached.borrow_mut().insert(tab.id()) {
            return;
        }
        let weak_shell = Rc::downgrade(shell);
        let weak_tab = Rc::downgrade(tab);
        let weak_self = Rc::downgrade(self);
        tab.engine().buffer().connect_changed(move |_| {
            let (Some(shell), Some(tab), Some(controller)) = (
                weak_shell.upgrade(),
                weak_tab.upgrade(),
                weak_self.upgrade(),
            ) else {
                return;
            };
            // `changed` can fire before GtkTextBuffer has updated its modified
            // flag or before a load/reload finishes updating the saved text.
            // Defer the dirty check to idle so edits are journaled reliably
            // without turning clean loads or self-reloads into drafts.
            controller.schedule_journal(&shell, &tab);
            controller.schedule_state(&shell);
        });
        let weak_shell = Rc::downgrade(shell);
        let weak_self = Rc::downgrade(self);
        tab.engine().buffer().connect_mark_set(move |_, _, _| {
            if let (Some(shell), Some(controller)) = (weak_shell.upgrade(), weak_self.upgrade()) {
                controller.schedule_state(&shell);
            }
        });
    }

    /// Queue one journal snapshot for a document after the current GTK
    /// operation completes. Coalesces bursts per document and never performs
    /// disk I/O on the GTK thread.
    fn schedule_journal(self: &Rc<Self>, shell: &Rc<Shell>, tab: &Rc<Tab>) {
        let document = tab.id();
        if !self.pending_journal.borrow_mut().insert(document) {
            return;
        }
        let weak_shell = Rc::downgrade(shell);
        let weak_tab = Rc::downgrade(tab);
        let weak_self = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(controller) = weak_self.upgrade() {
                controller.pending_journal.borrow_mut().remove(&document);
            }
            let (Some(shell), Some(tab)) = (weak_shell.upgrade(), weak_tab.upgrade()) else {
                return;
            };
            // A queued edit can outlive the closed tab's journal cleanup.
            if shell.tabs().tab(document).is_none() {
                return;
            }
            if let Some(runtime) = shell.session() {
                runtime.submit_journal(&tab);
            }
        });
    }

    /// Queue one background state snapshot after a short coalescing delay.
    pub fn schedule_state(self: &Rc<Self>, shell: &Rc<Shell>) {
        if self.pending_state.replace(true) {
            return;
        }
        let weak_shell = Rc::downgrade(shell);
        let weak_self = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(60), move || {
            if let Some(controller) = weak_self.upgrade() {
                controller.pending_state.set(false);
            }
            if let Some(shell) = weak_shell.upgrade() {
                if let Some(runtime) = shell.session() {
                    runtime.submit_state(shell.tabs());
                }
            }
        });
    }

    pub fn is_attached(&self, document: DocumentId) -> bool {
        self.attached.borrow().contains(&document)
    }
}

fn close_tab_hooks(shell: &Rc<Shell>, tab: &Tab) {
    if let Some(recents) = shell.recents() {
        if let Some(path) = tab.path() {
            if path.exists() || shell.uses_direct_disk() {
                recents
                    .note_closed_with_encoding(&path, Some(tab.document_encoding().decoded_as()));
            }
        }
    }
    if let Some(runtime) = shell.session() {
        // A dirty tab reaches close only after an explicit Discard (or after
        // Save made it clean). A clean tab can still carry a stale recovery
        // record after undoing back to the saved text; remove it on close too.
        if tab.is_dirty() || tab.draft_id().is_some() {
            runtime.discard_draft(tab);
        }
    }
}
