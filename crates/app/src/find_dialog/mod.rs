//! T040 – Find and Replace dialog with history.
//!
//! * [`model`]: toolkit-independent state, scopes, request building and
//!   result handling through an injectable [`SearchService`].
//! * [`history`]: bounded query and replacement histories.
//! * [`keys`]: keyboard bindings.
//! * [`view`]: the GTK widgets (GTK thread only).
//!
//! The dialog never searches by itself; the shell connects a real service in
//! T049. Until then tests use mock services.

pub mod history;
pub mod keys;
pub mod model;
pub mod view;

pub use history::{History, DEFAULT_HISTORY_LIMIT, MAX_ENTRY_BYTES};
pub use keys::{command_for, Field, Key, KeyCommand, Mods};
pub use model::{
    escape_regex, CommandEffect, FindAction, FindContext, FindDialogModel, FindMemory, FindOutcome,
    FindRequest, ScopeKind, SearchService, Status, StatusKind, MAX_SEED_BYTES,
};
pub use view::FindDialog;

#[cfg(test)]
mod tests {
    use super::*;
    use rustpad_search::{SearchError, SearchQuery, SearchScope};
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    type Answer = Box<dyn Fn(&FindRequest) -> Result<FindOutcome, SearchError>>;

    /// Records every request and answers with a scripted function.
    struct MockService {
        requests: RefCell<Vec<FindRequest>>,
        answer: RefCell<Answer>,
    }

    impl MockService {
        fn new() -> Rc<Self> {
            Rc::new(Self {
                requests: RefCell::default(),
                answer: RefCell::new(Box::new(|_| {
                    Ok(FindOutcome::Found {
                        current: 1,
                        total: 3,
                    })
                })),
            })
        }

        fn answer(
            &self,
            answer: impl Fn(&FindRequest) -> Result<FindOutcome, SearchError> + 'static,
        ) {
            *self.answer.borrow_mut() = Box::new(answer);
        }

        fn service(self: &Rc<Self>) -> SearchService {
            let mock = self.clone();
            Rc::new(move |request: &FindRequest| {
                mock.requests.borrow_mut().push(request.clone());
                (mock.answer.borrow())(request)
            })
        }

        fn last(&self) -> FindRequest {
            self.requests
                .borrow()
                .last()
                .cloned()
                .expect("a request was made")
        }

        fn count(&self) -> usize {
            self.requests.borrow().len()
        }
    }

    fn model_with(mock: &Rc<MockService>) -> FindDialogModel {
        let mut model = FindDialogModel::new(mock.service());
        model.open(&FindContext::default());
        model
    }

    #[test]
    fn t040_requests_carry_query_scope_and_replacement() {
        let mock = MockService::new();
        let mut model = model_with(&mock);
        model.set_query_text("needle");
        model.set_replacement("thread");
        model.execute(KeyCommand::ToggleCase, Field::Query);
        model.execute(KeyCommand::ToggleWord, Field::Query);

        assert_eq!(
            model.submit(FindAction::FindNext),
            Some(FindOutcome::Found {
                current: 1,
                total: 3
            })
        );
        let request = mock.last();
        assert_eq!(request.action, FindAction::FindNext);
        assert_eq!(
            request.query,
            SearchQuery {
                text: "needle".into(),
                case_sensitive: true,
                whole_word: true,
                regex: false,
                multiline: false,
            }
        );
        assert_eq!(request.scope, SearchScope::Document);
        assert_eq!(
            request.replacement, None,
            "find never carries a replacement"
        );
        assert_eq!(model.status().unwrap().text, "Match 1 of 3");

        mock.answer(|_| Ok(FindOutcome::Replaced { count: 2 }));
        model.submit(FindAction::ReplaceAll);
        assert_eq!(mock.last().replacement.as_deref(), Some("thread"));
        assert_eq!(model.status().unwrap().text, "Replaced 2 occurrences");
        assert!(mock.last().id > request.id);

        model.execute(KeyCommand::ToggleCase, Field::Other);
        model.execute(KeyCommand::ToggleWord, Field::Other);
        model.submit(FindAction::FindAll);
        assert!(!mock.last().query.case_sensitive);
        assert!(!mock.last().query.whole_word);
    }

