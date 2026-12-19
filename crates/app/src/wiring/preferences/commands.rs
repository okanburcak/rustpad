//! Configured user commands wired to explicit editor actions (T098).
//!
//! Settings store `[[tools.commands]]` entries; installing preferences never
//! starts a process.  Each configured command appears under Tools > User
//! Commands and is launched only through the explicit `win.user-command`
//! action.  Arguments are passed straight to the process API as separate argv
//! values, runtime and output are bounded by the settings limits, and the
//! worker thread keeps slow commands off the GTK thread while cancellation
//! reaches the process promptly.

use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, TryRecvError};
use std::thread;
use std::time::Duration;

use gtk::gio;
use gtk::glib;

use rustpad_search::Cancellation;
use rustpad_settings::config::{UserCommand as SettingsUserCommand, MAX_USER_COMMANDS};
use rustpad_tools::user_commands::{
    DocumentContext, RunLimits, RunResult, UserCommand as ToolUserCommand,
};

use crate::ports::StatusKind;
use crate::shell::Shell;

use super::PreferencesWiring;

/// Result of one explicit configured command run, including failures and
/// bounded output, retained for the status area and inspection.
#[derive(Clone, Debug)]
pub struct UserCommandReport {
    pub id: String,
    pub label: String,
    pub invocation: Option<String>,
    pub result: Result<RunResult, String>,
}

impl UserCommandReport {
    pub fn is_success(&self) -> bool {
        self.result.as_ref().is_ok_and(|result| result.is_success())
    }

    pub fn is_cancelled(&self) -> bool {
        self.result
            .as_ref()
            .is_ok_and(|result| result.is_cancelled())
    }

    pub fn is_timed_out(&self) -> bool {
        self.result
            .as_ref()
            .is_ok_and(|result| result.is_timed_out())
    }

    pub fn status_message(&self) -> String {
        match &self.result {
            Ok(result) => result.status_message(),
            Err(message) => message.clone(),
        }
    }

    pub fn stdout_text(&self) -> Option<&str> {
        self.result
            .as_ref()
            .ok()
            .map(|result| result.stdout.text.as_str())
    }

    pub fn stderr_text(&self) -> Option<&str> {
        self.result
            .as_ref()
            .ok()
            .map(|result| result.stderr.text.as_str())
    }
}

pub(super) struct CommandRuntime {
    menu: Option<gio::Menu>,
    running: HashMap<u64, Cancellation>,
    next_run: u64,
    last_report: Option<UserCommandReport>,
    last_message: Option<String>,
}

impl CommandRuntime {
    pub(super) fn new(menu: Option<gio::Menu>) -> Self {
        Self {
            menu,
            running: HashMap::new(),
            next_run: 1,
            last_report: None,
            last_message: None,
        }
    }

    pub(super) fn menu(&self) -> Option<&gio::Menu> {
        self.menu.as_ref()
    }

    pub(super) fn last_report(&self) -> Option<&UserCommandReport> {
        self.last_report.as_ref()
    }

    pub(super) fn last_message(&self) -> Option<&str> {
        self.last_message.as_deref()
    }
}

/// Convert one settings-model command to the explicit launcher type.
pub fn tool_command(command: &SettingsUserCommand) -> ToolUserCommand {
    ToolUserCommand::new(command.program.clone())
        .with_name(command.label.clone())
        .with_args(command.args.clone())
}

/// Bounded run limits from a settings command.
pub fn run_limits(command: &SettingsUserCommand) -> RunLimits {
    let timeout_ms = command.timeout_ms.clamp(1, 3_600_000);
    let max_output_bytes = command.max_output_bytes.clamp(1, 1 << 30);
    RunLimits::default()
        .with_timeout(Duration::from_millis(timeout_ms))
        .with_max_output_bytes(usize::try_from(max_output_bytes).unwrap_or(1024 * 1024))
}

fn quote_target(id: &str) -> String {
    if !id.is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        format!("win.user-command::{id}")
    } else {
        let escaped = id.replace('\\', "\\\\").replace('\'', "\\'");
        format!("win.user-command('{escaped}')")
    }
}

