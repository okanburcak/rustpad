//! Editing macros: record, name, save and replay supported editor commands.
//!
//! A macro is a named sequence of supported, intrinsic editor commands:
//!
//! * formatting commands (`pretty-print`, `minify`, `validate`) from the shared
//!   command interface;
//! * line editing commands (`duplicate-line`, `move-line-up`,
//!   `move-line-down`) from [`crate::lines`];
//! * multiline cleanup commands (`sort-lines-ascending`,
//!   `sort-lines-descending`, `remove-duplicate-lines`,
//!   `remove-blank-lines`).
//!
//! External user commands, file operations (`save`, `save-as`, `save-all`,
//! `open`, ...) and any other action are excluded from macros. Saving a macro
//! library to disk is an explicit [`MacroLibrary::save_to_path`] action; replay
//! never writes files.
//!
//! Replay runs every command against a private scratch document and commits the
//! final result to the live [`EditorEngine`] as exactly one [`Edit`]. One Undo
//! therefore reverses one complete macro run, even when the macro has several
//! commands. Repetitions are bounded by [`MAX_REPETITIONS`]; each repetition is
//! its own undo unit. A failing or cancelled run never touches the live
//! document, while previously completed runs remain committed and undoable.
//! Replay also checks [`ReplayGuard`] (read-only state and active document) and
//! [`ReplayControl`] (cancellation) between steps, and never applies a
//! read-only or stale edit.

pub use rustpad_contracts::{Command, DocumentId, Formatter, Language, Version};
pub use rustpad_search::Cancellation;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::path::Path;

use rustpad_contracts::{CommandError, Diagnostic, Edit, Revision, Snapshot};
use rustpad_storage::files::{read_exact_bounded, write_exact, BoundedRead};

use crate::lines::LineAction;
use crate::EditorEngine;

/// Maximum number of completed repetitions accepted by one replay request.
pub const MAX_REPETITIONS: usize = 1000;
/// Maximum number of commands a single macro may contain.
pub const MAX_RECORDED_STEPS: usize = 1000;
/// Maximum macro name length in Unicode scalar values.
pub const MAX_MACRO_NAME_CHARS: usize = 128;
/// Maximum number of distinct named macros stored in one library.
pub const MAX_LIBRARY_MACROS: usize = 256;
/// Maximum size of a serialized macro library file read or written explicitly.
pub const MAX_MACRO_FILE_BYTES: usize = 1024 * 1024;

const MACRO_FILE_HEADER: &str = "rustpad-macros-v1";

/// A supported editor command that may be recorded and replayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MacroCommand {
    PrettyPrint,
    Minify,
    Validate,
    DuplicateLine,
    MoveLineUp,
    MoveLineDown,
    SortLinesAscending,
    SortLinesDescending,
    RemoveDuplicateLines,
    RemoveBlankLines,
}

impl MacroCommand {
    pub const ALL: [MacroCommand; 10] = [
        MacroCommand::PrettyPrint,
        MacroCommand::Minify,
        MacroCommand::Validate,
        MacroCommand::DuplicateLine,
        MacroCommand::MoveLineUp,
        MacroCommand::MoveLineDown,
        MacroCommand::SortLinesAscending,
        MacroCommand::SortLinesDescending,
        MacroCommand::RemoveDuplicateLines,
        MacroCommand::RemoveBlankLines,
    ];

    /// Registry action name (`win.<name>` without the prefix).
    pub fn action_name(self) -> &'static str {
        match self {
            MacroCommand::PrettyPrint => Command::PrettyPrint.descriptor().action,
            MacroCommand::Minify => Command::Minify.descriptor().action,
            MacroCommand::Validate => Command::Validate.descriptor().action,
            MacroCommand::DuplicateLine => LineAction::Duplicate.action_name(),
            MacroCommand::MoveLineUp => LineAction::MoveUp.action_name(),
            MacroCommand::MoveLineDown => LineAction::MoveDown.action_name(),
            MacroCommand::SortLinesAscending => "sort-lines-ascending",
            MacroCommand::SortLinesDescending => "sort-lines-descending",
            MacroCommand::RemoveDuplicateLines => "remove-duplicate-lines",
            MacroCommand::RemoveBlankLines => "remove-blank-lines",
        }
    }

    /// Human-readable label used in status feedback and error messages.
    pub fn label(self) -> &'static str {
        match self {
            MacroCommand::PrettyPrint => "Format",
            MacroCommand::Minify => "Minify",
            MacroCommand::Validate => "Validate",
            MacroCommand::DuplicateLine => "Duplicate Line",
            MacroCommand::MoveLineUp => "Move Line Up",
            MacroCommand::MoveLineDown => "Move Line Down",
            MacroCommand::SortLinesAscending => "Sort Lines Ascending",
            MacroCommand::SortLinesDescending => "Sort Lines Descending",
            MacroCommand::RemoveDuplicateLines => "Remove Duplicate Lines",
            MacroCommand::RemoveBlankLines => "Remove Empty Lines",
        }
    }

    /// Resolve a supported action name. A leading `win.` is accepted.
    /// Unsupported actions (external commands, file writes, ...) return `None`.
    pub fn from_action_name(action: &str) -> Option<Self> {
        let action = action.trim();
        let action = action.strip_prefix("win.").unwrap_or(action);
        match action {
            "pretty-print" => Some(MacroCommand::PrettyPrint),
            "minify" => Some(MacroCommand::Minify),
            "validate" => Some(MacroCommand::Validate),
            "duplicate-line" => Some(MacroCommand::DuplicateLine),
            "move-line-up" => Some(MacroCommand::MoveLineUp),
            "move-line-down" => Some(MacroCommand::MoveLineDown),
            "sort-lines-ascending" => Some(MacroCommand::SortLinesAscending),
            "sort-lines-descending" => Some(MacroCommand::SortLinesDescending),
            "remove-duplicate-lines" => Some(MacroCommand::RemoveDuplicateLines),
            "remove-blank-lines" => Some(MacroCommand::RemoveBlankLines),
            _ => None,
        }
    }

    /// Resolve an action name or produce a useful exclusion error.
    pub fn parse_action(action: &str) -> Result<Self, MacroError> {
        Self::from_action_name(action)
            .ok_or_else(|| MacroError::UnsupportedCommand(action.trim().to_owned()))
    }

    pub fn is_supported_action(action: &str) -> bool {
        Self::from_action_name(action).is_some()
    }

    pub fn rustpad_command(self) -> Option<Command> {
        match self {
            MacroCommand::PrettyPrint => Some(Command::PrettyPrint),
            MacroCommand::Minify => Some(Command::Minify),
            MacroCommand::Validate => Some(Command::Validate),
            _ => None,
        }
    }

    pub fn line_action(self) -> Option<LineAction> {
        match self {
            MacroCommand::DuplicateLine => Some(LineAction::Duplicate),
            MacroCommand::MoveLineUp => Some(LineAction::MoveUp),
            MacroCommand::MoveLineDown => Some(LineAction::MoveDown),
            _ => None,
        }
    }

    fn line_operation(self) -> Option<LineOperation> {
        match self {
            MacroCommand::SortLinesAscending => Some(LineOperation::SortAscending),
            MacroCommand::SortLinesDescending => Some(LineOperation::SortDescending),
            MacroCommand::RemoveDuplicateLines => Some(LineOperation::RemoveDuplicates),
            MacroCommand::RemoveBlankLines => Some(LineOperation::RemoveBlank),
            _ => None,
        }
    }
}

/// Errors from recording, naming, saving and replaying macros.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MacroError {
    AlreadyRecording,
    NotRecording,
    EmptyMacro,
    EmptyName,
    NameTooLong {
        max: usize,
    },
    InvalidName(String),
    UnsupportedCommand(String),
    RecordingTooLong {
        max: usize,
    },
    TooManyMacros {
        max: usize,
    },
    InvalidRepetitions {
        requested: usize,
        max: usize,
    },
    ReadOnly,
    WrongDocument {
        expected: DocumentId,
        actual: DocumentId,
    },
    StaleRevision,
    Cancelled {
        completed_runs: usize,
        repetitions: usize,
    },
    FormatterUnavailable {
        run: usize,
        step: usize,
        command: MacroCommand,
        language: Option<Language>,
    },
    CommandFailed {
        run: usize,
        step: usize,
        command: MacroCommand,
        message: String,
    },
    Selection(String),
    Apply(String),
    InvalidFormat(String),
    Io(String),
}