    #[test]
    fn t040_scopes_and_action_availability() {
        let mock = MockService::new();
        let mut model = model_with(&mock);
        assert!(!model.action_available(FindAction::FindNext), "empty query");
        assert!(model.submit(FindAction::FindNext).is_none());
        assert_eq!(model.status().unwrap().kind, StatusKind::Error);
        assert_eq!(mock.count(), 0);

        model.set_query_text("x");
        model.set_scope_kind(ScopeKind::OpenTabs);
        assert!(model.action_available(FindAction::FindAll));
        assert!(model.action_available(FindAction::ReplaceAll));
        assert!(!model.action_available(FindAction::FindNext));
        assert!(!model.action_available(FindAction::Replace));
        assert!(model.submit(FindAction::Replace).is_none());
        assert_eq!(mock.count(), 0);
        model.submit(FindAction::FindAll);
        assert_eq!(mock.last().scope, SearchScope::OpenTabs);

        model.set_scope_kind(ScopeKind::Folder);
        model.set_folder(None);
        assert!(model.submit(FindAction::FindAll).is_none());
        assert_eq!(model.status().unwrap().text, "Choose a folder to search");
        model.set_folder(Some(PathBuf::from("/tmp/project")));
        model.submit(FindAction::FindAll);
        assert_eq!(
            mock.last().scope,
            SearchScope::Folder(PathBuf::from("/tmp/project"))
        );

        // Selection scope falls back to Document without a selection.
        model.set_scope_kind(ScopeKind::Selection);
        assert_eq!(model.scope_kind(), ScopeKind::Document);
        model.submit(FindAction::FindNext);
        assert_eq!(mock.last().scope, SearchScope::Document);
        model.set_selection_available(true);
        model.submit(FindAction::FindNext);
        assert_eq!(mock.last().scope, SearchScope::Selection);
        assert_eq!(model.preferred_scope(), ScopeKind::Selection);

        // Cycling skips Selection when unavailable.
        model.set_selection_available(false);
        model.set_scope_kind(ScopeKind::Folder);
        model.cycle_scope();
        assert_eq!(model.scope_kind(), ScopeKind::Document);
    }

    #[test]
    fn t040_open_seeds_query_or_selection_scope() {
        let mock = MockService::new();
        let mut model = FindDialogModel::new(mock.service());
        model.open(&FindContext {
            selection: Some("a.b".into()),
            folder: Some(PathBuf::from("/work")),
        });
        assert_eq!(model.query_text(), "a.b");
        assert_eq!(model.scope_kind(), ScopeKind::Document);
        assert_eq!(model.folder(), Some(&PathBuf::from("/work")));

        model.set_regex(true);
        model.open(&FindContext {
            selection: Some("a.b(c)".into()),
            folder: Some(PathBuf::from("/other")),
        });
        assert_eq!(model.query_text(), r"a\.b\(c\)");
        assert_eq!(
            model.folder(),
            Some(&PathBuf::from("/work")),
            "folder choice remembered"
        );

        model.open(&FindContext {
            selection: Some("line one\nline two".into()),
            folder: None,
        });
        assert_eq!(
            model.query_text(),
            r"a\.b\(c\)",
            "multi-line selection does not seed"
        );
        assert_eq!(model.scope_kind(), ScopeKind::Selection);

        model.open(&FindContext::default());
        assert_eq!(model.scope_kind(), ScopeKind::Document);
        assert_eq!(model.preferred_scope(), ScopeKind::Selection);
    }

    #[test]
    fn t040_regex_errors_are_reported_and_cleared() {
        let mock = MockService::new();
        let mut model = model_with(&mock);
        mock.answer(|request| {
            if request.query.regex
                && request.query.text.contains('(')
                && !request.query.text.contains(')')
            {
                Err(SearchError::InvalidQuery(
                    "missing closing parenthesis at offset 4".into(),
                ))
            } else if request.replacement.as_deref() == Some("$9") {
                Err(SearchError::InvalidReplacement("unknown group 9".into()))
            } else {
                Ok(FindOutcome::Listed { matches: 1 })
            }
        });
        model.set_regex(true);
        model.set_query_text("abc(");
        assert!(model.submit(FindAction::FindAll).is_none());
        let status = model.status().unwrap();
        assert_eq!(status.kind, StatusKind::Error);
        assert_eq!(
            status.text,
            "Invalid regular expression: missing closing parenthesis at offset 4"
        );
        assert_eq!(
            model.query_error(),
            Some("missing closing parenthesis at offset 4")
        );
        assert!(
            model.query_history().is_empty(),
            "invalid patterns are not remembered"
        );

        // Editing the query clears the error; so does leaving regex mode.
        model.set_query_text("abc(d");
        assert_eq!(model.query_error(), None);
        model.submit(FindAction::FindAll);
        assert!(model.query_error().is_some());
        model.set_regex(false);
        assert_eq!(model.query_error(), None);

        model.set_regex(true);
        model.set_query_text("(a)");
        model.set_replacement("$9");
        model.submit(FindAction::ReplaceAll);
        assert_eq!(model.replacement_error(), Some("unknown group 9"));
        assert_eq!(
            model.status().unwrap().text,
            "Invalid replacement: unknown group 9"
        );
        assert_eq!(model.query_history(), vec!["(a)"]);
        assert!(model.replacement_history().is_empty());

        model.set_replacement("$1");
        assert_eq!(model.replacement_error(), None);
        model.submit(FindAction::ReplaceAll);
        assert_eq!(model.status().unwrap().text, "1 match");
        assert_eq!(model.replacement_history(), vec!["$1"]);

        mock.answer(|_| Err(SearchError::MatchLimit));
        model.submit(FindAction::FindAll);
        assert_eq!(model.status().unwrap().kind, StatusKind::Error);
    }

