//! Macro recording, naming, persistence and replay wiring (T098/T099).
//!
//! A macro is a sequence of intrinsic editor commands recorded through the
//! shell dispatch path.  Replay uses [`rustpad_editor::macros::Macro::replay`]
//! on the live document: every run is committed as one undo unit, the guard
//! checks read-only state and the active document between steps, and a shared
//! cancellation token stops repeated runs while keeping already completed
//! runs undoable.  Replay never writes files; the macro library is saved only
//! by an explicit Apply/save action.

use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::Duration;

use gtk::glib;

use rustpad_editor::macros::{
    validate_repetitions, Macro, MacroError, MacroLibrary, MacroRecorder, ReplayGuard,
    ReplayOptions, ReplayOutcome,
};
use rustpad_search::Cancellation;

use crate::ports::{DocumentId, EditorEngine, Language, StatusKind};
use crate::shell::Shell;

use super::PreferencesWiring;

struct ActiveReplay {
    macro_: Macro,
    repetitions: usize,
    completed: usize,
    edits: usize,
    skipped: usize,
    cancellation: Cancellation,
    document: DocumentId,
    dialog_owned: bool,
}

pub(super) struct MacroRuntime {
    recorder: MacroRecorder,
    library: MacroLibrary,
    committed: MacroLibrary,
    path: Option<PathBuf>,
    active: Option<ActiveReplay>,
    last_message: Option<String>,
    last_outcome: Option<Result<ReplayOutcome, MacroError>>,
    load_error: Option<String>,
    last_saved: Option<String>,
    auto_name: u64,
    recording_dialog_owned: bool,
}

fn library_last_saved(library: &MacroLibrary) -> Option<String> {
    library.names().last().copied().map(str::to_owned)
}

impl MacroRuntime {
    pub(super) fn load(path: Option<PathBuf>) -> Self {
        let mut library = MacroLibrary::new();
        let mut load_error = None;
        if let Some(path) = path.as_deref() {
            if path.exists() {
                match MacroLibrary::load_from_path(path) {
                    Ok(loaded) => library = loaded,
                    Err(error) => load_error = Some(error.to_string()),
                }
            }
        }
        let last_saved = library_last_saved(&library);
        Self {
            recorder: MacroRecorder::new(),
            committed: library.clone(),
            library,
            path,
            active: None,
            last_message: None,
            last_outcome: None,
            load_error,
            last_saved,
            auto_name: 1,
            recording_dialog_owned: false,
        }
    }

    pub(super) fn is_recording(&self) -> bool {
        self.recorder.is_recording()
    }

    pub(super) fn last_message(&self) -> Option<&str> {
        self.last_message.as_deref()
    }

    pub(super) fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }
}

/// Dynamic guard backed by the shell so switching tabs or entering read-only
/// mode while a replay is running refuses the next step.
struct LiveReplayGuard<'a> {
    shell: &'a Shell,
    document: DocumentId,
}

impl ReplayGuard for LiveReplayGuard<'_> {
    fn is_read_only(&self) -> bool {
        self.shell
            .tabs()
            .tab(self.document)
            .is_none_or(|tab| tab.is_read_only() || !tab.has_editor_document())
    }

    fn active_document(&self) -> Option<DocumentId> {
        self.shell.current().map(|tab| tab.id())
    }
}

