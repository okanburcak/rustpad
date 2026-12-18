//! Explicit, user-configured commands (T096).
//!
//! A [`UserCommand`] stores a program, an argument list and an optional working
//! directory. Nothing in this module launches a process while a document is
//! opened, loaded, formatted or inspected:
//!
//! * [`UserCommand::invocation`] and [`UserCommand::preview`] are pure and only
//!   expand placeholders and render the command for display;
//! * [`UserCommand::run_explicit`] / [`Invocation::run_explicit`] are the only
//!   functions that spawn a process. Callers invoke them from an explicit
//!   editor action (a menu item or command palette entry), never as a side
//!   effect of opening a document.
//!
//! Arguments are passed directly to the process API as an argv array. No
//! shell, shell splitting or string concatenation is involved. In an argument
//! template, `{file}` expands to the current document path and `{dir}` to its
//! parent directory (falling back to the configured working directory); the
//! replaced path stays inside that single argument, preserving spaces and
//! Unicode. Other braces are left untouched so filters and format strings do
//! not need escaping.
//!
//! Runs capture bounded stdout and stderr, a runtime limit and cancellation.
//! `Cancellation` is the shared editor cancellation token. A cancelled,
//! timed-out, failed or unspawnable command never produces an edit through
//! [`output_edit`] / [`RunResult::output_edit`], so document contents remain
//! unchanged unless a successful run is explicitly applied against the
//! current document revision.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Read};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use rustpad_contracts::{CommandError, Edit, Selection, Version};

pub use rustpad_search::Cancellation;

/// Path placeholder expanded inside an argument template.
pub const FILE_PLACEHOLDER: &str = "{file}";
/// Directory placeholder expanded inside an argument template.
pub const DIR_PLACEHOLDER: &str = "{dir}";

/// Default runtime limit for one command invocation.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Default maximum number of bytes retained for each output stream.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// How often a running child is checked for exit, cancellation and timeout.
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Why an invocation could not be prepared. Preparation never starts a process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvocationError {
    /// The configured program is empty.
    EmptyProgram,
    /// An argument uses a path placeholder while the document has no path
    /// (and, for `{dir}`, no working directory was configured either).
    MissingFilePath { placeholder: &'static str },
}

impl fmt::Display for InvocationError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyProgram => out.write_str("the user command has no program configured"),
            Self::MissingFilePath { placeholder } => write!(
                out,
                "the user command argument {placeholder} requires a saved document path"
            ),
        }
    }
}

impl std::error::Error for InvocationError {}

/// Document information available to a command preview or explicit run.
/// Constructing it never executes anything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DocumentContext {
    /// The active document's file path, or `None` for an untitled tab.
    pub file_path: Option<PathBuf>,
}

impl DocumentContext {
    pub fn untitled() -> Self {
        Self { file_path: None }
    }

    pub fn new(file_path: impl Into<PathBuf>) -> Self {
        Self {
            file_path: Some(file_path.into()),
        }
    }

    pub fn from_path(file_path: Option<PathBuf>) -> Self {
        Self { file_path }
    }
}

/// Alias used by callers that think of the active editor context rather than
/// a document in isolation.
pub type CommandContext = DocumentContext;

/// A user-configured command: program, argument array and working directory.
///
/// `program` may be an absolute/relative path or a name resolved through
/// `PATH` by the process API. `args` is an argument *array*: every entry is one
/// argv element, so a file path containing spaces or Unicode is never split.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserCommand {
    pub name: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub working_directory: Option<PathBuf>,
}