    #[test]
    fn t040_history_navigation_and_clearing() {
        let mock = MockService::new();
        let mut model = FindDialogModel::with_history_limit(mock.service(), 3);
        model.open(&FindContext::default());
        for query in ["one", "two", "three", "four", "two"] {
            model.set_query_text(query);
            model.submit(FindAction::FindNext);
        }
        assert_eq!(model.query_history(), vec!["two", "four", "three"]);
        model.set_replacement("r1");
        model.submit(FindAction::Replace);
        assert_eq!(model.replacement_history(), vec!["r1"]);

        model.set_query_text("draft");
        assert_eq!(
            model.execute(KeyCommand::HistoryOlder, Field::Query),
            CommandEffect::Handled
        );
        assert_eq!(model.query_text(), "two");
        model.execute(KeyCommand::HistoryOlder, Field::Query);
        model.execute(KeyCommand::HistoryOlder, Field::Query);
        assert_eq!(model.query_text(), "three");
        assert_eq!(
            model.execute(KeyCommand::HistoryOlder, Field::Query),
            CommandEffect::Ignored
        );
        model.execute(KeyCommand::HistoryNewer, Field::Query);
        model.execute(KeyCommand::HistoryNewer, Field::Query);
        model.execute(KeyCommand::HistoryNewer, Field::Query);
        assert_eq!(model.query_text(), "draft");

        model.set_replacement("");
        model.execute(KeyCommand::HistoryOlder, Field::Replacement);
        assert_eq!(model.replacement(), "r1");
        assert_eq!(
            model.query_text(),
            "draft",
            "fields keep separate histories"
        );

        assert_eq!(
            model.execute(KeyCommand::ClearHistory, Field::Other),
            CommandEffect::Handled
        );
        assert!(model.query_history().is_empty());
        assert!(model.replacement_history().is_empty());
        assert!(!model.has_history());
        assert_eq!(model.status().unwrap().text, "History cleared");
        assert_eq!(
            model.query_text(),
            "draft",
            "clearing keeps the current text"
        );
        assert_eq!(
            model.execute(KeyCommand::HistoryOlder, Field::Query),
            CommandEffect::Ignored
        );
        assert!(model.memory().queries.is_empty());
    }

    #[test]
    fn t040_remembered_choices_survive_close_and_restore() {
        let mock = MockService::new();
        let mut model = model_with(&mock);
        model.set_case_sensitive(true);
        model.set_regex(true);
        model.set_multiline(true);
        model.set_scope_kind(ScopeKind::Folder);
        model.set_folder(Some(PathBuf::from("/src")));
        model.set_query_text("fn \\w+");
        model.set_replacement("x");
        model.submit(FindAction::ReplaceAll);
        assert_eq!(
            model.execute(KeyCommand::Close, Field::Query),
            CommandEffect::Close
        );
        assert!(!model.is_open());

        model.open(&FindContext::default());
        assert!(model.case_sensitive() && model.regex() && model.multiline());
        assert!(!model.whole_word());
        assert_eq!(model.scope_kind(), ScopeKind::Folder);
        assert_eq!(model.query_text(), "fn \\w+");

        let memory = model.memory();
        assert_eq!(memory.queries, vec!["fn \\w+"]);
        assert_eq!(memory.replacements, vec!["x"]);

        let mut fresh = FindDialogModel::with_history_limit(mock.service(), 2);
        let mut big = memory.clone();
        big.queries = vec!["a".into(), "b".into(), "c".into()];
        fresh.restore(&big);
        assert_eq!(
            fresh.query_history(),
            vec!["a", "b"],
            "restore keeps the bound"
        );
        assert_eq!(fresh.replacement_history(), vec!["x"]);
        assert_eq!(fresh.preferred_scope(), ScopeKind::Folder);
        assert_eq!(fresh.folder(), Some(&PathBuf::from("/src")));
        assert!(fresh.case_sensitive() && fresh.regex() && fresh.multiline());
        fresh.open(&FindContext::default());
        assert_eq!(
            fresh.execute(KeyCommand::HistoryOlder, Field::Query),
            CommandEffect::Handled
        );
        assert_eq!(fresh.query_text(), "a");
    }

