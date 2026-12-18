//! Editor interface. Everything above this crate talks to `EditorEngine`, so
//! the selected GtkSourceView engine (`SourceEngine`) can be replaced by the
//! fallback described in docs/engine.md without touching the app.
//!
//! Selections cross this interface as zero-based UTF-8 byte ranges. Adapters
//! convert GTK character offsets internally. Every successful edit is one undo
//! unit in the engine's own history, which is the only undo history.

pub mod display;
pub mod format_actions;
pub mod languages;
pub mod view;

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use rustpad_contracts::{
    byte_to_char, char_to_byte, Command, CommandError, DocumentId, Edit, Formatter, Language,
    Revision, Snapshot, Version,
};
use sourceview5::prelude::*;

/// The editing surface for one document. Implementations are used on the
/// GTK main thread only.
pub trait EditorEngine {
    /// Changes after every content change, including undo and `load`.
    fn version(&self) -> Version;
    fn text(&self) -> String;
    /// Replace the whole content outside the undo history (opening a file).
    fn load(&self, text: &str);
    /// The non-empty selected byte range, if any.
    fn selection(&self) -> Option<Range<usize>>;
    fn select(&self, range: Range<usize>) -> Result<(), CommandError>;
    /// Byte offset of the insertion caret, when the engine tracks one
    /// separately from the selection. Line actions use it to find the
    /// current line when nothing is selected.
    fn caret(&self) -> Option<usize> {
        None
    }
    /// Apply an edit as exactly one undo unit, only if `expected` is current.
    fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError>;
    /// Undo one unit. Returns false when nothing can be undone.
    fn undo(&self) -> bool;
    fn language(&self) -> Option<Language>;
    /// Manual language selection. `None` means plain text. Returns false if
    /// the language is unavailable, leaving the current one unchanged.
    fn set_language(&self, language: Option<Language>) -> bool;
    /// Give keyboard focus back to the text area.
    fn focus(&self);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The text changed as one undo unit.
    Edited(Version),
    /// The command succeeded and produced identical text.
    Unchanged,
    /// Validation succeeded. Text is never modified.
    Valid,
}

/// Run a command on the selection (or the whole document when nothing is
/// selected). Diagnostics are reported in whole-document coordinates. Failed
/// commands and validation never touch the text. Focus returns to the editor.
pub fn run_command(
    engine: &dyn EditorEngine,
    command: Command,
    formatter: &dyn Formatter,
) -> Result<Outcome, CommandError> {
    let result = run_unfocused(engine, command, formatter);
    engine.focus();
    result
}