fn truncate_for_status(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim_end();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn describe_result(
    command: &SettingsUserCommand,
    report: &UserCommandReport,
) -> (StatusKind, String) {
    let label = if command.label.is_empty() {
        command.id.as_str()
    } else {
        command.label.as_str()
    };
    match &report.result {
        Err(message) => (StatusKind::Error, format!("Command {label}: {message}")),
        Ok(result) => {
            let mut parts = vec![format!("Command {label}: {}", result.status_message())];
            if !result.stdout.text.is_empty() {
                let text = truncate_for_status(&result.stdout.text, 400);
                parts.push(format!("stdout: {text}"));
            }
            if !result.stderr.text.is_empty() {
                let text = truncate_for_status(&result.stderr.text, 400);
                parts.push(format!("stderr: {text}"));
            }
            if result.stdout.truncated {
                parts.push(format!(
                    "stdout truncated after {} of {} bytes",
                    result.stdout.text.len(),
                    result.stdout.total_bytes
                ));
            }
            if result.stderr.truncated {
                parts.push(format!(
                    "stderr truncated after {} of {} bytes",
                    result.stderr.text.len(),
                    result.stderr.total_bytes
                ));
            }
            let kind = if result.is_success() {
                StatusKind::Info
            } else {
                StatusKind::Error
            };
            (kind, parts.join(" · "))
        }
    }
}

impl PreferencesWiring {
    /// Current draft configured commands.
    pub fn user_commands(&self) -> Vec<SettingsUserCommand> {
        self.session.borrow().draft().tools.user_commands.clone()
    }

    /// Last completed explicit command run, if any.
    pub fn last_user_command_report(&self) -> Option<UserCommandReport> {
        self.commands.borrow().last_report().cloned()
    }

    /// Last command status line (shown by the preferences tools page).
    pub fn user_command_status(&self) -> Option<String> {
        self.commands.borrow().last_message().map(str::to_owned)
    }

    /// Add or replace one configured command in the draft.  This never starts
    /// a process; the menu entry is rebuilt for the explicit action.
    pub fn upsert_user_command(&self, mut command: SettingsUserCommand) -> Result<(), String> {
        command.id = command.id.trim().to_owned();
        command.label = command.label.trim().to_owned();
        if command.label.is_empty() {
            command.label.clone_from(&command.id);
        }
        command.validate()?;
        {
            let mut session = self.session.borrow_mut();
            let commands = &mut session.draft_mut().tools.user_commands;
            if let Some(existing) = commands
                .iter_mut()
                .find(|candidate| candidate.id == command.id)
            {
                *existing = command;
            } else {
                if commands.len() >= MAX_USER_COMMANDS {
                    return Err(format!(
                        "RustPad supports up to {MAX_USER_COMMANDS} user commands"
                    ));
                }
                commands.push(command);
            }
        }
        self.refresh_user_command_menu();
        self.notify_dialog();
        Ok(())
    }

    /// Remove one configured command from the draft.
    pub fn remove_user_command(&self, id: &str) -> bool {
        let removed = {
            let mut session = self.session.borrow_mut();
            let before = session.draft().tools.user_commands.len();
            session
                .draft_mut()
                .tools
                .user_commands
                .retain(|command| command.id != id);
            before != session.draft().tools.user_commands.len()
        };
        if removed {
            self.refresh_user_command_menu();
            self.notify_dialog();
        }
        removed
    }

    /// Rebuild the Tools > User Commands submenu from the draft settings.
    pub fn refresh_user_command_menu(&self) {
        let commands = self.user_commands();
        let runtime = self.commands.borrow();
        let Some(menu) = runtime.menu() else {
            return;
        };
        menu.remove_all();
        if commands.is_empty() {
            let item = gio::MenuItem::new(Some("No user commands configured"), None);
            menu.append_item(&item);
        } else {
            for command in &commands {
                let label = if command.label.is_empty() {
                    command.id.as_str()
                } else {
                    command.label.as_str()
                };
                let detailed = quote_target(&command.id);
                let item = gio::MenuItem::new(Some(label), Some(&detailed));
                menu.append_item(&item);
            }
            let cancel = gio::MenuItem::new(
                Some("Cancel Running Command"),
                Some("win.cancel-user-command"),
            );
            menu.append_item(&cancel);
        }
    }

    fn next_command_run_id(&self) -> u64 {
        let mut runtime = self.commands.borrow_mut();
        let id = runtime.next_run;
        runtime.next_run = runtime.next_run.saturating_add(1);
        id
    }

    /// Start one configured command through an explicit editor action.  The
    /// process runs on a worker thread; the result updates the status area and
    /// is retained in [`Self::last_user_command_report`].
    pub fn start_user_command(self: &Rc<Self>, id: &str) -> bool {
        let Some(shell) = self.shell() else {
            return false;
        };
        let Some(command) = self
            .session
            .borrow()
            .draft()
            .tools
            .user_commands
            .iter()
            .find(|command| command.id == id)
            .cloned()
        else {
            shell.show_status(
                StatusKind::Error,
                format!("User command `{id}` is not configured"),
            );
            return false;
        };
        let tool = tool_command(&command);
        let context = DocumentContext::from_path(shell.current().and_then(|tab| tab.path()));
        let invocation = match tool.invocation(&context) {
            Ok(invocation) => invocation,
            Err(error) => {
                let report = UserCommandReport {
                    id: command.id.clone(),
                    label: command.label.clone(),
                    invocation: None,
                    result: Err(error.to_string()),
                };
                self.record_user_command_outcome(&shell, &command, report);
                return false;
            }
        };
        let preview = invocation.preview();
        let limits = run_limits(&command);
        let cancellation = Cancellation::default();
        let run_id = self.next_command_run_id();
        self.commands
            .borrow_mut()
            .running
            .insert(run_id, cancellation.clone());
        if let Some(ui) = shell.jobs_ui() {
            ui.begin_activity(run_id, format!("Command: {}", tool.display_name()));
        }
        let (sender, receiver) = mpsc::channel();
        let worker_cancel = cancellation.clone();
        let spawn = thread::Builder::new()
            .name("rustpad-user-command".into())
            .spawn(move || {
                let result = invocation.run_explicit(&worker_cancel, &limits);
                let _ = sender.send(result);
            });
        if let Err(error) = spawn {
            self.commands.borrow_mut().running.remove(&run_id);
            if let Some(ui) = shell.jobs_ui() {
                ui.finish_activity(run_id);
            }
            let report = UserCommandReport {
                id: command.id.clone(),
                label: command.label.clone(),
                invocation: Some(preview),
                result: Err(format!("could not start command worker: {error}")),
            };
            self.record_user_command_outcome(&shell, &command, report);
            return false;
        }

        let weak: Weak<PreferencesWiring> = Rc::downgrade(self);
        let command_for_finish = command.clone();
        let preview_for_finish = preview;
        let _ = glib::timeout_add_local(Duration::from_millis(10), move || {
            match receiver.try_recv() {
                Ok(result) => {
                    if let Some(wiring) = weak.upgrade() {
                        wiring.complete_user_command(
                            run_id,
                            &command_for_finish,
                            preview_for_finish.clone(),
                            Ok(result),
                        );
                    }
                    glib::ControlFlow::Break
                }
                Err(TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(TryRecvError::Disconnected) => {
                    if let Some(wiring) = weak.upgrade() {
                        wiring.complete_user_command(
                            run_id,
                            &command_for_finish,
                            preview_for_finish.clone(),
                            Err("command worker stopped without a result".to_owned()),
                        );
                    }
                    glib::ControlFlow::Break
                }
            }
        });
        true
    }

    fn complete_user_command(
        &self,
        run_id: u64,
        command: &SettingsUserCommand,
        preview: String,
        result: Result<RunResult, String>,
    ) {
        self.commands.borrow_mut().running.remove(&run_id);
        let Some(shell) = self.shell() else {
            return;
        };
        if let Some(ui) = shell.jobs_ui() {
            ui.finish_activity(run_id);
        }
        let report = UserCommandReport {
            id: command.id.clone(),
            label: command.label.clone(),
            invocation: Some(preview),
            result,
        };
        self.record_user_command_outcome(&shell, command, report);
    }

    fn record_user_command_outcome(
        &self,
        shell: &Shell,
        command: &SettingsUserCommand,
        report: UserCommandReport,
    ) {
        let (kind, message) = describe_result(command, &report);
        {
            let mut runtime = self.commands.borrow_mut();
            runtime.last_message = Some(message.clone());
            runtime.last_report = Some(report);
        }
        shell.show_status(kind, message);
        self.notify_dialog();
    }

    /// Run one configured command synchronously against the current document
    /// context.  This is the direct test/integration entry point; the UI action
    /// uses the worker-thread path above.
    pub fn run_user_command_blocking(&self, id: &str) -> Option<UserCommandReport> {
        let shell = self.shell()?;
        let command = self
            .session
            .borrow()
            .draft()
            .tools
            .user_commands
            .iter()
            .find(|command| command.id == id)
            .cloned()?;
        let tool = tool_command(&command);
        let context = DocumentContext::from_path(shell.current().and_then(|tab| tab.path()));
        let (preview, result) = match tool.invocation(&context) {
            Ok(invocation) => {
                let preview = invocation.preview();
                let result =
                    invocation.run_explicit(&Cancellation::default(), &run_limits(&command));
                (Some(preview), Ok(result))
            }
            Err(error) => (None, Err(error.to_string())),
        };
        let report = UserCommandReport {
            id: command.id.clone(),
            label: command.label.clone(),
            invocation: preview,
            result,
        };
        self.record_user_command_outcome(&shell, &command, report.clone());
        Some(report)
    }

    /// Cancel every running configured command.  Returns how many tokens were
    /// signalled.
    pub fn cancel_user_commands(&self) -> usize {
        let cancellations: Vec<Cancellation> =
            self.commands.borrow().running.values().cloned().collect();
        for cancellation in &cancellations {
            cancellation.cancel();
        }
        cancellations.len()
    }

    /// True while at least one configured command is running.
    pub fn has_running_user_command(&self) -> bool {
        !self.commands.borrow().running.is_empty()
    }
}