    #[test]
    fn t040_stale_background_results_are_ignored() {
        let mock = MockService::new();
        mock.answer(|_| Ok(FindOutcome::Started));
        let mut model = model_with(&mock);
        model.set_query_text("slow");
        model.set_scope_kind(ScopeKind::OpenTabs);
        model.submit(FindAction::FindAll);
        let first = mock.last().id;
        assert_eq!(model.status().unwrap().text, "Searching…");
        model.submit(FindAction::FindAll);
        let second = mock.last().id;
        assert!(!model.complete(first, Ok(FindOutcome::Listed { matches: 99 })));
        assert_eq!(model.status().unwrap().text, "Searching…");
        assert!(model.complete(second, Err(SearchError::Cancelled)));
        assert_eq!(model.status().unwrap().text, "Search cancelled");
        assert!(model.pending().is_none());

        model.submit(FindAction::FindAll);
        let third = mock.last().id;
        assert_eq!(model.status().unwrap().text, "Searching…");
        model.close();
        assert_eq!(
            model.status().unwrap().text,
            "Search cancelled",
            "closing restores the last settled status"
        );
        assert!(!model.complete(third, Ok(FindOutcome::Listed { matches: 5 })));
    }

    #[test]
    fn t040_keyboard_actions_route_through_the_service() {
        let mock = MockService::new();
        let mut model = model_with(&mock);
        model.set_query_text("k");
        model.set_replacement("v");
        let presses = [
            (Key::Enter, Mods::NONE, Field::Query, FindAction::FindNext),
            (
                Key::Enter,
                Mods::SHIFT,
                Field::Query,
                FindAction::FindPrevious,
            ),
            (Key::Enter, Mods::ALT, Field::Query, FindAction::FindAll),
            (
                Key::Enter,
                Mods::NONE,
                Field::Replacement,
                FindAction::Replace,
            ),
            (
                Key::Enter,
                Mods::CTRL_ALT,
                Field::Query,
                FindAction::ReplaceAll,
            ),
        ];
        for (key, mods, field, action) in presses {
            let command = command_for(key, mods, field).unwrap();
            assert_eq!(model.execute(command, field), CommandEffect::Handled);
            assert_eq!(mock.last().action, action);
        }
        let toggle = command_for(Key::Char('r'), Mods::ALT, Field::Query).unwrap();
        model.execute(toggle, Field::Query);
        assert!(model.regex());
        let scope = command_for(Key::Char('s'), Mods::ALT, Field::Query).unwrap();
        model.execute(scope, Field::Query);
        assert_eq!(model.scope_kind(), ScopeKind::OpenTabs);
    }