impl UserCommand {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            name: String::new(),
            program: program.into(),
            args: Vec::new(),
            working_directory: None,
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn with_arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn with_working_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.working_directory = Some(directory.into());
        self
    }

    pub fn with_optional_working_directory(mut self, directory: Option<PathBuf>) -> Self {
        self.working_directory = directory;
        self
    }

    /// Name shown in menus and result panels.
    pub fn display_name(&self) -> String {
        if !self.name.is_empty() {
            return self.name.clone();
        }
        self.program
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| self.program.to_string_lossy().into_owned())
    }

    /// True when any argument depends on the active document's path.
    pub fn uses_document_path(&self) -> bool {
        self.args
            .iter()
            .any(|arg| arg.contains(FILE_PLACEHOLDER) || arg.contains(DIR_PLACEHOLDER))
    }

    /// Expand arguments into a concrete invocation without starting anything.
    pub fn invocation(&self, context: &DocumentContext) -> Result<Invocation, InvocationError> {
        if self.program.as_os_str().is_empty() {
            return Err(InvocationError::EmptyProgram);
        }
        let working_directory = self.working_directory.as_deref();
        let args = self
            .args
            .iter()
            .map(|arg| expand_argument(arg, context, working_directory))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Invocation {
            program: self.program.clone(),
            args,
            working_directory: self.working_directory.clone(),
        })
    }

    /// Render the invocation for display without starting anything.
    pub fn preview(&self, context: &DocumentContext) -> Result<String, InvocationError> {
        self.invocation(context)
            .map(|invocation| invocation.preview())
    }

    /// Prepare and run this command in response to an explicit editor action.
    ///
    /// This is the normal entry point for a menu item or command palette
    /// entry. It is never called by document loading or preview code.
    pub fn run_explicit(
        &self,
        context: &DocumentContext,
        cancel: &Cancellation,
        limits: &RunLimits,
    ) -> Result<RunResult, InvocationError> {
        let invocation = self.invocation(context)?;
        Ok(invocation.run_explicit(cancel, limits))
    }
}

/// Compatibility alias for configuration code.
pub type UserCommandConfig = UserCommand;

/// Expand known path placeholders inside one argument template. The result is
/// always a single argument; braces that are not exact placeholders stay
/// literal (for example a `jq` filter such as `{a: .a}`).
fn expand_argument(
    template: &str,
    context: &DocumentContext,
    working_directory: Option<&Path>,
) -> Result<OsString, InvocationError> {
    let mut expanded = OsString::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let (prefix, from_open) = rest.split_at(open);
        if !prefix.is_empty() {
            expanded.push(prefix);
        }
        if let Some(stripped) = from_open.strip_prefix(FILE_PLACEHOLDER) {
            let path = context
                .file_path
                .as_deref()
                .ok_or(InvocationError::MissingFilePath {
                    placeholder: FILE_PLACEHOLDER,
                })?;
            expanded.push(path.as_os_str());
            rest = stripped;
        } else if let Some(stripped) = from_open.strip_prefix(DIR_PLACEHOLDER) {
            let directory = directory_for(context, working_directory).ok_or(
                InvocationError::MissingFilePath {
                    placeholder: DIR_PLACEHOLDER,
                },
            )?;
            expanded.push(directory.as_os_str());
            rest = stripped;
        } else {
            expanded.push("{");
            rest = &from_open[1..];
        }
    }
    if !rest.is_empty() {
        expanded.push(rest);
    }
    Ok(expanded)
}

fn directory_for(context: &DocumentContext, working_directory: Option<&Path>) -> Option<PathBuf> {
    if let Some(file) = context.file_path.as_deref() {
        if let Some(parent) = file.parent() {
            if !parent.as_os_str().is_empty() {
                return Some(parent.to_path_buf());
            }
        }
        return Some(
            working_directory
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(".")),
        );
    }
    working_directory.map(Path::to_path_buf)
}

/// A prepared command ready to display or explicitly run. No process is
/// created when this value is built, cloned, displayed or dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation {
    pub program: PathBuf,
    /// Concrete argv array after path placeholders were expanded.
    pub args: Vec<OsString>,
    pub working_directory: Option<PathBuf>,
}

impl Invocation {
    /// Shell-quoted program and arguments, without the working directory.
    pub fn command_line(&self) -> String {
        let mut line = shell_quote(self.program.as_os_str());
        for arg in &self.args {
            line.push(' ');
            line.push_str(&shell_quote(arg));
        }
        line
    }

    /// Human-readable preview including an explicit working directory change
    /// when one is configured. The preview is display-only; execution uses
    /// the argument array directly and never passes through a shell.
    pub fn preview(&self) -> String {
        match &self.working_directory {
            Some(directory) => format!(
                "cd {} && {}",
                shell_quote(directory.as_os_str()),
                self.command_line()
            ),
            None => self.command_line(),
        }
    }

