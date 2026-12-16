//! Read-only and log-follow actions (T065).

use std::rc::Rc;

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
        let read_only = !tab.is_read_only();
        tab.set_read_only(read_only);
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
            tab.stop_follow();
            shell.show_status(StatusKind::Info, "Stopped following");
            shell.tabs().changed();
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
        if shell.current().is_some_and(|tab| tab.stop_follow()) {
            shell.show_status(StatusKind::Info, "Stopped following");
            shell.tabs().changed();
            shell.focus_editor();
        } else {
            shell.show_status(StatusKind::Info, "Not following a log");
        }
    };
    add_action(shell, FOLLOW_STOP, stop);
    add_action(shell, STOP_FOLLOW, stop);
}