    #[test]
    fn t040_escape_regex_quotes_metacharacters() {
        assert_eq!(escape_regex("a+b*c?"), r"a\+b\*c\?");
        assert_eq!(escape_regex(r"[x]{1}|^$\"), r"\[x\]\{1\}\|\^\$\\");
        assert_eq!(escape_regex("İı plain"), "İı plain");
    }

    // ── GTK view with a mock service ────────────────────────

    mod gtk_view {
        use super::*;
        use crate::ports::gtk_thread;
        use gtk::glib;
        use gtk::prelude::*;
        use rustpad_search::{SearchError, SearchScope};
        use std::path::PathBuf;
        use std::rc::Rc;
        use std::time::Duration;

        fn pump() {
            let context = glib::MainContext::default();
            for _ in 0..5 {
                while context.iteration(false) {}
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        #[test]
        fn t040_gtk_dialog_keyboard_switches_errors_and_history() {
            gtk_thread::run(|| {
                let mock = MockService::new();
                mock.answer(|request| {
                    if request.query.regex && request.query.text == "(" {
                        Err(SearchError::InvalidQuery("missing )".into()))
                    } else {
                        Ok(FindOutcome::Found {
                            current: 2,
                            total: 5,
                        })
                    }
                });
                let dialog = FindDialog::new(mock.service());
                let window = gtk::Window::new();
                window.set_child(Some(dialog.widget()));
                window.present();
                pump();
                dialog.open(&FindContext {
                    selection: Some("word".into()),
                    folder: None,
                });
                pump();
                assert!(dialog.widget().is_visible());
                assert_eq!(dialog.query_entry().text().as_str(), "word");
                assert_eq!(dialog.focused_field(), Field::Query);

                // Enter in the query field finds next through the service.
                assert!(dialog.press(Key::Enter, Mods::NONE));
                assert_eq!(mock.last().action, FindAction::FindNext);
                assert_eq!(dialog.status_label().text().as_str(), "Match 2 of 5");

                // Switches via keys and via widgets both reach requests.
                assert!(dialog.press(Key::Char('c'), Mods::ALT));
                assert!(dialog.case_check().is_active());
                dialog.word_check().set_active(true);
                assert!(dialog.model().whole_word());
                dialog
                    .action_button(FindAction::FindPrevious)
                    .emit_clicked();
                let request = mock.last();
                assert_eq!(request.action, FindAction::FindPrevious);
                assert!(request.query.case_sensitive && request.query.whole_word);

                // Regex error marks the entry and the status.
                dialog.regex_check().set_active(true);
                dialog.query_entry().set_text("(");
                dialog.action_button(FindAction::FindAll).emit_clicked();
                assert!(dialog.query_entry().has_css_class("error"));
                assert!(dialog.status_label().has_css_class("error"));
                assert_eq!(
                    dialog.status_label().text().as_str(),
                    "Invalid regular expression: missing )"
                );
                dialog.query_entry().set_text("(x)");
                assert!(!dialog.query_entry().has_css_class("error"));

                // Scope dropdown limits actions.
                dialog
                    .scope_dropdown()
                    .set_selected(ScopeKind::OpenTabs.index() as u32);
                assert!(!dialog.action_button(FindAction::FindNext).is_sensitive());
                assert!(dialog.action_button(FindAction::FindAll).is_sensitive());
                dialog
                    .scope_dropdown()
                    .set_selected(ScopeKind::Folder.index() as u32);
                // Widget visibility (not EntryExt text visibility).
                assert!(gtk::prelude::WidgetExt::is_visible(dialog.folder_entry()));
                dialog.folder_entry().set_text("/tmp/rustpad-find");
                dialog.replace_entry().set_text("with");
                dialog.action_button(FindAction::ReplaceAll).emit_clicked();
                assert_eq!(
                    mock.last().scope,
                    SearchScope::Folder(PathBuf::from("/tmp/rustpad-find"))
                );

                // Replacement field: Up recalls its own history.
                dialog.replace_entry().grab_focus();
                pump();
                assert_eq!(dialog.focused_field(), Field::Replacement);
                dialog.replace_entry().set_text("");
                assert!(dialog.press(Key::Up, Mods::NONE));
                assert_eq!(dialog.replace_entry().text().as_str(), "with");
                assert!(
                    dialog.press(Key::Up, Mods::NONE),
                    "no older entry still consumes Up"
                );
                assert_eq!(dialog.replace_entry().text().as_str(), "with");
                dialog.query_entry().grab_focus();
                pump();
                dialog.query_entry().set_text("typed");
                assert!(dialog.press(Key::Up, Mods::NONE));
                assert_eq!(dialog.query_entry().text().as_str(), "(x)");
                assert!(dialog.press(Key::Down, Mods::NONE));
                assert_eq!(dialog.query_entry().text().as_str(), "typed");

                // Clear history.
                assert!(dialog.clear_history_button().is_sensitive());
                dialog.clear_history_button().emit_clicked();
                assert!(dialog.model().query_history().is_empty());
                assert!(!dialog.clear_history_button().is_sensitive());
                assert_eq!(dialog.status_label().text().as_str(), "History cleared");

                // Escape closes and notifies; choices are remembered.
                let closed = Rc::new(std::cell::Cell::new(false));
                let flag = closed.clone();
                dialog.set_on_close(Rc::new(move || flag.set(true)));
                assert!(dialog.press(Key::Escape, Mods::NONE));
                assert!(closed.get());
                assert!(!dialog.widget().is_visible());
                dialog.open(&FindContext::default());
                assert!(dialog.case_check().is_active());
                assert!(dialog.regex_check().is_active());
                assert_eq!(
                    dialog.scope_dropdown().selected(),
                    ScopeKind::Folder.index() as u32
                );

                // Unbound keys fall through to the entry.
                assert!(!dialog.press(Key::Char('x'), Mods::NONE));
                window.destroy();
            });
        }
    }
}