impl fmt::Display for MacroError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MacroError::AlreadyRecording => {
                formatter.write_str("a macro is already being recorded; stop or cancel it first")
            }
            MacroError::NotRecording => {
                formatter.write_str("no macro is being recorded")
            }
            MacroError::EmptyMacro => {
                formatter.write_str("the macro has no commands to save or replay")
            }
            MacroError::EmptyName => formatter.write_str("a macro name cannot be empty"),
            MacroError::NameTooLong { max } => write!(
                formatter,
                "the macro name is too long (maximum {max} characters)"
            ),
            MacroError::InvalidName(message) => write!(formatter, "invalid macro name: {message}"),
            MacroError::UnsupportedCommand(action) => write!(
                formatter,
                "command \"{action}\" cannot be recorded: only supported editor commands can be replayed (external commands and file writes are excluded)"
            ),
            MacroError::RecordingTooLong { max } => write!(
                formatter,
                "a macro can contain at most {max} commands"
            ),
            MacroError::TooManyMacros { max } => write!(
                formatter,
                "the macro library can contain at most {max} macros"
            ),
            MacroError::InvalidRepetitions { requested, max } => write!(
                formatter,
                "macro repetition count {requested} is out of range (1..={max})"
            ),
            MacroError::ReadOnly => {
                formatter.write_str("cannot replay a macro on a read-only document")
            }
            MacroError::WrongDocument { expected, actual } => write!(
                formatter,
                "cannot replay a macro: the active document changed (expected document #{}, found document #{})",
                expected.0, actual.0
            ),
            MacroError::StaleRevision => formatter.write_str(
                "the document revision changed while the macro was running; the in-progress run was not applied and completed runs can still be undone",
            ),
            MacroError::Cancelled {
                completed_runs,
                repetitions,
            } => {
                if *completed_runs == 0 {
                    formatter.write_str(
                        "the macro was cancelled before completing a run; the document was not changed",
                    )
                } else {
                    write!(
                        formatter,
                        "the macro was cancelled after {completed_runs} of {repetitions} completed run(s); completed runs are kept and can be undone"
                    )
                }
            }
            MacroError::FormatterUnavailable {
                run,
                step,
                command,
                language,
            } => write!(
                formatter,
                "cannot replay {} ({}) on run {run}, step {step}: no formatter is available for {}",
                command.label(),
                command.action_name(),
                language.map_or("plain text", Language::label)
            ),
            MacroError::CommandFailed {
                run,
                step,
                command,
                message,
            } => write!(
                formatter,
                "macro command {} ({}) failed on run {run}, step {step}: {message}; the failing run was not applied and completed runs can still be undone",
                command.label(),
                command.action_name()
            ),
            MacroError::Selection(message) => write!(
                formatter,
                "the macro edit was applied but its selection could not be restored: {message}"
            ),
            MacroError::Apply(message) => write!(
                formatter,
                "the macro could not be applied to the active document: {message}"
            ),
            MacroError::InvalidFormat(message) => {
                write!(formatter, "invalid macro file: {message}")
            }
            MacroError::Io(message) => write!(formatter, "macro storage error: {message}"),
        }
    }
}

impl std::error::Error for MacroError {}

/// Validate a replay repetition count against the shared bounds.
pub fn validate_repetitions(repetitions: usize) -> Result<(), MacroError> {
    if repetitions == 0 || repetitions > MAX_REPETITIONS {
        return Err(MacroError::InvalidRepetitions {
            requested: repetitions,
            max: MAX_REPETITIONS,
        });
    }
    Ok(())
}

/// Validate a macro name for display, storage and error messages.
pub fn validate_macro_name(name: &str) -> Result<(), MacroError> {
    if name.trim().is_empty() {
        return Err(MacroError::EmptyName);
    }
    if name.chars().count() > MAX_MACRO_NAME_CHARS {
        return Err(MacroError::NameTooLong {
            max: MAX_MACRO_NAME_CHARS,
        });
    }
    if let Some(ch) = name.chars().find(|ch| ch.is_control()) {
        return Err(MacroError::InvalidName(format!(
            "the name cannot contain control character U+{:04X}",
            ch as u32
        )));
    }
    Ok(())
}

/// A stopped recording that has not been named yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recording {
    commands: Vec<MacroCommand>,
}

impl Recording {
    pub fn commands(&self) -> &[MacroCommand] {
        &self.commands
    }

    pub fn len(&self) -> usize {
        self.commands.len()
    }

    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    pub fn action_names(&self) -> Vec<&'static str> {
        self.commands
            .iter()
            .map(|command| command.action_name())
            .collect()
    }

    /// Attach a name, producing a savable macro.
    pub fn named(self, name: impl Into<String>) -> Result<Macro, MacroError> {
        Macro::new(name, self.commands)
    }
}

/// A named, replayable sequence of supported editor commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Macro {
    name: String,
    commands: Vec<MacroCommand>,
}

impl Macro {
    pub fn new(name: impl Into<String>, commands: Vec<MacroCommand>) -> Result<Self, MacroError> {
        let name = name.into();
        validate_macro_name(&name)?;
        if commands.is_empty() {
            return Err(MacroError::EmptyMacro);
        }
        if commands.len() > MAX_RECORDED_STEPS {
            return Err(MacroError::RecordingTooLong {
                max: MAX_RECORDED_STEPS,
            });
        }
        Ok(Self { name, commands })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn commands(&self) -> &[MacroCommand] {
        &self.commands
    }

    pub fn len(&self) -> usize {
        self.commands.len()
    }

    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    pub fn action_names(&self) -> Vec<&'static str> {
        self.commands
            .iter()
            .map(|command| command.action_name())
            .collect()
    }

    /// Rename this macro after validating the new name.
    pub fn rename(mut self, name: impl Into<String>) -> Result<Self, MacroError> {
        let name = name.into();
        validate_macro_name(&name)?;
        self.name = name;
        Ok(self)
    }

    /// Replay this macro on `engine` with explicit guard, cancellation and
    /// repetition options.
    ///
    /// `formatter_for` resolves the formatter for the document's current
    /// language at each formatting step. The live document is only changed
    /// after a complete run succeeds, as one undo unit per run.
    pub fn replay(
        &self,
        engine: &dyn EditorEngine,
        formatter_for: &mut dyn FnMut(Option<Language>) -> Option<&'static dyn Formatter>,
        guard: &dyn ReplayGuard,
        control: &dyn ReplayControl,
        options: ReplayOptions,
    ) -> Result<ReplayOutcome, MacroError> {
        let result = self.replay_inner(engine, formatter_for, guard, control, options);
        engine.focus();
        result
    }

    /// Convenience replay with no read-only/document guard, no cancellation and
    /// the requested number of repetitions.
    pub fn replay_simple(
        &self,
        engine: &dyn EditorEngine,
        formatter_for: &mut dyn FnMut(Option<Language>) -> Option<&'static dyn Formatter>,
        repetitions: usize,
    ) -> Result<ReplayOutcome, MacroError> {
        self.replay(
            engine,
            formatter_for,
            &AllowReplay,
            &NoCancellation,
            ReplayOptions::new(repetitions),
        )
    }

