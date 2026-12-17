//! Read-only and log-follow actions (T065).

use std::rc::Rc;

use gtk::prelude::MenuModelExt;

use crate::ports::StatusKind;
use crate::shell::Shell;

use super::add_action;

pub const TOGGLE_READ_ONLY: &str = "toggle-read-only";
pub const READ_ONLY: &str = "read-only";
pub const FOLLOW_LOG: &str = "follow-log";
pub const FOLLOW_ALIAS: &str = "follow";
pub const TOGGLE_FOLLOW: &str = "toggle-follow";
pub const FOLLOW_PAUSE: &str = "follow-pause";
pub const PAUSE_FOLLOW: &str = "pause-follow";
pub const FOLLOW_RESUME: &str = "follow-resume";
pub const RESUME_FOLLOW: &str = "resume-follow";
pub const FOLLOW_STOP: &str = "follow-stop";
pub const STOP_FOLLOW: &str = "stop-follow";

pub fn install_files(shell: &Rc<Shell>) {
    let toggle = |shell: &Rc<Shell>| {
        let Some(tab) = shell.current() else {
            return;
        };
        let read_only = match tab.toggle_read_only() {
            Ok(read_only) => read_only,
            Err(error) => {
                shell.show_status(StatusKind::Error, error);
                return;
            }
        };
        shell.show_status(
            StatusKind::Info,
            format!(
                "{} is now {}",
                tab.title(),
                if read_only { "read-only" } else { "editable" }
            ),
        );
        shell.tabs().changed();
        if !read_only {
            shell.focus_editor();
        }
    };
    add_action(shell, TOGGLE_READ_ONLY, toggle);
    add_action(shell, READ_ONLY, toggle);

    let start_follow = |shell: &Rc<Shell>| {
        let Some(tab) = shell.current() else {
            return;
        };
        match tab.start_follow() {
            Ok(()) => {
                shell.show_status(
                    StatusKind::Info,
                    format!("Following {} (read-only)", tab.title()),
                );
                shell.tabs().changed();
                shell.schedule_state_after_change();
            }
            Err(error) => shell.show_status(StatusKind::Error, error),
        }
    };
    add_action(shell, FOLLOW_LOG, start_follow);
    add_action(shell, FOLLOW_ALIAS, start_follow);
    add_action(shell, "follow-start", start_follow);
    add_action(shell, "start-follow", start_follow);
    add_action(shell, TOGGLE_FOLLOW, |shell| {
        let Some(tab) = shell.current() else {
            return;
        };
        if tab.is_following() {
            stop_follow_tab(shell, &tab);
        } else {
            match tab.start_follow() {
                Ok(()) => {
                    shell.show_status(
                        StatusKind::Info,
                        format!("Following {} (read-only)", tab.title()),
                    );
                    shell.tabs().changed();
                }
                Err(error) => shell.show_status(StatusKind::Error, error),
            }
        }
    });

    let pause = |shell: &Rc<Shell>| {
        if shell.current().is_some_and(|tab| tab.pause_follow()) {
            shell.show_status(StatusKind::Info, "Follow paused");
        } else {
            shell.show_status(StatusKind::Info, "Not following a log");
        }
    };
    add_action(shell, FOLLOW_PAUSE, pause);
    add_action(shell, PAUSE_FOLLOW, pause);
    let resume = |shell: &Rc<Shell>| {
        if shell.current().is_some_and(|tab| tab.resume_follow()) {
            shell.show_status(StatusKind::Info, "Follow resumed");
        } else {
            shell.show_status(StatusKind::Info, "Not following a log");
        }
    };
    add_action(shell, FOLLOW_RESUME, resume);
    add_action(shell, RESUME_FOLLOW, resume);
    let stop = |shell: &Rc<Shell>| {
        let stopped = shell
            .current()
            .is_some_and(|tab| stop_follow_tab(shell, &tab));
        if stopped {
            shell.focus_editor();
        } else {
            shell.show_status(StatusKind::Info, "Not following a log");
        }
    };
    add_action(shell, FOLLOW_STOP, stop);
    add_action(shell, STOP_FOLLOW, stop);
    install_file_mode_menu(shell);
}

/// Stop following `tab` and report the result. A retained view that differs
/// from the full file is detached by `Tab::stop_follow` into an untitled
/// snapshot; journal it right away (the detach changes no text, so no buffer
/// change would queue it) and record the path change in the session state.
fn stop_follow_tab(shell: &Rc<Shell>, tab: &Rc<crate::shell::Tab>) -> bool {
    let source = tab.path();
    if !tab.stop_follow() {
        return false;
    }
    match source.filter(|_| tab.path().is_none()) {
        Some(source) => {
            if let Some(runtime) = shell.session() {
                runtime.submit_journal(tab);
            }
            shell.show_status(
                StatusKind::Info,
                format!(
                    "Stopped following; the shown log tail is now an unsaved snapshot \
                     ({}) detached from {}. Use Save As to keep it.",
                    tab.title(),
                    source.display()
                ),
            );
        }
        None => shell.show_status(StatusKind::Info, "Stopped following"),
    }
    shell.tabs().changed();
    shell.schedule_state_after_change();
    true
}

/// Add the File read-only toggle and Tools > Follow Log entries.
fn install_file_mode_menu(shell: &Shell) {
    if let Some(file_menu) = super::slot_menu(shell, crate::shell::MenuSlot::File) {
        let present = (0..file_menu.n_items()).any(|index| {
            file_menu
                .item_attribute_value(index, "action", None)
                .and_then(|value| value.str().map(str::to_owned))
                .is_some_and(|action| action == format!("win.{TOGGLE_READ_ONLY}"))
        });
        if !present {
            let action = format!("win.{TOGGLE_READ_ONLY}");
            file_menu.append(Some("Read-Only _Mode"), Some(action.as_str()));
        }
    }
    if let Some(tools_menu) = super::slot_menu(shell, crate::shell::MenuSlot::Tools) {
        for index in 0..tools_menu.n_items() {
            let present = tools_menu
                .item_attribute_value(index, "label", None)
                .and_then(|value| value.str().map(str::to_owned))
                .is_some_and(|label| label.replace('_', "") == "Follow Log");
            if present {
                return;
            }
        }
        let follow_menu = gtk::gio::Menu::new();
        let follow = format!("win.{FOLLOW_LOG}");
        let pause = format!("win.{FOLLOW_PAUSE}");
        let resume = format!("win.{FOLLOW_RESUME}");
        let stop = format!("win.{FOLLOW_STOP}");
        follow_menu.append(Some("_Follow Log"), Some(follow.as_str()));
        follow_menu.append(Some("_Pause Following"), Some(pause.as_str()));
        follow_menu.append(Some("_Resume Following"), Some(resume.as_str()));
        follow_menu.append(Some("_Stop Following"), Some(stop.as_str()));
        tools_menu.append_submenu(Some("F_ollow Log"), &follow_menu);
    }
}