    /// Spawn the prepared command. Only call this from an explicit action.
    ///
    /// The process receives no stdin. Stdout and stderr are drained and
    /// retained up to [`RunLimits::max_output_bytes`] each, the run ends with
    /// [`RunStatus::TimedOut`] after [`RunLimits::timeout`], and the shared
    /// cancellation token kills the process group promptly.
    pub fn run_explicit(&self, cancel: &Cancellation, limits: &RunLimits) -> RunResult {
        run_invocation(self, cancel, limits)
    }
}

impl fmt::Display for Invocation {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.preview())
    }
}

fn shell_quote(value: &OsStr) -> String {
    let text = value.to_string_lossy();
    if !text.is_empty() && text.chars().all(is_safe_shell_char) {
        return text.into_owned();
    }
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for ch in text.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn is_safe_shell_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(
            ch,
            '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '-'
        )
}

/// Bounds for one command run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunLimits {
    /// Maximum elapsed runtime before the process group is killed.
    pub timeout: Duration,
    /// Maximum bytes retained for stdout and, separately, for stderr.
    pub max_output_bytes: usize,
}

impl Default for RunLimits {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }
}

impl RunLimits {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }
}

/// Compatibility alias for callers naming the limits as run options.
pub type RunOptions = RunLimits;

/// One captured output stream, decoded lossily for display.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CapturedOutput {
    /// Retained bytes decoded as UTF-8 (invalid sequences are replaced).
    pub text: String,
    /// True when more bytes were produced than `max_output_bytes`.
    pub truncated: bool,
    /// Total bytes produced before truncation.
    pub total_bytes: u64,
}

impl CapturedOutput {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }
}

/// How a command run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunStatus {
    Exited {
        /// Exit code, or `None` when a signal terminated the process.
        code: Option<i32>,
        /// True only for exit code 0.
        success: bool,
    },
    Cancelled,
    TimedOut,
    SpawnFailed {
        message: String,
    },
    CaptureFailed {
        message: String,
    },
}

impl RunStatus {
    pub fn code(&self) -> Option<i32> {
        match self {
            Self::Exited { code, .. } => *code,
            Self::Cancelled
            | Self::TimedOut
            | Self::SpawnFailed { .. }
            | Self::CaptureFailed { .. } => None,
        }
    }

    pub fn is_success(&self) -> bool {
        matches!(self, Self::Exited { success: true, .. })
    }
}

/// Captured output and termination status of one explicit command run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunResult {
    pub status: RunStatus,
    pub stdout: CapturedOutput,
    pub stderr: CapturedOutput,
    pub duration: Duration,
}

impl RunResult {
    pub fn is_success(&self) -> bool {
        self.status.is_success()
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self.status, RunStatus::Cancelled)
    }

    pub fn is_timed_out(&self) -> bool {
        matches!(self.status, RunStatus::TimedOut)
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.status.code()
    }

    /// Stdout only when the command exited successfully.
    pub fn successful_stdout(&self) -> Option<&str> {
        self.is_success().then_some(self.stdout.text.as_str())
    }

    /// Status-bar description of the run.
    pub fn status_message(&self) -> String {
        match &self.status {
            RunStatus::Exited { success: true, .. } => "Command completed".to_owned(),
            RunStatus::Exited {
                code: Some(code), ..
            } => format!("Command exited with status {code}"),
            RunStatus::Exited { code: None, .. } => "Command terminated by a signal".to_owned(),
            RunStatus::Cancelled => "Command cancelled".to_owned(),
            RunStatus::TimedOut => format!(
                "Command timed out after {:.1}s",
                self.duration.as_secs_f64()
            ),
            RunStatus::SpawnFailed { message } => format!("Could not start command: {message}"),
            RunStatus::CaptureFailed { message } => {
                format!("Could not collect command output: {message}")
            }
        }
    }

    /// Revision-guarded edit replacing `range` with successful stdout.
    pub fn output_edit(&self, source: Version, range: Selection) -> OutputEdit {
        output_edit(self, source, range)
    }
}

/// The only conversion from command output to a document edit.
///
/// Cancelled, timed-out, nonzero-exit and unspawnable runs produce no edit.
/// A successful run still carries the source version and is rejected if the
/// document changed or belongs to another document before it is applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputEdit {
    source: Version,
    edit: Option<Edit>,
}