    fn replay_inner(
        &self,
        engine: &dyn EditorEngine,
        formatter_for: &mut dyn FnMut(Option<Language>) -> Option<&'static dyn Formatter>,
        guard: &dyn ReplayGuard,
        control: &dyn ReplayControl,
        options: ReplayOptions,
    ) -> Result<ReplayOutcome, MacroError> {
        validate_repetitions(options.repetitions)?;
        if self.commands.is_empty() {
            return Err(MacroError::EmptyMacro);
        }

        let mut completed_runs = 0usize;
        let mut edits = 0usize;
        let mut skipped = 0usize;

        for run in 1..=options.repetitions {
            check_guard(engine, guard)?;
            if control.is_cancelled() {
                return Err(MacroError::Cancelled {
                    completed_runs,
                    repetitions: options.repetitions,
                });
            }

            let base_version = engine.version();
            let base_text = engine.text();
            let scratch = ScratchEngine::new(
                base_version,
                base_text.clone(),
                engine.selection(),
                engine.caret(),
                engine.language(),
            );
            let total_steps = self.commands.len();

            for (offset, command) in self.commands.iter().copied().enumerate() {
                check_guard(engine, guard)?;
                if control.is_cancelled() {
                    return Err(MacroError::Cancelled {
                        completed_runs,
                        repetitions: options.repetitions,
                    });
                }
                let step = offset + 1;
                execute_step(&scratch, command, formatter_for, run, step)?;
                control.after_step(run, step, total_steps);
                if control.is_cancelled() {
                    return Err(MacroError::Cancelled {
                        completed_runs,
                        repetitions: options.repetitions,
                    });
                }
            }

            check_guard(engine, guard)?;
            if control.is_cancelled() {
                return Err(MacroError::Cancelled {
                    completed_runs,
                    repetitions: options.repetitions,
                });
            }

            let (final_text, final_selection, final_caret) = scratch.finish();
            if final_text != base_text {
                let edit = diff_edit(&base_text, &final_text).ok_or(MacroError::StaleRevision)?;
                match engine.replace(base_version, &edit) {
                    Ok(_) => edits += 1,
                    Err(error) => return Err(map_apply_error(error, engine, base_version)),
                }
            } else {
                skipped += 1;
            }
            restore_selection(engine, final_selection, final_caret)?;

            completed_runs += 1;
            control.after_run(completed_runs, options.repetitions);
            if completed_runs < options.repetitions && control.is_cancelled() {
                return Err(MacroError::Cancelled {
                    completed_runs,
                    repetitions: options.repetitions,
                });
            }
        }

        Ok(ReplayOutcome {
            runs: completed_runs,
            edits,
            skipped,
            version: engine.version(),
            text_changed: edits > 0,
        })
    }
}

/// A recording session that accepts supported commands until stopped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MacroRecorder {
    commands: Option<Vec<MacroCommand>>,
}

impl MacroRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_recording(&self) -> bool {
        self.commands.is_some()
    }

    pub fn start(&mut self) -> Result<(), MacroError> {
        if self.commands.is_some() {
            return Err(MacroError::AlreadyRecording);
        }
        self.commands = Some(Vec::new());
        Ok(())
    }

    /// Stop recording and discard the partial command list.
    pub fn cancel(&mut self) {
        self.commands = None;
    }

    pub fn commands(&self) -> Option<&[MacroCommand]> {
        self.commands.as_deref()
    }

    pub fn len(&self) -> usize {
        self.commands.as_ref().map_or(0, Vec::len)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Record a typed supported command.
    pub fn record(&mut self, command: MacroCommand) -> Result<(), MacroError> {
        let commands = self.commands.as_mut().ok_or(MacroError::NotRecording)?;
        if commands.len() >= MAX_RECORDED_STEPS {
            return Err(MacroError::RecordingTooLong {
                max: MAX_RECORDED_STEPS,
            });
        }
        commands.push(command);
        Ok(())
    }

    /// Record a command by registry action name; unsupported actions are
    /// rejected and leave the recording active.
    pub fn record_action(&mut self, action: &str) -> Result<(), MacroError> {
        if self.commands.is_none() {
            return Err(MacroError::NotRecording);
        }
        let command = MacroCommand::parse_action(action)?;
        self.record(command)
    }

    /// Record an action if it is supported. Returns `Ok(false)` for excluded
    /// actions (external commands, file writes, UI-only actions) without
    /// interrupting the recording. Outside a recording this returns
    /// [`MacroError::NotRecording`].
    pub fn try_record_action(&mut self, action: &str) -> Result<bool, MacroError> {
        if self.commands.is_none() {
            return Err(MacroError::NotRecording);
        }
        let Some(command) = MacroCommand::from_action_name(action) else {
            return Ok(false);
        };
        self.record(command)?;
        Ok(true)
    }

    /// Stop recording and return the unnamed commands.
    pub fn stop(&mut self) -> Result<Recording, MacroError> {
        let commands = self.commands.take().ok_or(MacroError::NotRecording)?;
        if commands.is_empty() {
            return Err(MacroError::EmptyMacro);
        }
        Ok(Recording { commands })
    }

    /// Stop recording and name the macro in one step. An invalid name leaves
    /// the recording active so the user can retry naming without losing it.
    pub fn stop_named(&mut self, name: impl Into<String>) -> Result<Macro, MacroError> {
        if self.commands.is_none() {
            return Err(MacroError::NotRecording);
        }
        let name = name.into();
        validate_macro_name(&name)?;
        let recording = self.stop()?;
        recording.named(name)
    }
}

/// A persistent, named collection of macros.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MacroLibrary {
    macros: BTreeMap<String, Macro>,
}

impl MacroLibrary {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.macros.len()
    }

    pub fn is_empty(&self) -> bool {
        self.macros.is_empty()
    }

    /// Sorted macro names.
    pub fn names(&self) -> Vec<&str> {
        self.macros.keys().map(String::as_str).collect()
    }

    pub fn get(&self, name: &str) -> Option<&Macro> {
        self.macros.get(name)
    }

    pub fn remove(&mut self, name: &str) -> Option<Macro> {
        self.macros.remove(name)
    }

    /// Save (or replace) a named macro.
    pub fn save(&mut self, macro_: Macro) -> Result<(), MacroError> {
        if !self.macros.contains_key(macro_.name()) && self.macros.len() >= MAX_LIBRARY_MACROS {
            return Err(MacroError::TooManyMacros {
                max: MAX_LIBRARY_MACROS,
            });
        }
        self.macros.insert(macro_.name().to_owned(), macro_);
        Ok(())
    }

    /// Create and save a named macro from commands.
    pub fn save_named(
        &mut self,
        name: impl Into<String>,
        commands: Vec<MacroCommand>,
    ) -> Result<(), MacroError> {
        self.save(Macro::new(name, commands)?)
    }

    /// Versioned line-oriented text encoding. Macro names are hex encoded so
    /// spaces and non-ASCII names round-trip unambiguously.
    pub fn encode(&self) -> String {
        let mut output = String::new();
        output.push_str(MACRO_FILE_HEADER);
        output.push('\n');
        for macro_ in self.macros.values() {
            output.push_str("macro\t");
            output.push_str(&hex_encode(macro_.name().as_bytes()));
            output.push('\t');
            output.push_str(&macro_.commands().len().to_string());
            output.push('\n');
            for command in macro_.commands() {
                output.push_str(command.action_name());
                output.push('\n');
            }
        }
        output
    }

    /// Decode a versioned macro library, rejecting malformed or unsupported
    /// files with a useful message.
    pub fn decode(input: &str) -> Result<Self, MacroError> {
        if input.len() > MAX_MACRO_FILE_BYTES {
            return Err(MacroError::InvalidFormat(format!(
                "the file exceeds the maximum size of {MAX_MACRO_FILE_BYTES} bytes"
            )));
        }
        let mut lines = input.lines();
        let Some(header) = lines.next() else {
            return Err(MacroError::InvalidFormat("the file is empty".into()));
        };
        if header.trim_end_matches('\r') != MACRO_FILE_HEADER {
            return Err(MacroError::InvalidFormat(
                "unsupported macro file header".into(),
            ));
        }

        let mut library = Self::new();
        while let Some(raw) = lines.next() {
            let line = raw.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split('\t');
            match parts.next() {
                Some("macro") => {}
                _ => return Err(MacroError::InvalidFormat("expected a macro record".into())),
            }
            let name_hex = parts.next().ok_or_else(|| {
                MacroError::InvalidFormat("macro record is missing the name".into())
            })?;
            let count_text = parts.next().ok_or_else(|| {
                MacroError::InvalidFormat("macro record is missing the step count".into())
            })?;
            if parts.next().is_some() {
                return Err(MacroError::InvalidFormat(
                    "macro record has extra fields".into(),
                ));
            }
            let name = String::from_utf8(hex_decode(name_hex)?).map_err(|_| {
                MacroError::InvalidFormat("the macro name is not valid UTF-8".into())
            })?;
            validate_macro_name(&name)?;
            if library.macros.contains_key(&name) {
                return Err(MacroError::InvalidFormat(format!(
                    "duplicate macro name \"{name}\""
                )));
            }
            let count: usize = count_text.parse().map_err(|_| {
                MacroError::InvalidFormat("the macro step count is not a number".into())
            })?;
            if count == 0 {
                return Err(MacroError::EmptyMacro);
            }
            if count > MAX_RECORDED_STEPS {
                return Err(MacroError::RecordingTooLong {
                    max: MAX_RECORDED_STEPS,
                });
            }
            if library.macros.len() >= MAX_LIBRARY_MACROS {
                return Err(MacroError::TooManyMacros {
                    max: MAX_LIBRARY_MACROS,
                });
            }
            let mut commands = Vec::with_capacity(count);
            for _ in 0..count {
                let action = lines.next().ok_or_else(|| {
                    MacroError::InvalidFormat(format!(
                        "macro \"{name}\" ended before all {count} commands were read"
                    ))
                })?;
                let action = action.trim_end_matches('\r');
                let command = MacroCommand::from_action_name(action)
                    .ok_or_else(|| MacroError::UnsupportedCommand(action.to_owned()))?;
                commands.push(command);
            }
            library
                .macros
                .insert(name.clone(), Macro { name, commands });
        }
        Ok(library)
    }

    /// Explicitly save the library to `path`. Replay never calls this.
    pub fn save_to_path(&self, path: impl AsRef<Path>) -> Result<(), MacroError> {
        let path = path.as_ref();
        let encoded = self.encode();
        if encoded.len() > MAX_MACRO_FILE_BYTES {
            return Err(MacroError::InvalidFormat(format!(
                "the library exceeds the maximum size of {MAX_MACRO_FILE_BYTES} bytes"
            )));
        }
        write_exact(path, encoded.as_bytes()).map_err(|error| {
            MacroError::Io(format!("cannot save macros to {}: {error}", path.display()))
        })
    }

    /// Load a library from `path`, bounding the file size.
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self, MacroError> {
        let path = path.as_ref();
        let contents = read_exact_bounded(path, MAX_MACRO_FILE_BYTES as u64).map_err(|error| {
            MacroError::Io(format!(
                "cannot read macro file {}: {error}",
                path.display()
            ))
        })?;
        let BoundedRead::Bytes(contents) = contents else {
            return Err(MacroError::InvalidFormat(format!(
                "macro file {} is too large (maximum {MAX_MACRO_FILE_BYTES} bytes)",
                path.display()
            )));
        };
        let text = std::str::from_utf8(&contents).map_err(|error| {
            MacroError::InvalidFormat(format!("macro file is not UTF-8: {error}"))
        })?;
        Self::decode(text)
    }
}

