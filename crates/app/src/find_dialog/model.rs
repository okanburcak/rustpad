//! GTK-independent state of the Find and Replace dialog.
//!
//! The model owns the query text, replacement text, option switches, scope,
//! bounded histories and status line. Every search goes through an injectable
//! [`SearchService`] callback that receives a [`FindRequest`] carrying a
//! [`SearchQuery`] and a [`SearchScope`]. The real service is connected in
//! T049; tests use a mock.
//!
//! Requests carry an increasing id. A service may answer synchronously or
//! return [`FindOutcome::Started`] and later report through
//! [`FindDialogModel::complete`]. Only the newest request may update the
//! dialog, so a superseded or cancelled search never overwrites newer state.
//!
//! Scope rules:
//! * Find Next / Find Previous / Replace work on the current selection or the
//!   current document; Find All and Replace All work on every scope.
//! * Selection scope is only effective while the editor has a non-empty
//!   selection; otherwise the remembered choice falls back to Document
//!   without being forgotten.
//! * Opening with a multi-line selection switches to Selection scope; a
//!   single-line selection (up to [`MAX_SEED_BYTES`]) seeds the query instead,
//!   regex-escaped when regex mode is on.
//! * Folder scope needs a folder path.

use std::path::PathBuf;
use std::rc::Rc;

use rustpad_search::{SearchError, SearchQuery, SearchScope};

use super::history::{History, DEFAULT_HISTORY_LIMIT};
use super::keys::{Field, KeyCommand};

/// Longest selection used to seed the query.
pub const MAX_SEED_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FindAction {
    FindNext,
    FindPrevious,
    FindAll,
    Replace,
    ReplaceAll,
}

impl FindAction {
    pub const ALL: [FindAction; 5] = [
        FindAction::FindNext,
        FindAction::FindPrevious,
        FindAction::FindAll,
        FindAction::Replace,
        FindAction::ReplaceAll,
    ];

    pub fn label(self) -> &'static str {
        match self {
            FindAction::FindNext => "Find Next",
            FindAction::FindPrevious => "Find Previous",
            FindAction::FindAll => "Find All",
            FindAction::Replace => "Replace",
            FindAction::ReplaceAll => "Replace All",
        }
    }

    pub fn replaces(self) -> bool {
        matches!(self, FindAction::Replace | FindAction::ReplaceAll)
    }

    /// Whether the action can run on `scope`.
    pub fn supports(self, scope: ScopeKind) -> bool {
        match scope {
            ScopeKind::Selection | ScopeKind::Document => true,
            ScopeKind::OpenTabs | ScopeKind::Folder => {
                matches!(self, FindAction::FindAll | FindAction::ReplaceAll)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ScopeKind {
    Selection,
    #[default]
    Document,
    OpenTabs,
    Folder,
}

impl ScopeKind {
    pub const ALL: [ScopeKind; 4] = [
        ScopeKind::Selection,
        ScopeKind::Document,
        ScopeKind::OpenTabs,
        ScopeKind::Folder,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ScopeKind::Selection => "Selection",
            ScopeKind::Document => "Document",
            ScopeKind::OpenTabs => "Open Tabs",
            ScopeKind::Folder => "Folder",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|kind| *kind == self).unwrap_or(1)
    }

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn of(scope: &SearchScope) -> Self {
        match scope {
            SearchScope::Selection => ScopeKind::Selection,
            SearchScope::Document => ScopeKind::Document,
            SearchScope::OpenTabs => ScopeKind::OpenTabs,
            SearchScope::Folder(_) => ScopeKind::Folder,
        }
    }
}

/// One request handed to the search service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindRequest {
    pub id: u64,
    pub action: FindAction,
    pub query: SearchQuery,
    pub scope: SearchScope,
    /// Present only for Replace and Replace All.
    pub replacement: Option<String>,
}

/// What the search service reports back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FindOutcome {
    /// A match was selected; `current` is 1-based.
    Found {
        current: usize,
        total: usize,
    },
    NotFound,
    /// Find All sent `matches` hits to the results panel.
    Listed {
        matches: usize,
    },
    Replaced {
        count: usize,
    },
    /// The work continues in the background; finish with
    /// [`FindDialogModel::complete`].
    Started,
}