impl OutputEdit {
    /// Check against the live document immediately before committing. `None`
    /// leaves the text, revision and undo history untouched.
    pub fn into_edit(self, current: Version) -> Result<Option<Edit>, CommandError> {
        if self.source.document != current.document {
            return Err(CommandError::WrongDocument);
        }
        if self.source.revision != current.revision {
            return Err(CommandError::StaleRevision);
        }
        Ok(self.edit)
    }
}

/// Build a revision-guarded edit from complete output of a successful run.
pub fn output_edit(result: &RunResult, source: Version, range: Selection) -> OutputEdit {
    let edit = result
        .successful_stdout()
        .filter(|_| !result.stdout.truncated)
        .map(|stdout| Edit {
            range,
            replacement: stdout.to_owned(),
        });
    OutputEdit { source, edit }
}

/// Run a prepared invocation. Convenience wrapper around
/// [`Invocation::run_explicit`].
pub fn run_invocation(
    invocation: &Invocation,
    cancel: &Cancellation,
    limits: &RunLimits,
) -> RunResult {
    let started = Instant::now();
    let cancelled = || RunResult {
        status: RunStatus::Cancelled,
        stdout: CapturedOutput::default(),
        stderr: CapturedOutput::default(),
        duration: started.elapsed(),
    };

    // A cancellation requested before the action must not spawn anything.
    if cancel.is_cancelled() {
        return cancelled();
    }

    let mut command = Command::new(&invocation.program);
    command
        .args(&invocation.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(directory) = &invocation.working_directory {
        command.current_dir(directory);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group so cancellation and timeouts also end children
        // such as the `sleep` started by a shell command.
        command.process_group(0);
    }

    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return RunResult {
                status: RunStatus::SpawnFailed {
                    message: error.to_string(),
                },
                stdout: CapturedOutput::default(),
                stderr: CapturedOutput::default(),
                duration: started.elapsed(),
            }
        }
    };

    collect_command(child, cancel, limits, started)
}

#[cfg(unix)]
fn collect_command(
    mut child: Child,
    cancel: &Cancellation,
    limits: &RunLimits,
    started: Instant,
) -> RunResult {
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut output = OutputBuffer::new(limits.max_output_bytes);
    let mut errors = OutputBuffer::new(limits.max_output_bytes);

    let status = loop {
        if let Some(status) = interruption(cancel, limits, started) {
            terminate(&mut child);
            break status;
        }
        // Keep the leader unreaped until both pipes close. Its PID can then
        // still identify this process group if a helper leaves a pipe open.
        if stdout.is_none() && stderr.is_none() {
            match child.try_wait() {
                Ok(Some(exit)) => break status_from_exit(exit),
                Ok(None) => {}
                Err(error) => {
                    terminate(&mut child);
                    break capture_failed(error);
                }
            }
        }

        let mut pipes = [pipe_poll_fd(&stdout), pipe_poll_fd(&stderr)];
        let remaining = limits.timeout.saturating_sub(started.elapsed());
        let wait_ms = remaining.min(POLL_INTERVAL).as_millis() as libc::c_int;
        // The descriptors remain owned by the child pipes for the whole call.
        let ready = unsafe { libc::poll(pipes.as_mut_ptr(), pipes.len() as _, wait_ms) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            terminate(&mut child);
            break capture_failed(error);
        }
        if let Err(error) = drain_ready(&mut stdout, &mut output, pipes[0].revents)
            .and_then(|_| drain_ready(&mut stderr, &mut errors, pipes[1].revents))
        {
            terminate(&mut child);
            break capture_failed(error);
        }
    };

    RunResult {
        status,
        stdout: output.finish(),
        stderr: errors.finish(),
        duration: started.elapsed(),
    }
}

fn interruption(cancel: &Cancellation, limits: &RunLimits, started: Instant) -> Option<RunStatus> {
    if cancel.is_cancelled() {
        Some(RunStatus::Cancelled)
    } else if started.elapsed() >= limits.timeout {
        Some(RunStatus::TimedOut)
    } else {
        None
    }
}

fn capture_failed(error: io::Error) -> RunStatus {
    RunStatus::CaptureFailed {
        message: error.to_string(),
    }
}

#[cfg(unix)]
fn pipe_poll_fd(pipe: &Option<impl AsRawFd>) -> libc::pollfd {
    libc::pollfd {
        fd: pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd),
        events: libc::POLLIN,
        revents: 0,
    }
}