/// Gate consulted before replaying each run and step.
pub trait ReplayGuard {
    /// Refuse replay while the target document is read-only.
    fn is_read_only(&self) -> bool {
        false
    }

    /// The window's currently active document, when known. When `Some`, it must
    /// keep matching the target engine's document for the whole replay.
    fn active_document(&self) -> Option<DocumentId> {
        None
    }
}

/// A guard that allows any writable document; useful for headless callers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllowReplay;

impl ReplayGuard for AllowReplay {}

/// A fixed snapshot guard for tests and simple callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentGuard {
    pub active_document: Option<DocumentId>,
    pub read_only: bool,
}

impl DocumentGuard {
    pub fn writable(document: DocumentId) -> Self {
        Self {
            active_document: Some(document),
            read_only: false,
        }
    }

    pub fn read_only(document: DocumentId) -> Self {
        Self {
            active_document: Some(document),
            read_only: true,
        }
    }
}

impl ReplayGuard for DocumentGuard {
    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn active_document(&self) -> Option<DocumentId> {
        self.active_document
    }
}

/// Cancellation and progress hooks consulted during replay.
pub trait ReplayControl {
    fn is_cancelled(&self) -> bool {
        false
    }

    fn after_step(&self, _run: usize, _step: usize, _total_steps: usize) {}

    fn after_run(&self, _run: usize, _total_runs: usize) {}
}

impl ReplayControl for Cancellation {
    fn is_cancelled(&self) -> bool {
        Cancellation::is_cancelled(self)
    }
}

/// A control that never cancels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoCancellation;

impl ReplayControl for NoCancellation {}

/// Replay repetition options. Repetitions are bounded to `1..=MAX_REPETITIONS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplayOptions {
    pub repetitions: usize,
}

impl Default for ReplayOptions {
    fn default() -> Self {
        Self { repetitions: 1 }
    }
}

impl ReplayOptions {
    pub fn new(repetitions: usize) -> Self {
        Self { repetitions }
    }
}

/// Result of a completed replay request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayOutcome {
    /// Number of completed repetitions.
    pub runs: usize,
    /// Number of runs that changed text (one undo unit each).
    pub edits: usize,
    /// Number of runs that left the text unchanged.
    pub skipped: usize,
    /// Live document version after the replay.
    pub version: Version,
    /// True when at least one run changed the text.
    pub text_changed: bool,
}

impl ReplayOutcome {
    pub fn edited(&self) -> bool {
        self.text_changed
    }
}

fn check_guard(engine: &dyn EditorEngine, guard: &dyn ReplayGuard) -> Result<(), MacroError> {
    if guard.is_read_only() {
        return Err(MacroError::ReadOnly);
    }
    if let Some(expected) = guard.active_document() {
        let actual = engine.version().document;
        if expected != actual {
            return Err(MacroError::WrongDocument { expected, actual });
        }
    }
    Ok(())
}

fn map_apply_error(
    error: CommandError,
    engine: &dyn EditorEngine,
    expected: Version,
) -> MacroError {
    match error {
        CommandError::WrongDocument => MacroError::WrongDocument {
            expected: expected.document,
            actual: engine.version().document,
        },
        CommandError::StaleRevision => MacroError::StaleRevision,
        other => MacroError::Apply(other.to_string()),
    }
}

fn execute_step(
    scratch: &ScratchEngine,
    command: MacroCommand,
    formatter_for: &mut dyn FnMut(Option<Language>) -> Option<&'static dyn Formatter>,
    run: usize,
    step: usize,
) -> Result<(), MacroError> {
    if let Some(format_command) = command.rustpad_command() {
        let language = scratch.language();
        let Some(formatter) = formatter_for(language) else {
            return Err(MacroError::FormatterUnavailable {
                run,
                step,
                command,
                language,
            });
        };
        return crate::run_command(scratch, format_command, formatter)
            .map(|_| ())
            .map_err(|error| MacroError::CommandFailed {
                run,
                step,
                command,
                message: error.to_string(),
            });
    }
    if let Some(action) = command.line_action() {
        return crate::lines::run(scratch, action)
            .map(|_| ())
            .map_err(|error| MacroError::CommandFailed {
                run,
                step,
                command,
                message: error.to_string(),
            });
    }
    if let Some(operation) = command.line_operation() {
        return execute_line_operation(scratch, operation).map_err(|error| {
            MacroError::CommandFailed {
                run,
                step,
                command,
                message: error.to_string(),
            }
        });
    }
    Err(MacroError::UnsupportedCommand(
        command.action_name().to_owned(),
    ))
}

fn restore_selection(
    engine: &dyn EditorEngine,
    selection: Option<Range<usize>>,
    caret: Option<usize>,
) -> Result<(), MacroError> {
    let range = match selection {
        Some(range) => range,
        None => {
            let text = engine.text();
            let mut position = caret.unwrap_or(0).min(text.len());
            while position > 0 && !text.is_char_boundary(position) {
                position -= 1;
            }
            position..position
        }
    };
    engine
        .select(range)
        .map_err(|error| MacroError::Selection(error.to_string()))
}

