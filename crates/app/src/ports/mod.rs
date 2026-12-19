//! Typed ports between the application shell and the leaf crates.
//!
//! The shell (`shell`, `tabs`, `documents`, `launch`, `wiring`) only uses the
//! items re-exported or defined here, so each of those modules can be
//! implemented independently. Editing goes through `EditorEngine`; the GTK
//! engine is `SourceEngine` and the fallback engine would slot in behind the
//! same trait (see docs/engine.md).

use std::cell::RefCell;

use gtk::prelude::*;

pub use rustpad_contracts::{
    Command, CommandDescriptor, CommandError, Diagnostic, DocumentId, Language,
};
pub use rustpad_editor::{gtk_thread, run_command, EditorEngine, Outcome, SourceEngine};
pub use rustpad_storage::{FileFormat, FileStore, LoadedText, StorageError};

/// Application title. The window title must contain it.
pub const APP_NAME: &str = "RustPad";
pub const APP_ID: &str = "io.github.rustpad.RustPad";

/// Shell-level actions registered as `win.<name>`. Ctrl+A, Ctrl+C, Ctrl+V and
/// Ctrl+Z stay with the native GtkTextView bindings and are not registered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionDescriptor {
    pub action: &'static str,
    pub label: &'static str,
    pub accelerator: &'static str,
}

pub const SHELL_ACTIONS: [ActionDescriptor; 4] = [
    ActionDescriptor {
        action: "new-tab",
        label: "New",
        accelerator: "<Control>n",
    },
    ActionDescriptor {
        action: "open",
        label: "Open",
        accelerator: "<Control>o",
    },
    ActionDescriptor {
        action: "save",
        label: "Save",
        accelerator: "<Control>s",
    },
    ActionDescriptor {
        action: "save-as",
        label: "Save As",
        accelerator: "<Control><Shift>s",
    },
];

/// Editing action descriptors registered by the shell.
/// These are the T034 developer editing actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditingActionDescriptor {
    pub action: &'static str,
    pub label: &'static str,
    pub accelerator: &'static str,
}

pub const EDITING_ACTIONS: [EditingActionDescriptor; 15] = [
    EditingActionDescriptor {
        action: "indent",
        label: "Indent",
        accelerator: "<Control>bracketright",
    },
    EditingActionDescriptor {
        action: "outdent",
        label: "Outdent",
        accelerator: "<Control>bracketleft",
    },
    EditingActionDescriptor {
        action: "toggle-comment",
        label: "Toggle Comment",
        accelerator: "<Control>slash",
    },
    EditingActionDescriptor {
        action: "duplicate-line",
        label: "Duplicate Line",
        accelerator: "<Control><Shift>d",
    },
    EditingActionDescriptor {
        action: "move-line-up",
        label: "Move Line Up",
        accelerator: "<Control><Shift>up",
    },
    EditingActionDescriptor {
        action: "move-line-down",
        label: "Move Line Down",
        accelerator: "<Control><Shift>down",
    },
    EditingActionDescriptor {
        action: "fold-toggle",
        label: "Toggle Fold",
        accelerator: "<Control>period",
    },
    EditingActionDescriptor {
        action: "fold-all",
        label: "Fold All",
        accelerator: "",
    },
    EditingActionDescriptor {
        action: "unfold-all",
        label: "Unfold All",
        accelerator: "",
    },
    EditingActionDescriptor {
        action: "toggle-bracket-matching",
        label: "Toggle Bracket Matching",
        accelerator: "<Control><Alt>b",
    },
    EditingActionDescriptor {
        action: "toggle-whitespace",
        label: "Toggle Whitespace",
        accelerator: "<Control><Alt>w",
    },
    EditingActionDescriptor {
        action: "toggle-bookmark",
        label: "Toggle Bookmark",
        accelerator: "<Control>f2",
    },
    EditingActionDescriptor {
        action: "next-bookmark",
        label: "Next Bookmark",
        accelerator: "<Control>f3",
    },
    EditingActionDescriptor {
        action: "previous-bookmark",
        label: "Previous Bookmark",
        accelerator: "<Control><Shift>f3",
    },
    EditingActionDescriptor {
        action: "smart-newline",
        label: "Smart Newline",
        accelerator: "Return",
    },
];

/// Editing actions whose key belongs to the native text view (Return must
/// keep typing newlines, IME commits and undo grouping), so the shell never
/// registers a shortcut for them.
pub const NATIVE_EDITING_ACTIONS: [&str; 1] = ["smart-newline"];