pub type SearchService = Rc<dyn Fn(&FindRequest) -> Result<FindOutcome, SearchError>>;

/// Editor state captured when the dialog opens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FindContext {
    /// Text of the current selection, if any.
    pub selection: Option<String>,
    /// Folder suggested for folder scope (for example the document folder).
    pub folder: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKind {
    Info,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub kind: StatusKind,
    pub text: String,
}

impl Status {
    fn info(text: impl Into<String>) -> Self {
        Self {
            kind: StatusKind::Info,
            text: text.into(),
        }
    }

    fn error(text: impl Into<String>) -> Self {
        Self {
            kind: StatusKind::Error,
            text: text.into(),
        }
    }
}

/// Choices and histories the shell may persist between dialogs or sessions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FindMemory {
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub multiline: bool,
    pub scope: ScopeKind,
    pub folder: Option<PathBuf>,
    /// Most recent first.
    pub queries: Vec<String>,
    /// Most recent first.
    pub replacements: Vec<String>,
}

/// Result of a key command routed to the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandEffect {
    Handled,
    Close,
    /// The command did nothing (for example no older history entry); the key
    /// is still consumed so the text field does not move its cursor.
    Ignored,
}

pub struct FindDialogModel {
    service: SearchService,
    query_text: String,
    replacement: String,
    case_sensitive: bool,
    whole_word: bool,
    regex: bool,
    multiline: bool,
    preferred_scope: ScopeKind,
    folder: Option<PathBuf>,
    selection_available: bool,
    query_history: History,
    replacement_history: History,
    status: Option<Status>,
    /// Last completed status, restored when a pending request is dismissed.
    settled_status: Option<Status>,
    query_error: Option<String>,
    replacement_error: Option<String>,
    next_id: u64,
    pending: Option<FindRequest>,
    open: bool,
}

impl FindDialogModel {
    pub fn new(service: SearchService) -> Self {
        Self::with_history_limit(service, DEFAULT_HISTORY_LIMIT)
    }

    pub fn with_history_limit(service: SearchService, limit: usize) -> Self {
        Self {
            service,
            query_text: String::new(),
            replacement: String::new(),
            case_sensitive: false,
            whole_word: false,
            regex: false,
            multiline: false,
            preferred_scope: ScopeKind::Document,
            folder: None,
            selection_available: false,
            query_history: History::new(limit),
            replacement_history: History::new(limit),
            status: None,
            settled_status: None,
            query_error: None,
            replacement_error: None,
            next_id: 1,
            pending: None,
            open: false,
        }
    }

    pub fn service(&self) -> SearchService {
        self.service.clone()
    }

    pub fn set_service(&mut self, service: SearchService) {
        self.service = service;
    }

    // ── open / close ─────────────────────────────────────────

    /// Show the dialog for the editor state in `context`. Options, scope,
    /// folder and histories are remembered from earlier use.
    pub fn open(&mut self, context: &FindContext) {
        self.open = true;
        self.status = None;
        self.settled_status = None;
        self.query_error = None;
        self.replacement_error = None;
        self.query_history.reset_navigation();
        self.replacement_history.reset_navigation();
        let selection = context.selection.as_deref().filter(|text| !text.is_empty());
        self.selection_available = selection.is_some();
        if let Some(text) = selection {
            if text.contains('\n') {
                self.preferred_scope = ScopeKind::Selection;
            } else if text.len() <= MAX_SEED_BYTES {
                self.query_text = if self.regex {
                    escape_regex(text)
                } else {
                    text.to_owned()
                };
            }
        }
        if self.folder.is_none() {
            self.folder = context.folder.clone();
        }
    }