/// Smallest single edit that turns `old` into `new` on UTF-8 boundaries.
fn diff_edit(old: &str, new: &str) -> Option<Edit> {
    if old == new {
        return None;
    }
    let old_bytes = old.as_bytes();
    let new_bytes = new.as_bytes();
    let max_prefix = old.len().min(new.len());
    let mut prefix = 0usize;
    while prefix < max_prefix && old_bytes[prefix] == new_bytes[prefix] {
        prefix += 1;
    }
    while prefix > 0 && (!old.is_char_boundary(prefix) || !new.is_char_boundary(prefix)) {
        prefix -= 1;
    }
    let max_suffix = (old.len() - prefix).min(new.len() - prefix);
    let mut suffix = 0usize;
    while suffix < max_suffix
        && old_bytes[old.len() - 1 - suffix] == new_bytes[new.len() - 1 - suffix]
    {
        suffix += 1;
    }
    while suffix > 0
        && (!old.is_char_boundary(old.len() - suffix) || !new.is_char_boundary(new.len() - suffix))
    {
        suffix -= 1;
    }
    Some(Edit {
        range: prefix..(old.len() - suffix),
        replacement: new[prefix..new.len() - suffix].to_owned(),
    })
}

fn check_version(current: Version, expected: Version) -> Result<(), CommandError> {
    if current.document != expected.document {
        return Err(CommandError::WrongDocument);
    }
    if current.revision != expected.revision {
        return Err(CommandError::StaleRevision);
    }
    Ok(())
}

fn scratch_selection_after(edit: &Edit, old_len: usize) -> Option<Range<usize>> {
    let end = edit.range.start + edit.replacement.len();
    (edit.range != (0..old_len) && end > edit.range.start).then_some(edit.range.start..end)
}

#[derive(Debug)]
struct ScratchState {
    revision: u64,
    text: String,
    selection: Option<Range<usize>>,
    caret: Option<usize>,
    language: Option<Language>,
}

/// Headless engine used to evaluate a complete macro run before committing it
/// once to the live document.
struct ScratchEngine {
    document: DocumentId,
    track_caret: bool,
    state: RefCell<ScratchState>,
}

impl ScratchEngine {
    fn new(
        version: Version,
        text: String,
        selection: Option<Range<usize>>,
        caret: Option<usize>,
        language: Option<Language>,
    ) -> Self {
        Self {
            document: version.document,
            track_caret: caret.is_some(),
            state: RefCell::new(ScratchState {
                revision: version.revision.0,
                text,
                selection,
                caret,
                language,
            }),
        }
    }

    fn finish(self) -> (String, Option<Range<usize>>, Option<usize>) {
        let state = self.state.into_inner();
        (state.text, state.selection, state.caret)
    }
}

impl EditorEngine for ScratchEngine {
    fn version(&self) -> Version {
        let state = self.state.borrow();
        Version {
            document: self.document,
            revision: Revision(state.revision),
        }
    }

    fn text(&self) -> String {
        self.state.borrow().text.clone()
    }

    fn load(&self, text: &str) {
        let mut state = self.state.borrow_mut();
        state.text = text.to_owned();
        state.selection = None;
        state.revision += 1;
        if self.track_caret {
            state.caret = Some(0);
        }
    }

    fn selection(&self) -> Option<Range<usize>> {
        self.state.borrow().selection.clone()
    }

    fn select(&self, range: Range<usize>) -> Result<(), CommandError> {
        let mut state = self.state.borrow_mut();
        state
            .text
            .get(range.clone())
            .ok_or(CommandError::InvalidSelection)?;
        state.selection = (!range.is_empty()).then_some(range.clone());
        if self.track_caret {
            state.caret = Some(range.start);
        }
        Ok(())
    }

    fn caret(&self) -> Option<usize> {
        self.state.borrow().caret
    }

    fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError> {
        check_version(self.version(), expected)?;
        let mut state = self.state.borrow_mut();
        state
            .text
            .get(edit.range.clone())
            .ok_or(CommandError::InvalidSelection)?;
        let previous_len = state.text.len();
        state.selection = scratch_selection_after(edit, previous_len);
        state
            .text
            .replace_range(edit.range.clone(), &edit.replacement);
        let new_caret = if self.track_caret {
            Some(
                state
                    .selection
                    .as_ref()
                    .map_or(edit.range.start, |range| range.start),
            )
        } else {
            None
        };
        state.caret = new_caret;
        state.revision += 1;
        drop(state);
        Ok(self.version())
    }

    fn undo(&self) -> bool {
        false
    }

    fn language(&self) -> Option<Language> {
        self.state.borrow().language
    }

    fn set_language(&self, language: Option<Language>) -> bool {
        self.state.borrow_mut().language = language;
        true
    }

    fn focus(&self) {}
}

// ---------------------------------------------------------------------------
// Multiline cleanup operations (same semantics as the Tools menu line tools,
// executed through Snapshot::run so the revision guard and selection handling
// stay identical).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineOperation {
    SortAscending,
    SortDescending,
    RemoveDuplicates,
    RemoveBlank,
}

const BOM: char = '\u{feff}';

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Line<'a> {
    content: &'a str,
    ending: &'a str,
}

fn split_lines(block: &str) -> Vec<Line<'_>> {
    let bytes = block.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        let end = match bytes[index] {
            b'\n' => index + 1,
            b'\r' if bytes.get(index + 1) == Some(&b'\n') => index + 2,
            b'\r' => index + 1,
            _ => {
                index += 1;
                continue;
            }
        };
        lines.push(Line {
            content: &block[start..index],
            ending: &block[index..end],
        });
        start = end;
        index = end;
    }
    if start < bytes.len() {
        lines.push(Line {
            content: &block[start..],
            ending: "",
        });
    }
    lines
}

fn line_start(text: &str, position: usize) -> usize {
    let bytes = text.as_bytes();
    let mut position = position;
    loop {
        match bytes[..position]
            .iter()
            .rposition(|&byte| byte == b'\n' || byte == b'\r')
        {
            None => return 0,
            Some(index)
                if bytes[index] == b'\r'
                    && index + 1 == position
                    && bytes.get(position) == Some(&b'\n') =>
            {
                position = index;
            }
            Some(index) => return index + 1,
        }
    }
}

fn line_end(text: &str, last: usize) -> usize {
    let bytes = text.as_bytes();
    match bytes[last..]
        .iter()
        .position(|&byte| byte == b'\n' || byte == b'\r')
    {
        None => text.len(),
        Some(offset) => {
            let index = last + offset;
            if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
                index + 2
            } else {
                index + 1
            }
        }
    }
}

fn line_scope(text: &str, selection: Option<&Range<usize>>) -> Result<Range<usize>, CommandError> {
    let (start, end) = match selection {
        Some(range) if text.get(range.clone()).is_none() => {
            return Err(CommandError::InvalidSelection)
        }
        Some(range) if !range.is_empty() => {
            (line_start(text, range.start), line_end(text, range.end - 1))
        }
        _ => (0, text.len()),
    };
    let start = if start == 0 && text.starts_with(BOM) {
        BOM.len_utf8()
    } else {
        start
    };
    Ok(start..end.max(start))
}

fn transform_lines(block: &str, operation: LineOperation) -> String {
    let lines = split_lines(block);
    let mut output = String::with_capacity(block.len());
    match operation {
        LineOperation::SortAscending | LineOperation::SortDescending => {
            let mut contents: Vec<&str> = lines.iter().map(|line| line.content).collect();
            if operation == LineOperation::SortAscending {
                contents.sort();
            } else {
                contents.sort_by_key(|content| std::cmp::Reverse(*content));
            }
            for (content, slot) in contents.iter().zip(&lines) {
                output.push_str(content);
                output.push_str(slot.ending);
            }
        }
        LineOperation::RemoveDuplicates | LineOperation::RemoveBlank => {
            let survivors: Vec<Line<'_>> = if operation == LineOperation::RemoveDuplicates {
                let mut seen = HashSet::with_capacity(lines.len());
                lines
                    .iter()
                    .copied()
                    .filter(|line| seen.insert(line.content))
                    .collect()
            } else {
                lines
                    .iter()
                    .copied()
                    .filter(|line| !line.content.chars().all(char::is_whitespace))
                    .collect()
            };
            let final_ending = lines.last().map_or("", |line| line.ending);
            for (index, line) in survivors.iter().enumerate() {
                output.push_str(line.content);
                output.push_str(if index + 1 == survivors.len() {
                    final_ending
                } else {
                    line.ending
                });
            }
        }
    }
    output
}

