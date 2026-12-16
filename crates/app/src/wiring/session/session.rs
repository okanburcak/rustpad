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
            let Some(shell) = weak_shell.upgrade() else {
                return;
            };
            if let Some(runtime) = shell.session() {
                if let Some(tab) = weak_tab.upgrade() {
                    runtime.submit_journal(&tab);
                }
            }
            if let Some(controller) = weak_self.upgrade() {
                controller.schedule_state(&shell);
            }
        });
        let weak_shell = Rc::downgrade(shell);
        let weak_self = Rc::downgrade(self);
        tab.engine().buffer().connect_mark_set(move |_, _, _| {
            if let (Some(shell), Some(controller)) = (weak_shell.upgrade(), weak_self.upgrade()) {
                controller.schedule_state(&shell);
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
                    runtime.submit_state(&shell.tabs());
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
                recents.note_closed(&path);
            }
        }
    }
    if let Some(runtime) = shell.session() {
        // A dirty tab reaches close only after an explicit Discard (or after
        // Save made it clean). Only discard recovery content in the first case.
        if tab.is_dirty() {
            runtime.discard_draft(tab);
        }
    }
}