    /// Hide the dialog. Choices and histories stay; a background request is
    /// no longer reported.
    pub fn close(&mut self) {
        if self.pending.is_some() {
            self.status = self.settled_status.clone();
        }
        self.open = false;
        self.pending = None;
        self.query_history.reset_navigation();
        self.replacement_history.reset_navigation();
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Update selection availability while the dialog is open.
    pub fn set_selection_available(&mut self, available: bool) {
        self.selection_available = available;
    }

    pub fn selection_available(&self) -> bool {
        self.selection_available
    }

    // ── fields and switches ─────────────────────────────────

    pub fn query_text(&self) -> &str {
        &self.query_text
    }

    pub fn set_query_text(&mut self, text: &str) {
        if self.query_text != text {
            self.query_text = text.to_owned();
            self.query_error = None;
            self.query_history.reset_navigation();
        }
    }

    pub fn replacement(&self) -> &str {
        &self.replacement
    }

    pub fn set_replacement(&mut self, text: &str) {
        if self.replacement != text {
            self.replacement = text.to_owned();
            self.replacement_error = None;
            self.replacement_history.reset_navigation();
        }
    }

    pub fn case_sensitive(&self) -> bool {
        self.case_sensitive
    }

    pub fn set_case_sensitive(&mut self, on: bool) {
        self.case_sensitive = on;
    }

    pub fn whole_word(&self) -> bool {
        self.whole_word
    }

    pub fn set_whole_word(&mut self, on: bool) {
        self.whole_word = on;
    }

    pub fn regex(&self) -> bool {
        self.regex
    }

    /// Switching regex mode clears a pending pattern error, which only
    /// applies to the mode it was reported for.
    pub fn set_regex(&mut self, on: bool) {
        if self.regex != on {
            self.regex = on;
            self.query_error = None;
            self.replacement_error = None;
        }
    }

    pub fn multiline(&self) -> bool {
        self.multiline
    }

    pub fn set_multiline(&mut self, on: bool) {
        self.multiline = on;
    }

    /// The scope the user chose last.
    pub fn preferred_scope(&self) -> ScopeKind {
        self.preferred_scope
    }

    /// The scope a request would use now.
    pub fn scope_kind(&self) -> ScopeKind {
        if self.preferred_scope == ScopeKind::Selection && !self.selection_available {
            ScopeKind::Document
        } else {
            self.preferred_scope
        }
    }

    pub fn set_scope_kind(&mut self, kind: ScopeKind) {
        self.preferred_scope = kind;
    }

    /// Next scope in order, skipping Selection when unavailable.
    pub fn cycle_scope(&mut self) {
        let mut index = self.scope_kind().index();
        loop {
            index = (index + 1) % ScopeKind::ALL.len();
            let kind = ScopeKind::ALL[index];
            if kind != ScopeKind::Selection || self.selection_available {
                self.preferred_scope = kind;
                return;
            }
        }
    }

    pub fn folder(&self) -> Option<&PathBuf> {
        self.folder.as_ref()
    }

    pub fn set_folder(&mut self, folder: Option<PathBuf>) {
        self.folder = folder.filter(|path| !path.as_os_str().is_empty());
    }

    pub fn query(&self) -> SearchQuery {
        SearchQuery {
            text: self.query_text.clone(),
            case_sensitive: self.case_sensitive,
            whole_word: self.whole_word,
            regex: self.regex,
            multiline: self.multiline,
        }
    }

    /// The scope a request would carry, or why there is none.
    pub fn scope(&self) -> Result<SearchScope, SearchError> {
        Ok(match self.scope_kind() {
            ScopeKind::Selection => SearchScope::Selection,
            ScopeKind::Document => SearchScope::Document,
            ScopeKind::OpenTabs => SearchScope::OpenTabs,
            ScopeKind::Folder => {
                SearchScope::Folder(self.folder.clone().ok_or(SearchError::InvalidScope)?)
            }
        })
    }

    // ── status ──────────────────────────────────────────────

    pub fn status(&self) -> Option<&Status> {
        self.status.as_ref()
    }

    /// Pattern error reported for the current query, if any.
    pub fn query_error(&self) -> Option<&str> {
        self.query_error.as_deref()
    }

    /// Replacement template error for the current replacement, if any.
    pub fn replacement_error(&self) -> Option<&str> {
        self.replacement_error.as_deref()
    }

    pub fn pending(&self) -> Option<&FindRequest> {
        self.pending.as_ref()
    }

    // ── history ─────────────────────────────────────────────

    pub fn query_history(&self) -> Vec<String> {
        self.query_history.entries()
    }

    pub fn replacement_history(&self) -> Vec<String> {
        self.replacement_history.entries()
    }

    pub fn has_history(&self) -> bool {
        !self.query_history.is_empty() || !self.replacement_history.is_empty()
    }

    /// Forget all remembered queries and replacements. The current field
    /// texts and option choices stay.
    pub fn clear_history(&mut self) {
        self.query_history.clear();
        self.replacement_history.clear();
        let status = Status::info("History cleared");
        self.settled_status = Some(status.clone());
        self.status = Some(status);
    }

    /// Show an older entry in `field`. Returns whether the text changed.
    pub fn history_older(&mut self, field: Field) -> bool {
        match field {
            Field::Query => match self.query_history.older(&self.query_text) {
                Some(text) => {
                    self.query_text = text;
                    self.query_error = None;
                    true
                }
                None => false,
            },
            Field::Replacement => match self.replacement_history.older(&self.replacement) {
                Some(text) => {
                    self.replacement = text;
                    self.replacement_error = None;
                    true
                }
                None => false,
            },
            Field::Other => false,
        }
    }

    /// Show a newer entry (or the draft) in `field`.
    pub fn history_newer(&mut self, field: Field) -> bool {
        match field {
            Field::Query => match self.query_history.newer() {
                Some(text) => {
                    self.query_text = text;
                    self.query_error = None;
                    true
                }
                None => false,
            },
            Field::Replacement => match self.replacement_history.newer() {
                Some(text) => {
                    self.replacement = text;
                    self.replacement_error = None;
                    true
                }
                None => false,
            },
            Field::Other => false,
        }
    }

    // ── remembered choices ──────────────────────────────────

    pub fn memory(&self) -> FindMemory {
        FindMemory {
            case_sensitive: self.case_sensitive,
            whole_word: self.whole_word,
            regex: self.regex,
            multiline: self.multiline,
            scope: self.preferred_scope,
            folder: self.folder.clone(),
            queries: self.query_history.entries(),
            replacements: self.replacement_history.entries(),
        }
    }

    /// Restore choices and histories; histories keep the model's bound.
    pub fn restore(&mut self, memory: &FindMemory) {
        self.case_sensitive = memory.case_sensitive;
        self.whole_word = memory.whole_word;
        self.regex = memory.regex;
        self.multiline = memory.multiline;
        self.preferred_scope = memory.scope;
        self.set_folder(memory.folder.clone());
        self.query_history.clear();
        for entry in memory.queries.iter().rev() {
            self.query_history.record(entry);
        }
        self.replacement_history.clear();
        for entry in memory.replacements.iter().rev() {
            self.replacement_history.record(entry);
        }
    }

    // ── actions ─────────────────────────────────────────────

    /// Whether `action` can be requested now (non-empty query and a scope
    /// that supports it).
    pub fn action_available(&self, action: FindAction) -> bool {
        !self.query_text.is_empty() && action.supports(self.scope_kind())
    }

    /// Validate and build the request for `action`, making it the newest
    /// pending request. On failure the status explains why.
    pub fn prepare(&mut self, action: FindAction) -> Result<FindRequest, Status> {
        let scope_kind = self.scope_kind();
        let failure = if self.query_text.is_empty() {
            Some(Status::error("Enter text to find"))
        } else if !action.supports(scope_kind) {
            Some(Status::error(format!(
                "{} is not available for {} scope",
                action.label(),
                scope_kind.label()
            )))
        } else {
            None
        };
        if let Some(status) = failure {
            self.status = Some(status.clone());
            return Err(status);
        }
        let scope = match self.scope() {
            Ok(scope) => scope,
            Err(_) => {
                let status = Status::error("Choose a folder to search");
                self.status = Some(status.clone());
                return Err(status);
            }
        };
        self.query_history.reset_navigation();
        self.replacement_history.reset_navigation();
        let request = FindRequest {
            id: self.next_id,
            action,
            query: self.query(),
            scope,
            replacement: action.replaces().then_some(self.replacement.clone()),
        };
        self.next_id += 1;
        self.pending = Some(request.clone());
        Ok(request)
    }

    /// Apply the service answer for request `id`. Answers for anything but
    /// the newest pending request are ignored; returns whether it applied.
    pub fn complete(&mut self, id: u64, result: Result<FindOutcome, SearchError>) -> bool {
        let Some(request) = self.pending.clone().filter(|request| request.id == id) else {
            return false;
        };
        let mut record_query = true;
        let mut record_replacement = request.replacement.is_some();
        let (status, settled) = match result {
            Ok(FindOutcome::Started) => (Status::info("Searching…"), false),
            Ok(outcome) => {
                self.pending = None;
                (outcome_status(&outcome), true)
            }
            Err(error) => {
                self.pending = None;
                let status = match error {
                    SearchError::InvalidQuery(message) => {
                        record_query = false;
                        record_replacement = false;
                        let text = if request.query.regex {
                            format!("Invalid regular expression: {message}")
                        } else {
                            format!("Invalid search: {message}")
                        };
                        self.query_error = Some(message);
                        Status::error(text)
                    }
                    SearchError::InvalidReplacement(message) => {
                        record_replacement = false;
                        let text = format!("Invalid replacement: {message}");
                        self.replacement_error = Some(message);
                        Status::error(text)
                    }
                    SearchError::InvalidScope => Status::error(format!(
                        "The {} scope is not available",
                        ScopeKind::of(&request.scope).label().to_lowercase()
                    )),
                    SearchError::Cancelled => Status::info("Search cancelled"),
                    SearchError::MatchLimit => Status::error(SearchError::MatchLimit.to_string()),
                };
                (status, true)
            }
        };
        if settled {
            self.settled_status = Some(status.clone());
        }
        self.status = Some(status);
        if record_query {
            self.query_history.record(&request.query.text);
        }
        if record_replacement {
            if let Some(replacement) = &request.replacement {
                self.replacement_history.record(replacement);
            }
        }
        true
    }

    /// Prepare `action`, call the service and apply its answer.
    pub fn submit(&mut self, action: FindAction) -> Option<FindOutcome> {
        let request = self.prepare(action).ok()?;
        let result = (self.service)(&request);
        let outcome = result.as_ref().ok().cloned();
        self.complete(request.id, result);
        outcome
    }

    /// Run a non-action key command (actions go through [`Self::submit`]).
    pub fn execute(&mut self, command: KeyCommand, field: Field) -> CommandEffect {
        match command {
            KeyCommand::Action(action) => {
                self.submit(action);
                CommandEffect::Handled
            }
            KeyCommand::Close => {
                self.close();
                CommandEffect::Close
            }
            KeyCommand::ToggleCase => {
                self.case_sensitive = !self.case_sensitive;
                CommandEffect::Handled
            }
            KeyCommand::ToggleWord => {
                self.whole_word = !self.whole_word;
                CommandEffect::Handled
            }
            KeyCommand::ToggleRegex => {
                self.set_regex(!self.regex);
                CommandEffect::Handled
            }
            KeyCommand::ToggleMultiline => {
                self.multiline = !self.multiline;
                CommandEffect::Handled
            }
            KeyCommand::CycleScope => {
                self.cycle_scope();
                CommandEffect::Handled
            }
            KeyCommand::HistoryOlder => effect(self.history_older(field)),
            KeyCommand::HistoryNewer => effect(self.history_newer(field)),
            KeyCommand::ClearHistory => {
                self.clear_history();
                CommandEffect::Handled
            }
        }
    }
}

fn effect(changed: bool) -> CommandEffect {
    if changed {
        CommandEffect::Handled
    } else {
        CommandEffect::Ignored
    }
}

fn outcome_status(outcome: &FindOutcome) -> Status {
    match outcome {
        FindOutcome::Found { current, total } => {
            Status::info(format!("Match {current} of {total}"))
        }
        FindOutcome::NotFound => Status::info("No matches"),
        FindOutcome::Listed { matches: 1 } => Status::info("1 match"),
        FindOutcome::Listed { matches } => Status::info(format!("{matches} matches")),
        FindOutcome::Replaced { count: 1 } => Status::info("Replaced 1 occurrence"),
        FindOutcome::Replaced { count } => Status::info(format!("Replaced {count} occurrences")),
        FindOutcome::Started => Status::info("Searching…"),
    }
}

/// Escape PCRE2 metacharacters so `text` matches literally.
pub fn escape_regex(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(
            ch,
            '\\' | '.'
                | '^'
                | '$'
                | '|'
                | '?'
                | '*'
                | '+'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '#'
                | '-'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}