impl PreferencesWiring {
    fn macro_formatter(
        &self,
        language: Option<Language>,
    ) -> Option<&'static dyn rustpad_contracts::Formatter> {
        language
            .filter(|&language| self.formatter_enabled(language))
            .and_then(rustpad_tools::formatter_for)
    }

    /// Sorted names of saved macros in the draft library.
    pub fn macro_names(&self) -> Vec<String> {
        self.macros
            .borrow()
            .library
            .names()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    pub fn macro_entry(&self, name: &str) -> Option<Macro> {
        self.macros.borrow().library.get(name).cloned()
    }

    /// Most recently saved macro name, falling back to the last sorted macro.
    /// A saved choice that was deleted from the draft is ignored until a
    /// Cancel restores the committed library.
    pub fn last_macro_name(&self) -> Option<String> {
        let runtime = self.macros.borrow();
        runtime
            .last_saved
            .as_deref()
            .filter(|name| runtime.library.get(name).is_some())
            .map(str::to_owned)
            .or_else(|| {
                runtime
                    .library
                    .names()
                    .last()
                    .map(|name| (*name).to_owned())
            })
    }

    pub fn macro_status(&self) -> Option<String> {
        let runtime = self.macros.borrow();
        runtime
            .last_message()
            .map(str::to_owned)
            .or_else(|| runtime.load_error().map(str::to_owned))
    }

    pub fn macro_is_recording(&self) -> bool {
        self.macros.borrow().is_recording()
    }

    pub fn macro_is_replaying(&self) -> bool {
        self.macros.borrow().active.is_some()
    }

    /// Last replay result, retained for status inspection.
    pub fn last_macro_outcome(&self) -> Option<Result<ReplayOutcome, MacroError>> {
        self.macros.borrow().last_outcome.clone()
    }

    /// Begin recording supported editor commands.
    pub fn start_macro_recording(&self) -> Result<(), MacroError> {
        self.start_macro_recording_with_owner(false)
    }

    pub(super) fn start_macro_recording_with_owner(
        &self,
        dialog_owned: bool,
    ) -> Result<(), MacroError> {
        let result = {
            let mut runtime = self.macros.borrow_mut();
            let result = runtime.recorder.start();
            if result.is_ok() {
                runtime.recording_dialog_owned = dialog_owned;
                runtime.last_message = Some("Recording macro…".to_owned());
            }
            result
        };
        if let Some(shell) = self.shell() {
            match &result {
                Ok(()) => shell.show_status(StatusKind::Info, "Recording macro"),
                Err(error) => shell.show_status(StatusKind::Error, format!("Macro: {error}")),
            }
        }
        self.notify_dialog();
        result
    }

    /// Record one action if a recording is active.  Unsupported actions (file
    /// writes, external commands, UI-only actions) are ignored.
    pub(super) fn record_macro_action(&self, action: &str) {
        let mut runtime = self.macros.borrow_mut();
        if !runtime.recorder.is_recording() {
            return;
        }
        let _ = runtime.recorder.try_record_action(action);
    }

    /// Stop recording, name and save the macro in the draft library.
    pub fn stop_macro_recording(&self, name: &str) -> Result<Macro, MacroError> {
        let result = {
            let mut runtime = self.macros.borrow_mut();
            let result = runtime.recorder.stop_named(name).and_then(|macro_| {
                runtime.library.save(macro_.clone())?;
                Ok(macro_)
            });
            if let Ok(macro_) = &result {
                runtime.last_saved = Some(macro_.name().to_owned());
                runtime.recording_dialog_owned = false;
            }
            runtime.last_message = Some(match &result {
                Ok(macro_) => format!("Saved macro `{}`", macro_.name()),
                Err(error) => format!("Macro: {error}"),
            });
            result
        };
        if let Some(shell) = self.shell() {
            match &result {
                Ok(macro_) => {
                    shell.show_status(StatusKind::Info, format!("Saved macro `{}`", macro_.name()))
                }
                Err(error) => shell.show_status(StatusKind::Error, format!("Macro: {error}")),
            }
        }
        self.notify_dialog();
        result
    }

    fn next_auto_macro_name(&self) -> String {
        let mut runtime = self.macros.borrow_mut();
        loop {
            let name = format!("macro-{}", runtime.auto_name);
            runtime.auto_name = runtime.auto_name.saturating_add(1);
            if runtime.library.get(&name).is_none() && runtime.committed.get(&name).is_none() {
                return name;
            }
        }
    }

    /// Toggle recording: the first call starts recording; the second stops,
    /// automatically names and saves the macro in the draft library.
    pub fn toggle_macro_recording(&self) -> Result<Option<Macro>, MacroError> {
        if self.macro_is_recording() {
            let name = self.next_auto_macro_name();
            self.stop_macro_recording(&name).map(Some)
        } else {
            self.start_macro_recording().map(|_| None)
        }
    }

    /// Cancel an in-progress recording, discarding partial commands.
    pub fn cancel_macro_recording(&self) {
        let mut runtime = self.macros.borrow_mut();
        if runtime.recorder.is_recording() {
            runtime.recorder.cancel();
            runtime.recording_dialog_owned = false;
            runtime.last_message = Some("Macro recording cancelled".to_owned());
        }
        drop(runtime);
        if let Some(shell) = self.shell() {
            shell.show_status(StatusKind::Info, "Macro recording cancelled");
        }
        self.notify_dialog();
    }

    /// Save a named macro into the draft library.
    pub fn save_macro(
        &self,
        name: &str,
        commands: Vec<rustpad_editor::macros::MacroCommand>,
    ) -> Result<Macro, MacroError> {
        let macro_ = Macro::new(name, commands)?;
        let result = {
            let mut runtime = self.macros.borrow_mut();
            let result = runtime.library.save(macro_.clone()).map(|_| macro_.clone());
            if let Ok(saved) = &result {
                runtime.last_saved = Some(saved.name().to_owned());
            }
            runtime.last_message = Some(match &result {
                Ok(saved) => format!("Saved macro `{}`", saved.name()),
                Err(error) => format!("Macro: {error}"),
            });
            result
        };
        if let Some(shell) = self.shell() {
            match &result {
                Ok(saved) => {
                    shell.show_status(StatusKind::Info, format!("Saved macro `{}`", saved.name()))
                }
                Err(error) => shell.show_status(StatusKind::Error, format!("Macro: {error}")),
            }
        }
        self.notify_dialog();
        result
    }

    /// Remove one macro from the draft library.
    pub fn delete_macro(&self, name: &str) -> bool {
        let removed = {
            let mut runtime = self.macros.borrow_mut();
            let removed = runtime.library.remove(name).is_some();
            if removed {
                runtime.last_message = Some(format!("Removed macro `{name}`"));
            }
            removed
        };
        if removed {
            if let Some(shell) = self.shell() {
                shell.show_status(StatusKind::Info, format!("Removed macro `{name}`"));
            }
            self.notify_dialog();
        }
        removed
    }

    /// Replay a saved macro synchronously on the live document.  Each run is
    /// committed as one undo unit; the guard checks active document/read-only
    /// state and cancellation between runs and steps.
    pub fn replay_macro_now(
        &self,
        name: &str,
        repetitions: usize,
    ) -> Result<ReplayOutcome, MacroError> {
        self.replay_macro_with_cancellation(name, repetitions, Cancellation::default())
    }

    /// Replay with an explicit cancellation token (used by tests and callers
    /// that need to cancel a long repeated replay).
    pub fn replay_macro_with_cancellation(
        &self,
        name: &str,
        repetitions: usize,
        cancellation: Cancellation,
    ) -> Result<ReplayOutcome, MacroError> {
        self.require_idle_replay()?;
        let Some(shell) = self.shell() else {
            return Err(MacroError::Io("the window is closed".to_owned()));
        };
        let Some(tab) = shell.current() else {
            let error = MacroError::ReadOnly;
            self.finish_replay_status(&shell, name, Err(error.clone()));
            return Err(error);
        };
        if !tab.has_editor_document() {
            let error = MacroError::ReadOnly;
            self.finish_replay_status(&shell, name, Err(error.clone()));
            shell.refuse_large_view_command("Macro Replay");
            return Err(error);
        }
        let Some(macro_) = self.macro_entry(name) else {
            let error = MacroError::Apply(format!("macro `{name}` is not saved"));
            self.finish_replay_status(&shell, name, Err(error.clone()));
            return Err(error);
        };
        let document = tab.id();
        let guard = LiveReplayGuard {
            shell: shell.as_ref(),
            document,
        };
        let mut resolve = |language| self.macro_formatter(language);
        let result = macro_.replay(
            tab.engine(),
            &mut resolve,
            &guard,
            &cancellation,
            ReplayOptions::new(repetitions),
        );
        if result.is_ok() {
            shell.tabs().changed();
            shell.schedule_state_after_change();
            shell.focus_editor();
        }
        self.finish_replay_status(&shell, name, result.clone());
        result
    }

    /// Start a repeated replay on the GTK loop.  One run executes per tick so
    /// Cancel remains responsive between runs; each completed run is already
    /// one undo unit.  For a single repetition this runs immediately.
    pub fn start_macro_replay(
        self: &Rc<Self>,
        name: &str,
        repetitions: usize,
    ) -> Result<(), MacroError> {
        self.start_macro_replay_with_owner(name, repetitions, false)
    }

    pub(super) fn start_macro_replay_with_owner(
        self: &Rc<Self>,
        name: &str,
        repetitions: usize,
        dialog_owned: bool,
    ) -> Result<(), MacroError> {
        validate_repetitions(repetitions)?;
        if repetitions == 1 {
            return self.replay_macro_now(name, repetitions).map(|_| ());
        }
        self.require_idle_replay()?;
        let Some(shell) = self.shell() else {
            return Err(MacroError::Io("the window is closed".to_owned()));
        };
        let Some(tab) = shell.current() else {
            return Err(MacroError::ReadOnly);
        };
        if !tab.has_editor_document() {
            shell.refuse_large_view_command("Macro Replay");
            return Err(MacroError::ReadOnly);
        }
        let Some(macro_) = self.macro_entry(name) else {
            let error = MacroError::Apply(format!("macro `{name}` is not saved"));
            self.finish_replay_status(&shell, name, Err(error.clone()));
            return Err(error);
        };
        if tab.is_read_only() {
            let error = MacroError::ReadOnly;
            self.finish_replay_status(&shell, name, Err(error.clone()));
            return Err(error);
        }
        {
            let mut runtime = self.macros.borrow_mut();
            runtime.active = Some(ActiveReplay {
                macro_,
                repetitions,
                completed: 0,
                edits: 0,
                skipped: 0,
                cancellation: Cancellation::default(),
                document: tab.id(),
                dialog_owned,
            });
            runtime.last_message = Some(format!("Replaying macro `{name}`…"));
        }
        if let Some(shell) = self.shell() {
            shell.show_status(
                StatusKind::Info,
                format!("Replaying macro `{name}` ({repetitions} run(s))"),
            );
        }
        self.notify_dialog();
        let weak: Weak<PreferencesWiring> = Rc::downgrade(self);
        let wanted = name.to_owned();
        let _ = glib::timeout_add_local(Duration::from_millis(1), move || {
            let Some(wiring) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let keep_going = wiring.step_active_macro(&wanted);
            if keep_going {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
        Ok(())
    }

    fn step_active_macro(&self, name: &str) -> bool {
        let Some(shell) = self.shell() else {
            return false;
        };
        let Some((macro_, completed, edits, skipped, repetitions, cancellation, document)) = ({
            let runtime = self.macros.borrow();
            runtime.active.as_ref().map(|active| {
                (
                    active.macro_.clone(),
                    active.completed,
                    active.edits,
                    active.skipped,
                    active.repetitions,
                    active.cancellation.clone(),
                    active.document,
                )
            })
        }) else {
            return false;
        };
        let Some(tab) = shell.tabs().tab(document) else {
            self.finish_active_macro_error(
                &shell,
                name,
                MacroError::WrongDocument {
                    expected: document,
                    actual: shell.current().map(|tab| tab.id()).unwrap_or(document),
                },
            );
            return false;
        };
        let guard = LiveReplayGuard {
            shell: shell.as_ref(),
            document,
        };
        let mut resolve = |language| self.macro_formatter(language);
        let outcome = macro_.replay(
            tab.engine(),
            &mut resolve,
            &guard,
            &cancellation,
            ReplayOptions::new(1),
        );
        match outcome {
            Ok(result) => {
                let now_completed = completed + result.runs;
                let now_edits = edits + result.edits;
                let now_skipped = skipped + result.skipped;
                if now_completed >= repetitions {
                    let combined = ReplayOutcome {
                        runs: now_completed,
                        edits: now_edits,
                        skipped: now_skipped,
                        version: tab.engine().version(),
                        text_changed: now_edits > 0,
                    };
                    self.macros.borrow_mut().active = None;
                    shell.tabs().changed();
                    shell.schedule_state_after_change();
                    shell.focus_editor();
                    self.finish_replay_status(&shell, name, Ok(combined));
                    return false;
                }
                {
                    let mut runtime = self.macros.borrow_mut();
                    if let Some(active) = runtime.active.as_mut() {
                        active.completed = now_completed;
                        active.edits = now_edits;
                        active.skipped = now_skipped;
                    }
                }
                shell.tabs().changed();
                shell.schedule_state_after_change();
                true
            }
            Err(error) => {
                let already = completed;
                let error = match error {
                    MacroError::Cancelled { .. } => MacroError::Cancelled {
                        completed_runs: already,
                        repetitions,
                    },
                    other => other,
                };
                self.finish_active_macro_error(&shell, name, error);
                false
            }
        }
    }

    fn finish_active_macro_error(&self, shell: &Shell, name: &str, error: MacroError) {
        self.macros.borrow_mut().active = None;
        self.finish_replay_status(shell, name, Err(error));
        shell.focus_editor();
    }

    fn finish_replay_status(
        &self,
        shell: &Shell,
        name: &str,
        result: Result<ReplayOutcome, MacroError>,
    ) {
        let message = match &result {
            Ok(outcome) => format!(
                "Macro `{name}`: {} run(s), {} edit(s), {} skipped",
                outcome.runs, outcome.edits, outcome.skipped
            ),
            Err(error) => format!("Macro `{name}`: {error}"),
        };
        {
            let mut runtime = self.macros.borrow_mut();
            runtime.last_message = Some(message.clone());
            runtime.last_outcome = Some(result.clone());
        }
        match &result {
            Ok(_) => shell.show_status(StatusKind::Info, message),
            Err(_) => shell.show_status(StatusKind::Error, message),
        }
        self.notify_dialog();
    }

    fn require_idle_replay(&self) -> Result<(), MacroError> {
        if self.macro_is_replaying() {
            return Err(MacroError::Apply(
                "another macro replay is already running".to_owned(),
            ));
        }
        Ok(())
    }

    /// Cancel any active repeated replay.
    pub fn cancel_macro_replay(&self) -> bool {
        let active_cancel = {
            let runtime = self.macros.borrow();
            runtime.active.as_ref().map(|active| {
                active.cancellation.cancel();
                1usize
            })
        };
        active_cancel.unwrap_or(0) > 0
    }

    /// Cancel either an active recording or an active replay.
    pub fn cancel_macro(&self) -> bool {
        let mut cancelled = self.cancel_macro_replay();
        if self.macro_is_recording() {
            self.cancel_macro_recording();
            cancelled = true;
        }
        cancelled
    }

    /// Explicit save of the draft macro library to its profile file.  Invalid
    /// or failed writes leave the last saved file untouched (the shared
    /// storage helper writes atomically).
    pub fn save_macro_library_now(&self) -> Result<(), MacroError> {
        let (path, library) = {
            let runtime = self.macros.borrow();
            (runtime.path.clone(), runtime.library.clone())
        };
        let Some(path) = path else {
            let mut runtime = self.macros.borrow_mut();
            runtime.committed = runtime.library.clone();
            return Ok(());
        };
        write_macro_library(&path, &library)?;
        let mut runtime = self.macros.borrow_mut();
        runtime.committed = library;
        runtime.load_error = None;
        Ok(())
    }

    /// Persist one newly recorded window macro without committing unrelated
    /// draft library edits. The committed library is the base for the atomic
    /// write; the draft keeps its pending edits until Apply or Cancel.
    pub(super) fn save_recorded_macro_now(&self, macro_: &Macro) -> Result<(), MacroError> {
        let (path, mut persisted) = {
            let runtime = self.macros.borrow();
            (runtime.path.clone(), runtime.committed.clone())
        };
        persisted.save(macro_.clone())?;
        if let Some(path) = path {
            write_macro_library(&path, &persisted)?;
        }
        let mut runtime = self.macros.borrow_mut();
        runtime.committed = persisted;
        runtime.load_error = None;
        Ok(())
    }

    /// Commit the draft macro library as part of preferences Apply.
    pub(super) fn commit_macros_on_apply(&self) -> Result<(), MacroError> {
        let dirty = {
            let runtime = self.macros.borrow();
            runtime.library != runtime.committed
        };
        if dirty {
            self.save_macro_library_now()
        } else {
            Ok(())
        }
    }

    /// Revert unapplied macro library edits on Cancel. Only recording or
    /// replay started from the Preferences dialog is cancelled; activity
    /// started from the window's Tools > Macros actions keeps running.
    pub(super) fn cancel_macro_draft(&self) {
        let mut runtime = self.macros.borrow_mut();
        runtime.library = runtime.committed.clone();
        if runtime
            .active
            .as_ref()
            .is_some_and(|active| active.dialog_owned)
        {
            runtime.active = None;
        }
        if runtime.recorder.is_recording() && runtime.recording_dialog_owned {
            runtime.recorder.cancel();
            runtime.recording_dialog_owned = false;
        }
    }
}

fn write_macro_library(path: &std::path::Path, library: &MacroLibrary) -> Result<(), MacroError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            MacroError::Io(format!(
                "cannot create macro directory {}: {error}",
                parent.display()
            ))
        })?;
    }
    library.save_to_path(path)
}