#[cfg(unix)]
fn drain_ready(
    pipe: &mut Option<impl Read>,
    output: &mut OutputBuffer,
    events: libc::c_short,
) -> io::Result<()> {
    if events == 0 {
        return Ok(());
    }
    let Some(reader) = pipe.as_mut() else {
        return Ok(());
    };
    let mut chunk = [0; 8192];
    match reader.read(&mut chunk) {
        Ok(0) => *pipe = None,
        Ok(read) => output.append(&chunk[..read]),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

#[cfg(not(unix))]
fn collect_command(
    mut child: Child,
    cancel: &Cancellation,
    limits: &RunLimits,
    started: Instant,
) -> RunResult {
    let max_output = limits.max_output_bytes;
    let stdout = child
        .stdout
        .take()
        .map(|pipe| spawn_reader(pipe, max_output, "rustpad-command-stdout"));
    let stderr = child
        .stderr
        .take()
        .map(|pipe| spawn_reader(pipe, max_output, "rustpad-command-stderr"));

    let status = loop {
        if let Some(status) = interruption(cancel, limits, started) {
            terminate(&mut child);
            break status;
        }
        let elapsed = started.elapsed();
        match child.try_wait() {
            Ok(Some(exit)) => break status_from_exit(exit),
            Ok(None) => {
                let wait = limits.timeout.saturating_sub(elapsed).min(POLL_INTERVAL);
                if !wait.is_zero() {
                    std::thread::sleep(wait);
                }
            }
            Err(error) => {
                terminate(&mut child);
                break capture_failed(error);
            }
        }
    };

    let stdout = join_reader(stdout);
    let stderr = join_reader(stderr);
    RunResult {
        status,
        stdout,
        stderr,
        duration: started.elapsed(),
    }
}

/// Convenience free function for callers that keep the command and its
/// context separately. Runs only when called explicitly.
pub fn run_command(
    command: &UserCommand,
    context: &DocumentContext,
    cancel: &Cancellation,
    limits: &RunLimits,
) -> Result<RunResult, InvocationError> {
    command.run_explicit(context, cancel, limits)
}

fn status_from_exit(exit: ExitStatus) -> RunStatus {
    RunStatus::Exited {
        code: exit.code(),
        success: exit.success(),
    }
}

#[cfg(not(unix))]
fn spawn_reader<R: Read + Send + 'static>(
    mut pipe: R,
    max_output_bytes: usize,
    name: &str,
) -> std::thread::JoinHandle<CapturedOutput> {
    let name = name.to_owned();
    std::thread::Builder::new()
        .name(name)
        .spawn(move || read_bounded(&mut pipe, max_output_bytes))
        .expect("failed to start command output reader")
}

struct OutputBuffer {
    retained: Vec<u8>,
    total: u64,
    limit: usize,
}

impl OutputBuffer {
    fn new(limit: usize) -> Self {
        Self {
            retained: Vec::new(),
            total: 0,
            limit,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len() as u64);
        let take = bytes
            .len()
            .min(self.limit.saturating_sub(self.retained.len()));
        self.retained.extend_from_slice(&bytes[..take]);
    }

    fn finish(self) -> CapturedOutput {
        CapturedOutput {
            text: String::from_utf8_lossy(&self.retained).into_owned(),
            truncated: self.total > self.retained.len() as u64,
            total_bytes: self.total,
        }
    }
}

#[cfg(not(unix))]
fn read_bounded(reader: &mut impl Read, max_output_bytes: usize) -> CapturedOutput {
    let mut output = OutputBuffer::new(max_output_bytes);
    let mut chunk = [0; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => output.append(&chunk[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    output.finish()
}

#[cfg(not(unix))]
fn join_reader(handle: Option<std::thread::JoinHandle<CapturedOutput>>) -> CapturedOutput {
    handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default()
}

#[cfg(unix)]
fn terminate(child: &mut Child) {
    if let Ok(pid) = i32::try_from(child.id()) {
        if pid > 0 {
            // The child leads its own process group (see process_group(0)).
            // A negative PID addresses the whole group so shell children end too.
            unsafe {
                let _ = libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(unix))]
fn terminate(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests;