struct LineOperationFormatter {
    operation: LineOperation,
}

impl Formatter for LineOperationFormatter {
    fn pretty_print(&self, input: &str) -> Result<String, Diagnostic> {
        Ok(transform_lines(input, self.operation))
    }

    fn minify(&self, input: &str) -> Result<String, Diagnostic> {
        Ok(transform_lines(input, self.operation))
    }

    fn validate(&self, _input: &str) -> Result<(), Diagnostic> {
        Ok(())
    }
}

fn execute_line_operation(
    engine: &dyn EditorEngine,
    operation: LineOperation,
) -> Result<(), CommandError> {
    let text = engine.text();
    let version = engine.version();
    let selection = engine.selection();
    let had_selection = selection.is_some();
    let scope = line_scope(&text, selection.as_ref())?;
    if scope.is_empty() {
        return Ok(());
    }
    let formatter = LineOperationFormatter { operation };
    let snapshot = Snapshot {
        version,
        text: &text,
        selection: Some(scope.clone()),
    };
    let result = snapshot.run(Command::PrettyPrint, &formatter)?;
    let Some(edit) = result.into_edit(engine.version())? else {
        return Ok(());
    };
    let after = scope.start..scope.start + edit.replacement.len();
    engine.replace(version, &edit)?;
    if had_selection {
        engine.select(after)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Macro library serialization helpers
// ---------------------------------------------------------------------------

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn hex_decode(input: &str) -> Result<Vec<u8>, MacroError> {
    let bytes = input.as_bytes();
    let (pairs, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(MacroError::InvalidFormat(
            "the macro name has an invalid encoded length".into(),
        ));
    }
    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let mut decoded = Vec::with_capacity(bytes.len() / 2);
    for pair in pairs {
        let Some(high) = nibble(pair[0]) else {
            return Err(MacroError::InvalidFormat(
                "the macro name has an invalid hex digit".into(),
            ));
        };
        let Some(low) = nibble(pair[1]) else {
            return Err(MacroError::InvalidFormat(
                "the macro name has an invalid hex digit".into(),
            ));
        };
        decoded.push((high << 4) | low);
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EditorEngine, MemoryEngine};
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn resolver() -> impl FnMut(Option<Language>) -> Option<&'static dyn Formatter> {
        |language| language.and_then(rustpad_tools::formatter_for)
    }

    fn json_engine(text: &str) -> MemoryEngine {
        let engine = MemoryEngine::new();
        assert!(engine.set_language(Some(Language::Json)));
        engine.load(text);
        engine
    }

    #[test]
    fn t095_record_stop_name_save_and_exclude_external_or_file_commands() {
        let mut recorder = MacroRecorder::new();
        assert_eq!(recorder.start(), Ok(()));
        assert_eq!(recorder.start(), Err(MacroError::AlreadyRecording));
        assert!(recorder.try_record_action("minify").unwrap());
        assert!(recorder.try_record_action("win.pretty-print").unwrap());
        // File operations and external commands are excluded, not recorded.
        assert!(!recorder.try_record_action("save").unwrap());
        assert!(!recorder.try_record_action("save-as").unwrap());
        assert!(!recorder.try_record_action("save-all").unwrap());
        assert!(!recorder.try_record_action("run-user-command").unwrap());
        assert!(!recorder.try_record_action("external-command").unwrap());
        assert!(recorder.try_record_action("sort-lines-ascending").unwrap());
        assert_eq!(
            recorder.record_action("save"),
            Err(MacroError::UnsupportedCommand("save".into()))
        );
        assert_eq!(recorder.len(), 3);
        assert_eq!(
            recorder.record_action(""),
            Err(MacroError::UnsupportedCommand(String::new()))
        );
        let recording = recorder.stop().unwrap();
        assert_eq!(
            recording.commands(),
            &[
                MacroCommand::Minify,
                MacroCommand::PrettyPrint,
                MacroCommand::SortLinesAscending
            ]
        );
        assert_eq!(recorder.stop(), Err(MacroError::NotRecording));
        assert_eq!(
            recorder.try_record_action("minify"),
            Err(MacroError::NotRecording)
        );

        // Stopping an empty recording errors and leaves the recorder idle.
        assert_eq!(recorder.start(), Ok(()));
        assert_eq!(recorder.stop(), Err(MacroError::EmptyMacro));
        assert!(!recorder.is_recording());

        // Cancelling discards the partial recording; an invalid name when
        // stopping does not lose the recording, so naming can be retried.
        assert_eq!(recorder.start(), Ok(()));
        recorder.record(MacroCommand::Minify).unwrap();
        recorder.cancel();
        assert!(!recorder.is_recording());
        assert_eq!(recorder.start(), Ok(()));
        recorder.record(MacroCommand::Minify).unwrap();
        assert_eq!(recorder.stop_named("  "), Err(MacroError::EmptyName));
        assert!(recorder.is_recording());
        let retried = recorder.stop_named("retried").unwrap();
        assert_eq!(retried.name(), "retried");
        assert_eq!(retried.commands(), &[MacroCommand::Minify]);

        // Naming validates the name without losing the stopped commands.
        assert_eq!(
            recording.clone().named("   ").unwrap_err(),
            MacroError::EmptyName
        );
        assert!(matches!(
            recording.clone().named("bad\nname").unwrap_err(),
            MacroError::InvalidName(_)
        ));
        let macro_ = recording.named("cleanup").unwrap();
        assert_eq!(macro_.name(), "cleanup");
        assert_eq!(
            macro_.action_names(),
            vec!["minify", "pretty-print", "sort-lines-ascending"]
        );

        let mut library = MacroLibrary::new();
        library.save(macro_.clone()).unwrap();
        assert_eq!(library.get("cleanup"), Some(&macro_));
        assert_eq!(library.names(), vec!["cleanup"]);

        let encoded = library.encode();
        assert_eq!(MacroLibrary::decode(&encoded).unwrap(), library);
        assert_eq!(
            MacroLibrary::decode("not-a-macro-file\n").unwrap_err(),
            MacroError::InvalidFormat("unsupported macro file header".into())
        );
        let bad_record = format!(
            "{MACRO_FILE_HEADER}\nmacro\t{}\t1\nsave\n",
            hex_encode(b"bad")
        );
        assert_eq!(
            MacroLibrary::decode(&bad_record).unwrap_err(),
            MacroError::UnsupportedCommand("save".into())
        );

        // Explicit save/load round-trips, and replay never rewrites the file.
        let path = std::env::temp_dir().join(format!(
            "rustpad-t095-{}-{}.macros",
            std::process::id(),
            DocumentId::fresh().0
        ));
        library.save_to_path(&path).unwrap();
        let loaded = MacroLibrary::load_from_path(&path).unwrap();
        assert_eq!(loaded, library);
        let saved_bytes = std::fs::read(&path).unwrap();

        let engine = json_engine("{\n\n  \"a\": 1\n}\n");
        let mut resolve = resolver();
        let outcome = macro_.replay_simple(&engine, &mut resolve, 1).unwrap();
        assert!(outcome.text_changed);
        assert_eq!(std::fs::read(&path).unwrap(), saved_bytes);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn t095_oversized_macro_library_preserves_the_last_saved_copy() {
        let path = std::env::temp_dir().join(format!(
            "rustpad-t095-oversize-{}-{}.macros",
            std::process::id(),
            DocumentId::fresh().0
        ));
        let mut library = MacroLibrary::new();
        library
            .save_named("original", vec![MacroCommand::Minify])
            .unwrap();
        library.save_to_path(&path).unwrap();
        let saved = library.clone();
        let commands = vec![MacroCommand::SortLinesAscending; MAX_RECORDED_STEPS];
        for index in 0..(MAX_LIBRARY_MACROS - 1) {
            library
                .save_named(index.to_string(), commands.clone())
                .unwrap();
        }
        assert!(matches!(
            library.save_to_path(&path),
            Err(MacroError::InvalidFormat(_))
        ));
        assert_eq!(MacroLibrary::load_from_path(&path).unwrap(), saved);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn t095_acceptance_replay_multiline_cleanup_twice_and_undo_each_run_once() {
        let engine = json_engine(
            "{\n  \"name\": \"RustPad\",\n\n  \"items\": [1, 2, 3],\n\n  \"ok\": true\n}\n",
        );
        let original = engine.text();

        let mut recorder = MacroRecorder::new();
        recorder.start().unwrap();
        recorder.record_action("remove-blank-lines").unwrap();
        recorder.record_action("pretty-print").unwrap();
        let cleanup = recorder.stop_named("multiline cleanup").unwrap();

        let mut resolve = resolver();
        let mut cleaned_runs = Vec::new();
        for replay_number in 1..=2 {
            let outcome = cleanup.replay_simple(&engine, &mut resolve, 1).unwrap();
            assert_eq!(outcome.runs, 1, "replay {replay_number}");
            assert_eq!(outcome.edits, 1, "replay {replay_number}");
            assert_eq!(outcome.skipped, 0, "replay {replay_number}");
            assert!(outcome.text_changed);
            assert_eq!(outcome.version, engine.version());

            let cleaned = engine.text();
            assert_ne!(cleaned, original, "replay {replay_number} changed text");
            assert!(
                !cleaned.contains("\n\n"),
                "blank lines removed by replay {replay_number}: {cleaned:?}"
            );
            assert_eq!(
                engine.undo_depth(),
                1,
                "both commands of replay {replay_number} must be one undo unit"
            );
            let edited_version = engine.version();
            assert!(
                engine.undo(),
                "one undo must restore replay {replay_number}"
            );
            assert_eq!(engine.text(), original);
            assert_eq!(engine.undo_depth(), 0);
            assert!(engine.version().revision > edited_version.revision);
            assert!(!engine.undo());
            cleaned_runs.push(cleaned);
        }
        assert_eq!(cleaned_runs[0], cleaned_runs[1]);
    }

    #[test]
    fn t095_repetitions_each_undo_once_and_bounds_are_enforced() {
        let engine = MemoryEngine::new();
        engine.load("a\nb\n");
        let original = engine.text();
        let duplicate = Macro::new("duplicate", vec![MacroCommand::DuplicateLine]).unwrap();
        let mut resolve = resolver();

        let outcome = duplicate.replay_simple(&engine, &mut resolve, 2).unwrap();
        assert_eq!(outcome.runs, 2);
        assert_eq!(outcome.edits, 2);
        assert_eq!(outcome.skipped, 0);
        assert_eq!(engine.text(), "a\na\na\nb\n");
        assert_eq!(engine.undo_depth(), 2);
        assert!(engine.undo());
        assert_eq!(engine.text(), "a\na\nb\n");
        assert!(engine.undo());
        assert_eq!(engine.text(), original);
        assert!(!engine.undo());

        for requested in [0usize, MAX_REPETITIONS + 1] {
            let error = duplicate
                .replay_simple(&engine, &mut resolve, requested)
                .unwrap_err();
            assert_eq!(
                error,
                MacroError::InvalidRepetitions {
                    requested,
                    max: MAX_REPETITIONS
                }
            );
            assert!(error.to_string().contains("repetition"));
            assert_eq!(engine.text(), original);
            assert_eq!(engine.undo_depth(), 0);
        }

        assert_eq!(
            Macro::new("", vec![MacroCommand::Minify]).unwrap_err(),
            MacroError::EmptyName
        );
        assert_eq!(
            Macro::new("empty", Vec::new()).unwrap_err(),
            MacroError::EmptyMacro
        );
        assert_eq!(
            Macro::new(
                "x".repeat(MAX_MACRO_NAME_CHARS + 1),
                vec![MacroCommand::Minify]
            )
            .unwrap_err(),
            MacroError::NameTooLong {
                max: MAX_MACRO_NAME_CHARS
            }
        );
        assert_eq!(
            Macro::new("long", vec![MacroCommand::Minify; MAX_RECORDED_STEPS + 1]).unwrap_err(),
            MacroError::RecordingTooLong {
                max: MAX_RECORDED_STEPS
            }
        );
    }

    struct CancelAfterRuns {
        cancel: Cell<bool>,
        at: usize,
    }

    impl ReplayControl for CancelAfterRuns {
        fn is_cancelled(&self) -> bool {
            self.cancel.get()
        }

        fn after_run(&self, run: usize, _total: usize) {
            if run >= self.at {
                self.cancel.set(true);
            }
        }
    }

    struct CancelAfterSteps {
        cancel: Cell<bool>,
        at: usize,
    }

    impl ReplayControl for CancelAfterSteps {
        fn is_cancelled(&self) -> bool {
            self.cancel.get()
        }

        fn after_step(&self, _run: usize, step: usize, _total: usize) {
            if step >= self.at {
                self.cancel.set(true);
            }
        }
    }

    #[test]
    fn t095_cancel_repeated_macro_keeps_completed_runs_and_discards_in_progress_run() {
        let engine = MemoryEngine::new();
        engine.load("alpha\nbeta\n");
        let original = engine.text();
        let duplicate = Macro::new("repeat", vec![MacroCommand::DuplicateLine]).unwrap();
        let control = CancelAfterRuns {
            cancel: Cell::new(false),
            at: 1,
        };
        let mut resolve = resolver();
        let error = duplicate
            .replay(
                &engine,
                &mut resolve,
                &AllowReplay,
                &control,
                ReplayOptions::new(50),
            )
            .unwrap_err();
        assert_eq!(
            error,
            MacroError::Cancelled {
                completed_runs: 1,
                repetitions: 50
            }
        );
        let message = error.to_string();
        assert!(message.contains("cancelled"), "{message}");
        assert!(message.contains("1 of 50"), "{message}");
        assert_eq!(engine.text(), "alpha\nalpha\nbeta\n");
        assert_eq!(engine.undo_depth(), 1);
        assert!(engine.undo());
        assert_eq!(engine.text(), original);
        assert_eq!(engine.undo_depth(), 0);

        // Cancellation inside a run discards that run without touching text.
        let cleanup = Macro::new(
            "cleanup",
            vec![MacroCommand::RemoveBlankLines, MacroCommand::PrettyPrint],
        )
        .unwrap();
        let engine2 = json_engine("{\n\n  \"a\": 1\n}\n");
        let original2 = engine2.text();
        let control = CancelAfterSteps {
            cancel: Cell::new(false),
            at: 1,
        };
        let error = cleanup
            .replay(
                &engine2,
                &mut resolve,
                &AllowReplay,
                &control,
                ReplayOptions::new(3),
            )
            .unwrap_err();
        assert_eq!(
            error,
            MacroError::Cancelled {
                completed_runs: 0,
                repetitions: 3
            }
        );
        assert!(error.to_string().contains("not changed"));
        assert_eq!(engine2.text(), original2);
        assert_eq!(engine2.undo_depth(), 0);

        // A pre-cancelled shared token also refuses before editing.
        let token = Cancellation::default();
        token.cancel();
        let error = duplicate
            .replay(
                &engine2,
                &mut resolve,
                &AllowReplay,
                &token,
                ReplayOptions::new(4),
            )
            .unwrap_err();
        assert_eq!(
            error,
            MacroError::Cancelled {
                completed_runs: 0,
                repetitions: 4
            }
        );
        assert_eq!(engine2.text(), original2);
        assert_eq!(engine2.undo_depth(), 0);
    }

    struct FlipReadOnlyGuard {
        document: DocumentId,
        calls: Cell<usize>,
        flip_after: usize,
    }

    impl ReplayGuard for FlipReadOnlyGuard {
        fn is_read_only(&self) -> bool {
            let call = self.calls.get() + 1;
            self.calls.set(call);
            call > self.flip_after
        }

        fn active_document(&self) -> Option<DocumentId> {
            Some(self.document)
        }
    }

    #[test]
    fn t095_replay_checks_active_document_and_respects_read_only() {
        let cleanup = Macro::new(
            "cleanup",
            vec![MacroCommand::RemoveBlankLines, MacroCommand::PrettyPrint],
        )
        .unwrap();
        let engine = json_engine("{\n\n  \"a\": 1\n}\n");
        let original = engine.text();
        let document = engine.version().document;
        let mut resolve = resolver();

        let read_only = DocumentGuard::read_only(document);
        let error = cleanup
            .replay(
                &engine,
                &mut resolve,
                &read_only,
                &NoCancellation,
                ReplayOptions::new(1),
            )
            .unwrap_err();
        assert_eq!(error, MacroError::ReadOnly);
        assert!(error.to_string().contains("read-only"));
        assert_eq!(engine.text(), original);
        assert_eq!(engine.version().document, document);
        assert_eq!(engine.undo_depth(), 0);

        let wrong = DocumentGuard::writable(DocumentId::fresh());
        let error = cleanup
            .replay(
                &engine,
                &mut resolve,
                &wrong,
                &NoCancellation,
                ReplayOptions::new(1),
            )
            .unwrap_err();
        assert!(matches!(
            error,
            MacroError::WrongDocument { actual, expected }
                if actual == document && expected != document
        ));
        assert!(error.to_string().contains("active document"));
        assert_eq!(engine.text(), original);
        assert_eq!(engine.undo_depth(), 0);

        // The guard is consulted between steps: turning read-only after the
        // first scratch step still refuses the whole run.
        let guard = FlipReadOnlyGuard {
            document,
            calls: Cell::new(0),
            flip_after: 3,
        };
        let error = cleanup
            .replay(
                &engine,
                &mut resolve,
                &guard,
                &NoCancellation,
                ReplayOptions::new(1),
            )
            .unwrap_err();
        assert_eq!(error, MacroError::ReadOnly);
        assert_eq!(engine.text(), original);
        assert_eq!(engine.undo_depth(), 0);
    }

    struct SecondCallFails {
        calls: AtomicUsize,
    }

    impl Formatter for SecondCallFails {
        fn pretty_print(&self, input: &str) -> Result<String, Diagnostic> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(format!("CLEAN:{input}"))
            } else {
                Err(Diagnostic {
                    line: 1,
                    column: 1,
                    message: "synthetic formatter failure".into(),
                })
            }
        }

        fn minify(&self, _input: &str) -> Result<String, Diagnostic> {
            Err(Diagnostic {
                line: 1,
                column: 1,
                message: "unused".into(),
            })
        }

        fn validate(&self, _input: &str) -> Result<(), Diagnostic> {
            Ok(())
        }
    }

    #[test]
    fn t095_failure_leaves_recoverable_document_and_useful_message() {
        let invalid_engine = json_engine("{\n\n  \"a\": \n}\n");
        let invalid_original = invalid_engine.text();
        let format_macro = Macro::new(
            "pretty",
            vec![
                MacroCommand::RemoveBlankLines,
                MacroCommand::PrettyPrint,
                MacroCommand::Minify,
            ],
        )
        .unwrap();
        let mut resolve = resolver();
        let error = format_macro
            .replay_simple(&invalid_engine, &mut resolve, 1)
            .unwrap_err();
        match &error {
            MacroError::CommandFailed {
                run,
                step,
                command,
                message,
            } => {
                // The first command changed the scratch copy; the failing
                // format step must discard the whole in-progress run.
                assert_eq!((*run, *step), (1, 2));
                assert_eq!(*command, MacroCommand::PrettyPrint);
                assert!(message.contains("line"), "{message}");
            }
            other => panic!("expected CommandFailed, got {other:?}"),
        }
        let message = error.to_string();
        assert!(message.contains("pretty-print"), "{message}");
        assert!(message.contains("not applied"), "{message}");
        assert_eq!(invalid_engine.text(), invalid_original);
        assert_eq!(invalid_engine.undo_depth(), 0);

        // Failure on a later repetition keeps earlier completed runs undoable.
        let engine = json_engine("dirty\n");
        let leaked: &'static SecondCallFails = Box::leak(Box::new(SecondCallFails {
            calls: AtomicUsize::new(0),
        }));
        let formatter: &'static dyn Formatter = leaked;
        let mut custom = move |_language: Option<Language>| Some(formatter);
        let repeat = Macro::new("repeat-format", vec![MacroCommand::PrettyPrint]).unwrap();
        let error = repeat.replay_simple(&engine, &mut custom, 2).unwrap_err();
        match &error {
            MacroError::CommandFailed {
                run,
                step,
                command,
                message,
            } => {
                assert_eq!((*run, *step), (2, 1));
                assert_eq!(*command, MacroCommand::PrettyPrint);
                assert!(message.contains("synthetic formatter failure"), "{message}");
            }
            other => panic!("expected CommandFailed, got {other:?}"),
        }
        let message = error.to_string();
        assert!(message.contains("run 2"), "{message}");
        assert!(message.contains("synthetic formatter failure"), "{message}");
        assert_eq!(engine.text(), "CLEAN:dirty\n");
        assert_eq!(engine.undo_depth(), 1);
        assert!(engine.undo());
        assert_eq!(engine.text(), "dirty\n");
        assert_eq!(engine.undo_depth(), 0);
    }

    #[test]
    fn t095_missing_formatter_fails_without_editing() {
        let engine = MemoryEngine::new();
        engine.load("{\"a\": 1}");
        let macro_ = Macro::new("format", vec![MacroCommand::PrettyPrint]).unwrap();
        let mut resolve = resolver();
        let error = macro_.replay_simple(&engine, &mut resolve, 1).unwrap_err();
        assert_eq!(
            error,
            MacroError::FormatterUnavailable {
                run: 1,
                step: 1,
                command: MacroCommand::PrettyPrint,
                language: None
            }
        );
        assert!(error.to_string().contains("no formatter"));
        assert_eq!(engine.text(), "{\"a\": 1}");
        assert_eq!(engine.undo_depth(), 0);
    }

    #[test]
    fn t095_sourceengine_replay_groups_multiline_cleanup_into_one_undo() {
        crate::gtk_thread::run(|| {
            let engine = crate::SourceEngine::new();
            assert!(engine.set_language(Some(Language::Json)));
            let original =
                "{\n  \"name\": \"RustPad\",\n\n  \"items\": [1, 2],\n  \"ok\": true\n}\n";
            engine.load(original);
            let cleanup = Macro::new(
                "cleanup",
                vec![MacroCommand::RemoveBlankLines, MacroCommand::PrettyPrint],
            )
            .unwrap();
            let mut resolve = resolver();
            let outcome = cleanup.replay_simple(&engine, &mut resolve, 1).unwrap();
            assert_eq!(outcome.edits, 1);
            let cleaned = engine.text();
            assert_ne!(cleaned, original);
            assert!(!cleaned.contains("\n\n"));
            // Both macro commands are grouped into one native undo unit.
            assert!(engine.undo());
            assert_eq!(engine.text(), original);
            assert!(!engine.undo());
        });
    }

    #[test]
    fn t095_supported_line_cleanup_commands_replay_and_undo_once() {
        let cases = [
            (MacroCommand::SortLinesAscending, "b\na\nc\n", "a\nb\nc\n"),
            (MacroCommand::SortLinesDescending, "a\nb\nc\n", "c\nb\na\n"),
            (MacroCommand::RemoveDuplicateLines, "a\nb\na\n", "a\nb\n"),
            (MacroCommand::RemoveBlankLines, "a\n\n  \nb\n", "a\nb\n"),
        ];
        let mut resolve = resolver();
        for (command, input, expected) in cases {
            let engine = MemoryEngine::new();
            engine.load(input);
            let macro_ = Macro::new("line-op", vec![command]).unwrap();
            let outcome = macro_.replay_simple(&engine, &mut resolve, 1).unwrap();
            assert_eq!(outcome.edits, 1, "{command:?}");
            assert_eq!(engine.text(), expected, "{command:?}");
            assert_eq!(engine.undo_depth(), 1, "{command:?}");
            assert!(engine.undo(), "{command:?}");
            assert_eq!(engine.text(), input, "{command:?}");
        }
    }
}