/// Every shell-registered `(action, accelerator)` pair, shell actions first.
pub fn accelerators() -> Vec<(&'static str, &'static str)> {
    SHELL_ACTIONS
        .iter()
        .map(|a| (a.action, a.accelerator))
        .chain(
            Command::ALL
                .map(Command::descriptor)
                .into_iter()
                .map(|d| (d.action, d.accelerator)),
        )
        .chain(
            EDITING_ACTIONS
                .iter()
                .filter(|d| {
                    !d.accelerator.is_empty() && !NATIVE_EDITING_ACTIONS.contains(&d.action)
                })
                .map(|d| (d.action, d.accelerator)),
        )
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKind {
    Info,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusMessage {
    pub kind: StatusKind,
    pub text: String,
}

/// Non-modal feedback. Showing a status never takes focus from the editor.
pub trait StatusSink {
    fn show(&self, message: StatusMessage);
}

impl StatusSink for gtk::Label {
    fn show(&self, message: StatusMessage) {
        self.set_text(&message.text);
        // Long partial-save reports can be wider than the status bar.
        self.set_tooltip_text(Some(&message.text));
        if message.kind == StatusKind::Error {
            self.add_css_class("error");
        } else {
            self.remove_css_class("error");
        }
    }
}

/// Records messages for tests of shell modules.
#[derive(Debug, Default)]
pub struct RecordingStatus(RefCell<Vec<StatusMessage>>);

impl RecordingStatus {
    pub fn messages(&self) -> Vec<StatusMessage> {
        self.0.borrow().clone()
    }

    pub fn last(&self) -> Option<StatusMessage> {
        self.0.borrow().last().cloned()
    }
}

impl StatusSink for RecordingStatus {
    fn show(&self, message: StatusMessage) {
        self.0.borrow_mut().push(message);
    }
}

/// A plain tab can format a recognized fragment without changing highlighting.
pub(crate) fn execute_in_tab(
    engine: &dyn EditorEngine,
    command: Command,
    status: &dyn StatusSink,
    formatter_enabled: impl FnOnce(Language) -> bool,
) {
    use rustpad_contracts::Snapshot;
    use rustpad_tools::format_router::{route_with, RouteOutcome, RouteRequest};

    let text = engine.text();
    let version = engine.version();
    let snapshot = Snapshot {
        text: &text,
        version,
        selection: engine.selection(),
    };
    // Route named and untitled tabs through the same range and newline handling.
    // The tab language is only a fallback hint: recognition of the selected or
    // whole-document text must win, and a language without tools (Rust, plain
    // text) must not reject recognized JSON/XML text.
    let request = RouteRequest::new(snapshot, command).with_hint(engine.language());
    let result = route_with(&request, formatter_enabled).and_then(|outcome| {
        let message = if let RouteOutcome::Applied { route, .. } = &outcome {
            let language = route.language;
            let change = match outcome.into_edit(engine.version())? {
                Some(edit) => Outcome::Edited(engine.replace(version, &edit)?),
                None if command == Command::Validate => Outcome::Valid,
                None => Outcome::Unchanged,
            };
            status_for(command, Some(language), &Ok(change))
        } else {
            StatusMessage {
                kind: StatusKind::Error,
                text: outcome.status_message(),
            }
        };
        Ok(message)
    });
    status.show(result.unwrap_or_else(|error| StatusMessage {
        kind: StatusKind::Error,
        text: error.to_string(),
    }));
    engine.focus();
}

/// Run a formatting command with the formatter for the engine's manually
/// selected language, report the result as a status and refocus the editor.
pub fn execute(
    engine: &dyn EditorEngine,
    command: Command,
    status: &dyn StatusSink,
) -> Result<Outcome, CommandError> {
    let language = engine.language();
    let result = match language.and_then(rustpad_tools::formatter_for) {
        Some(formatter) => run_command(engine, command, formatter),
        None => {
            engine.focus();
            Err(CommandError::UnsupportedLanguage)
        }
    };
    status.show(status_for(command, language, &result));
    result
}

pub fn status_for(
    command: Command,
    language: Option<Language>,
    result: &Result<Outcome, CommandError>,
) -> StatusMessage {
    let name = language.map_or("text", Language::label);
    let done = match command {
        Command::PrettyPrint => "formatted",
        Command::Minify => "minified",
        Command::Validate => "validated",
    };
    let (kind, text) = match result {
        Ok(Outcome::Valid) => (StatusKind::Info, format!("Valid {name}")),
        Ok(Outcome::Edited(_)) => (StatusKind::Info, format!("{name} {done}")),
        Ok(Outcome::Unchanged) => (StatusKind::Info, format!("{name} already {done}")),
        Err(CommandError::Diagnostic(d)) => (StatusKind::Error, format!("Invalid {name}: {d}")),
        Err(error) => (
            StatusKind::Error,
            format!("{}: {error}", command.descriptor().label),
        ),
    };
    StatusMessage { kind, text }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpad_editor::MemoryEngine;

    #[test]
    fn t007_execute_routes_selected_language_and_reports_status() {
        let engine = MemoryEngine::new();
        let status = RecordingStatus::default();
        engine.load("{\"a\":1}");
        let before = engine.version();
        assert_eq!(
            execute(&engine, Command::PrettyPrint, &status),
            Err(CommandError::UnsupportedLanguage)
        );
        assert_eq!(engine.version(), before);
        assert_eq!(status.last().unwrap().kind, StatusKind::Error);

        assert!(engine.set_language(Some(Language::Xml)));
        engine.load("<root><a/><b>Türkçe</b></root>");
        assert!(matches!(
            execute(&engine, Command::PrettyPrint, &status),
            Ok(Outcome::Edited(_))
        ));
        assert_eq!(
            engine.text().trim_end(),
            "<root>\n  <a/>\n  <b>Türkçe</b>\n</root>"
        );
        assert_eq!(status.last().unwrap().text, "XML formatted");
        assert_eq!(
            execute(&engine, Command::Validate, &status),
            Ok(Outcome::Valid)
        );
        assert_eq!(status.last().unwrap().text, "Valid XML");

        assert!(engine.set_language(Some(Language::Json)));
        let invalid = "{\n  \"name\": \"RustPad\",\n  \"version\": \"0.1.0\",\n  \"features\": [\"highlighting\", \"formatting\", \"validation\"],\n  \"settings\": {\n    \"tab_size\": 4,\n    \"wrap_width\": 120,\n  },\n}";
        engine.load(invalid);
        let loaded = engine.version();
        assert!(execute(&engine, Command::Validate, &status).is_err());
        let message = status.last().unwrap();
        assert_eq!(message.kind, StatusKind::Error);
        assert!(message.text.contains("line 8, column 3"), "{message:?}");
        assert_eq!(engine.text(), invalid);
        assert_eq!(engine.version(), loaded);

        engine.load("[]");
        assert_eq!(
            execute(&engine, Command::Minify, &status),
            Ok(Outcome::Unchanged)
        );
        assert_eq!(status.last().unwrap().text, "JSON already minified");
        // Five commands: one status and one refocus each, even on failure.
        assert_eq!(status.messages().len(), 5);
        assert_eq!(engine.focus_requests(), 5);
    }

    #[test]
    fn t036_execute_in_tab_treats_language_as_hint_for_selection() {
        let engine = MemoryEngine::new();
        let status = RecordingStatus::default();
        let original = "prefix {\"a\":1} suffix";
        engine.load(original);
        assert!(engine.set_language(Some(Language::Rust)));
        let start = original.find('{').unwrap();
        let end = original.find('}').unwrap() + 1;
        engine.select(start..end).unwrap();

        execute_in_tab(&engine, Command::PrettyPrint, &status, |_| true);
        assert_eq!(engine.text(), "prefix {\n  \"a\": 1\n} suffix");
        let message = status.last().unwrap();
        assert_eq!(message.kind, StatusKind::Info);
        assert!(message.text.contains("JSON"), "{message:?}");
        assert!(engine.undo());
        assert_eq!(engine.text(), original);

        // A tool-less tab language is ignored as a hint for unrecognized text,
        // yielding an unsupported error instead of a format override rejection.
        engine.load("not json or xml");
        assert!(engine.set_language(Some(Language::Rust)));
        let before = engine.version();
        execute_in_tab(&engine, Command::Validate, &status, |_| true);
        assert_eq!(engine.version(), before);
        assert_eq!(status.last().unwrap().kind, StatusKind::Error);
    }

    #[test]
    fn t007_shortcuts_are_unique_and_include_required_keys() {
        let all = accelerators();
        for (i, (action, accel)) in all.iter().enumerate() {
            for (other_action, other_accel) in &all[i + 1..] {
                assert_ne!(action, other_action);
                assert_ne!(accel, other_accel);
            }
        }
        for required in [
            "<Control>n",
            "<Control>s",
            "<Control><Alt>f",
            "<Control><Alt>m",
            "<Control><Alt>v",
            "<Control>bracketright",
            "<Control>bracketleft",
            "<Control>slash",
            "<Control><Shift>d",
            "<Control><Shift>up",
            "<Control><Shift>down",
            "<Control>period",
            "<Control><Alt>b",
            "<Control><Alt>w",
            "<Control>f2",
            "<Control>f3",
        ] {
            assert!(all.iter().any(|(_, a)| *a == required), "{required}");
        }
        assert!(!all
            .iter()
            .any(|(_, a)| *a == "<Control>z" || *a == "<Control>a"));
        // Return stays a native text key; smart newline is not a shortcut.
        assert!(!all
            .iter()
            .any(|(a, k)| *a == "smart-newline" || *k == "Return"));
    }
}