fn run_unfocused(
    engine: &dyn EditorEngine,
    command: Command,
    formatter: &dyn Formatter,
) -> Result<Outcome, CommandError> {
    let text = engine.text();
    let version = engine.version();
    let selection = engine.selection();
    let start = selection
        .as_ref()
        .filter(|range| !range.is_empty())
        .map_or(0, |range| range.start);
    let snapshot = Snapshot {
        version,
        text: &text,
        selection,
    };
    let result = snapshot
        .run(command, formatter)
        .map_err(|error| match error {
            CommandError::Diagnostic(d) => {
                CommandError::Diagnostic(d.shifted(&text, start).unwrap_or(d))
            }
            other => other,
        })?;
    match result.into_edit(engine.version())? {
        Some(edit) => engine.replace(version, &edit).map(Outcome::Edited),
        None if command == Command::Validate => Ok(Outcome::Valid),
        None => Ok(Outcome::Unchanged),
    }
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

/// After an edit, select the replacement unless it covered the whole text.
fn selection_after(edit: &Edit, old_len: usize) -> Option<Range<usize>> {
    let end = edit.range.start + edit.replacement.len();
    (edit.range != (0..old_len) && end > edit.range.start).then_some(edit.range.start..end)
}

/// The selected engine: one GtkSourceView buffer per document, owning the
/// text and its native undo history.
#[derive(Clone)]
pub struct SourceEngine {
    document: DocumentId,
    revision: Rc<Cell<u64>>,
    buffer: sourceview5::Buffer,
    view: sourceview5::View,
}

impl Default for SourceEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SourceEngine {
    /// Requires an initialised GTK main thread. Highlighting starts enabled.
    pub fn new() -> Self {
        let buffer = sourceview5::Buffer::new(None);
        buffer.set_highlight_syntax(true);
        buffer.set_enable_undo(true);
        let view = sourceview5::View::with_buffer(&buffer);
        view.set_monospace(true);
        view.set_show_line_numbers(true);
        // Match the shared column geometry used for rectangular selections.
        view.set_tab_width(columns::TAB_WIDTH as u32);
        // T029: bracket matching and whitespace markers start off (visual
        // only; never touches text, dirty state or undo history).
        markers::install_defaults(&buffer, &view);
        let revision = Rc::new(Cell::new(0_u64));
        let counter = revision.clone();
        buffer.connect_changed(move |_| counter.set(counter.get() + 1));
        Self {
            document: DocumentId::fresh(),
            revision,
            buffer,
            view,
        }
    }

    pub fn buffer(&self) -> &sourceview5::Buffer {
        &self.buffer
    }

    pub fn view(&self) -> &sourceview5::View {
        &self.view
    }

    fn offset(text: &str, byte: usize) -> Result<i32, CommandError> {
        byte_to_char(text, byte)
            .and_then(|chars| i32::try_from(chars).ok())
            .ok_or(CommandError::InvalidSelection)
    }

    fn byte(text: &str, iter: &gtk::TextIter) -> Option<usize> {
        char_to_byte(text, usize::try_from(iter.offset()).ok()?)
    }
}

impl EditorEngine for SourceEngine {
    fn version(&self) -> Version {
        Version {
            document: self.document,
            revision: Revision(self.revision.get()),
        }
    }

    fn text(&self) -> String {
        self.buffer
            .text(&self.buffer.start_iter(), &self.buffer.end_iter(), true)
            .to_string()
    }

    fn load(&self, text: &str) {
        self.buffer.begin_irreversible_action();
        self.buffer.set_text(text);
        self.buffer.end_irreversible_action();
        self.buffer.set_modified(false);
        self.buffer.place_cursor(&self.buffer.start_iter());
    }

    fn selection(&self) -> Option<Range<usize>> {
        let (start, end) = self.buffer.selection_bounds()?;
        let text = self.text();
        let range = Self::byte(&text, &start)?..Self::byte(&text, &end)?;
        (!range.is_empty()).then_some(range)
    }

    fn select(&self, range: Range<usize>) -> Result<(), CommandError> {
        let text = self.text();
        text.get(range.clone())
            .ok_or(CommandError::InvalidSelection)?;
        let start = self
            .buffer
            .iter_at_offset(Self::offset(&text, range.start)?);
        let end = self.buffer.iter_at_offset(Self::offset(&text, range.end)?);
        self.buffer.select_range(&start, &end);
        Ok(())
    }

    fn caret(&self) -> Option<usize> {
        let text = self.text();
        let insert = self.buffer.iter_at_mark(&self.buffer.get_insert());
        Self::byte(&text, &insert)
    }

    fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError> {
        check_version(self.version(), expected)?;
        let text = self.text();
        text.get(edit.range.clone())
            .ok_or(CommandError::InvalidSelection)?;
        let first = Self::offset(&text, edit.range.start)?;
        let last = Self::offset(&text, edit.range.end)?;
        let inserted = i32::try_from(edit.replacement.chars().count())
            .map_err(|_| CommandError::InvalidSelection)?;
        let select_replacement = selection_after(edit, text.len()).is_some();
        self.buffer.begin_user_action();
        if select_replacement && first != last {
            // Keep a nonempty selection through the transaction. Releasing
            // PRIMARY during deletion can clear a newly made X11 selection.
            let mut inserted_end = self.buffer.iter_at_offset(last);
            self.buffer.insert(&mut inserted_end, &edit.replacement);
            let mut inserted_start = self.buffer.iter_at_offset(last);
            self.buffer.select_range(&inserted_start, &inserted_end);
            let mut original_start = self.buffer.iter_at_offset(first);
            self.buffer.delete(&mut original_start, &mut inserted_start);
        } else {
            let mut start = self.buffer.iter_at_offset(first);
            let mut end = self.buffer.iter_at_offset(last);
            self.buffer.delete(&mut start, &mut end);
            if !edit.replacement.is_empty() {
                self.buffer.insert(&mut start, &edit.replacement);
            }
        }
        self.buffer.end_user_action();
        let begin = self.buffer.iter_at_offset(first);
        if select_replacement && first == last {
            self.buffer
                .select_range(&begin, &self.buffer.iter_at_offset(first + inserted));
        } else if !select_replacement {
            self.buffer.place_cursor(&begin);
        }
        Ok(self.version())
    }

    fn undo(&self) -> bool {
        if !self.buffer.can_undo() {
            return false;
        }
        self.buffer.undo();
        true
    }

    fn language(&self) -> Option<Language> {
        self.buffer
            .language()
            .and_then(|language| Language::from_source_id(&language.id()))
    }

    fn set_language(&self, language: Option<Language>) -> bool {
        let Some(language) = language else {
            self.buffer.set_language(None);
            return true;
        };
        match sourceview5::LanguageManager::default().language(language.source_id()) {
            Some(source) => {
                self.buffer.set_language(Some(&source));
                true
            }
            None => false,
        }
    }

    fn focus(&self) {
        let _ = self.view.grab_focus();
    }
}

/// Headless engine with the same contract, for tests of crates that sit above
/// the editor interface. The application binary never uses it.
#[derive(Debug)]
pub struct MemoryEngine {
    document: DocumentId,
    state: RefCell<MemoryState>,
}

#[derive(Debug, Default)]
struct MemoryState {
    revision: u64,
    text: String,
    selection: Option<Range<usize>>,
    language: Option<Language>,
    undo: Vec<String>,
    focus_requests: usize,
}

impl Default for MemoryEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryEngine {
    pub fn new() -> Self {
        Self {
            document: DocumentId::fresh(),
            state: RefCell::default(),
        }
    }

    pub fn focus_requests(&self) -> usize {
        self.state.borrow().focus_requests
    }

    pub fn undo_depth(&self) -> usize {
        self.state.borrow().undo.len()
    }
}

impl EditorEngine for MemoryEngine {
    fn version(&self) -> Version {
        Version {
            document: self.document,
            revision: Revision(self.state.borrow().revision),
        }
    }

    fn text(&self) -> String {
        self.state.borrow().text.clone()
    }

    fn load(&self, text: &str) {
        let mut state = self.state.borrow_mut();
        state.text = text.to_owned();
        state.undo.clear();
        state.selection = None;
        state.revision += 1;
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
        state.selection = (!range.is_empty()).then_some(range);
        Ok(())
    }

    fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError> {
        check_version(self.version(), expected)?;
        let mut state = self.state.borrow_mut();
        state
            .text
            .get(edit.range.clone())
            .ok_or(CommandError::InvalidSelection)?;
        let previous = state.text.clone();
        state.selection = selection_after(edit, previous.len());
        state
            .text
            .replace_range(edit.range.clone(), &edit.replacement);
        state.undo.push(previous);
        state.revision += 1;
        drop(state);
        Ok(self.version())
    }

    fn undo(&self) -> bool {
        let mut state = self.state.borrow_mut();
        let Some(previous) = state.undo.pop() else {
            return false;
        };
        state.text = previous;
        state.selection = None;
        state.revision += 1;
        true
    }

    fn language(&self) -> Option<Language> {
        self.state.borrow().language
    }

    fn set_language(&self, language: Option<Language>) -> bool {
        self.state.borrow_mut().language = language;
        true
    }

    fn focus(&self) {
        self.state.borrow_mut().focus_requests += 1;
    }
}

/// Runs GTK work on one dedicated, initialised GTK thread per process, so
/// tests in the same binary share it regardless of the libtest thread count.
pub mod gtk_thread {
    use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
    use std::sync::mpsc::{channel, sync_channel, Sender};
    use std::sync::{Mutex, OnceLock};

    type Job = Box<dyn FnOnce() + Send>;

    static JOBS: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();

    /// Panics (failing the test) if no display is available.
    pub fn run<R: Send + 'static>(work: impl FnOnce() -> R + Send + 'static) -> R {
        let jobs = JOBS.get_or_init(|| {
            let (sender, receiver) = channel::<Job>();
            std::thread::Builder::new()
                .name("gtk-main".into())
                .spawn(move || {
                    gtk::init().expect("GTK needs a display; run tests under xvfb-run");
                    for job in receiver {
                        job();
                    }
                })
                .expect("spawn GTK thread");
            Mutex::new(sender)
        });
        let (reply, result) = sync_channel(1);
        jobs.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .send(Box::new(move || {
                let _ = reply.send(catch_unwind(AssertUnwindSafe(work)));
            }))
            .expect("GTK thread stopped");
        match result.recv().expect("GTK thread failed to start") {
            Ok(value) => value,
            Err(panic) => resume_unwind(panic),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shared contract every engine must satisfy.
    fn exercise(engine: &dyn EditorEngine) {
        let json = rustpad_tools::formatter_for(Language::Json).unwrap();
        assert!(engine.set_language(Some(Language::Json)));
        assert_eq!(engine.language(), Some(Language::Json));
        let input = "önce\n  {\"İ😀\": 1,}\nsonra [1, 2]";
        engine.load(input);
        let loaded = engine.version();
        assert_eq!(engine.text(), input);

        // Invalid selected fragment: document coordinates, nothing changes.
        engine.select(8..22).unwrap();
        assert_eq!(engine.selection(), Some(8..22));
        match run_command(engine, Command::PrettyPrint, json) {
            Err(CommandError::Diagnostic(d)) => assert_eq!((d.line, d.column), (2, 12)),
            other => panic!("expected a diagnostic, got {other:?}"),
        }
        assert_eq!(engine.text(), input);
        assert_eq!(engine.version(), loaded);
        assert_eq!(engine.selection(), Some(8..22));
        // Byte 11 is inside "İ".
        assert_eq!(engine.select(11..12), Err(CommandError::InvalidSelection));
        assert_eq!(engine.selection(), Some(8..22));

        // Valid selection: surrounding text kept, one undo unit.
        let start = input.find('[').unwrap();
        engine.select(start..input.len()).unwrap();
        let outcome = run_command(engine, Command::PrettyPrint, json).unwrap();
        let edited = match outcome {
            Outcome::Edited(version) => version,
            other => panic!("expected an edit, got {other:?}"),
        };
        assert!(edited.revision > loaded.revision);
        assert_eq!(edited, engine.version());
        let expected = format!("{}[\n  1,\n  2\n]", &input[..start]);
        assert_eq!(engine.text(), expected);
        assert_eq!(engine.selection(), Some(start..expected.len()));
        assert_eq!(
            run_command(engine, Command::Validate, json),
            Ok(Outcome::Valid)
        );
        assert_eq!(engine.version(), edited);
        assert_eq!(
            engine.replace(
                loaded,
                &Edit {
                    range: 0..0,
                    replacement: "x".into(),
                }
            ),
            Err(CommandError::StaleRevision)
        );
        assert_eq!(engine.text(), expected);
        assert!(engine.undo());
        assert_eq!(engine.text(), input);
        assert!(!engine.undo());
        assert!(engine.set_language(None));
        assert_eq!(engine.language(), None);
    }

    #[test]
    fn t007_memory_double_satisfies_engine_contract() {
        let engine = MemoryEngine::new();
        exercise(&engine);
        // One focus request per command, including the failed one.
        assert_eq!(engine.focus_requests(), 3);
        assert_eq!(engine.undo_depth(), 0);
    }

    #[test]
    fn t007_sourceview_adapter_satisfies_engine_contract() {
        gtk_thread::run(|| {
            let engine = SourceEngine::new();
            exercise(&engine);
            let other = SourceEngine::new();
            assert_ne!(engine.version().document, other.version().document);
            assert!(engine.set_language(Some(Language::Rust)));
            assert_eq!(engine.language(), Some(Language::Rust));
        });
    }

    #[test]
    fn t007_selection_after_edit() {
        let edit = Edit {
            range: 2..4,
            replacement: "şş".into(),
        };
        assert_eq!(selection_after(&edit, 6), Some(2..6));
        assert_eq!(selection_after(&edit, 4), Some(2..6));
        let whole = Edit {
            range: 0..6,
            replacement: "x".into(),
        };
        assert_eq!(selection_after(&whole, 6), None);
    }
}

pub mod bookmarks;
pub mod budgets;
pub mod columns;
pub mod folding;
pub mod follow;
pub mod indent;
pub mod large_view;
pub mod lines;
pub mod macros;
pub mod markers;
pub mod multicaret;
pub mod search_marks;
pub mod split;
