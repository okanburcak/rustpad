//! In-memory model for the versioned RustPad settings file.
//!
//! Every field has a documented default (see [`Settings::default`] and
//! [`super::DEFAULT_SETTINGS_TOML`]).  The model is deliberately independent
//! of GTK and of the document crates so it can be loaded before the window
//! exists and unit-tested without a display.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

/// Settings schema version written by this release.
pub const SETTINGS_VERSION: u32 = 1;
/// Alias kept for callers that refer to the schema version explicitly.
pub const SCHEMA_VERSION: u32 = SETTINGS_VERSION;
/// Version used by legacy files that predate the `version` key.
pub const LEGACY_VERSION: u32 = 0;

/// Default configuration file name below `$XDG_CONFIG_HOME/rustpad`.
pub const CONFIG_FILE_NAME: &str = "settings.toml";
/// Older/alternate configuration file name accepted on read when the
/// canonical `settings.toml` does not exist.
pub const LEGACY_CONFIG_FILE_NAME: &str = "config.toml";
/// Default application directory below the XDG config home.
pub const CONFIG_DIR_NAME: &str = "rustpad";

/// Default tab width in spaces.
pub const DEFAULT_TAB_SIZE: usize = 4;
/// Allowed inclusive range for `editor.tab_size`.
pub const MIN_TAB_SIZE: usize = 1;
/// Allowed inclusive range for `editor.tab_size`.
pub const MAX_TAB_SIZE: usize = 16;

/// Default editor font family.
pub const DEFAULT_FONT_FAMILY: &str = "Monospace";
/// Default editor font size in points.
pub const DEFAULT_FONT_SIZE: u32 = 13;
/// Allowed inclusive range for `appearance.font_size`.
pub const MIN_FONT_SIZE: u32 = 6;
/// Allowed inclusive range for `appearance.font_size`.
pub const MAX_FONT_SIZE: u32 = 72;

/// Default large-file threshold (8 MiB), matching the v0.6 policy.
pub const DEFAULT_LARGE_FILE_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024;
/// Default maximum file size read by a folder search (8 MiB).
pub const DEFAULT_SEARCH_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Default bounded viewer/storage window (64 KiB).
pub const DEFAULT_WINDOW_BYTES: u64 = 64 * 1024;
/// Largest supported bounded window (4 MiB).
pub const MAX_WINDOW_BYTES: u64 = 4 * 1024 * 1024;
/// Default timeout for a configured user command (10 seconds).
pub const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 10_000;
/// Default maximum captured bytes from a user command (1 MiB).
pub const DEFAULT_MAX_OUTPUT_BYTES: u64 = 1024 * 1024;
/// Largest accepted performance size (1 TiB) to keep TOML integers valid.
pub const MAX_PERFORMANCE_BYTES: u64 = 1 << 40;
/// Default background worker count.
pub const DEFAULT_MAX_WORKERS: usize = 3;
/// Default pending background job limit.
pub const DEFAULT_MAX_PENDING_JOBS: usize = 16;
/// Default queued result byte budget (4 MiB).
pub const DEFAULT_MAX_QUEUED_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum number of configured user commands accepted from one file.
pub const MAX_USER_COMMANDS: usize = 64;

/// Return the normalized font family accepted by the settings file.
///
/// The documented 128-character limit counts Unicode scalar values after
/// trimming surrounding whitespace. Control characters anywhere in the input
/// are rejected.
pub fn normalize_font_family(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty() && trimmed.chars().count() <= 128 && !value.chars().any(char::is_control))
        .then_some(trimmed)
}

/// The built-in actions shown on the toolbar when the user has not chosen a
/// custom list.  A partial or migrated profile falls back to this list, so the
/// base toolbar stays usable even when the toolbar key is absent.
pub const DEFAULT_TOOLBAR_ACTIONS: [&str; 7] = [
    "new-tab",
    "open",
    "save",
    "undo",
    "redo",
    "pretty-print",
    "validate",
];

/// The built-in formatters whose enable flags live in `[tools]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FormatterKind {
    Json,
    Xml,
}

impl FormatterKind {
    pub const ALL: [FormatterKind; 2] = [FormatterKind::Json, FormatterKind::Xml];

    pub fn as_str(self) -> &'static str {
        match self {
            FormatterKind::Json => "json",
            FormatterKind::Xml => "xml",
        }
    }
}

/// Application appearance theme. `FollowSystem` is the documented default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Theme {
    Light,
    Dark,
    FollowSystem,
}

impl Theme {
    pub const ALL: [Theme; 3] = [Theme::Light, Theme::Dark, Theme::FollowSystem];

    pub fn as_str(self) -> &'static str {
        match self {
            Theme::Light => "light",
            Theme::Dark => "dark",
            Theme::FollowSystem => "follow-system",
        }
    }

    /// Parse a stored theme value. Accepts the documented canonical names and
    /// common legacy aliases (`system`, `auto`).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "light" => Some(Theme::Light),
            "dark" => Some(Theme::Dark),
            "follow-system" | "follow_system" | "system" | "auto" => Some(Theme::FollowSystem),
            _ => None,
        }
    }
}

impl fmt::Display for Theme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Editor behavior preferences.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorSettings {
    /// Syntax highlighting is enabled for a fresh profile. Default: `true`.
    pub syntax_highlighting: bool,
    /// Show the line-number gutter. Default: `true`.
    pub show_line_numbers: bool,
    /// Soft-wrap long lines. Default: `false`.
    pub word_wrap: bool,
    /// Tab stop width in columns, `1..=16`. Default: `4`.
    pub tab_size: usize,
    /// Insert spaces instead of a literal tab. Default: `true`.
    pub insert_spaces: bool,
    /// Continue indentation on new lines. Default: `true`.
    pub auto_indent: bool,
    /// Smart Home moves to the first non-whitespace character. Default: `true`.
    pub smart_home: bool,
    /// Draw visible whitespace markers. Default: `false`.
    pub show_whitespace: bool,
    /// Highlight the line containing the caret. Default: `true`.
    pub highlight_current_line: bool,
    /// Enable bracket matching. Default: `true`.
    pub bracket_matching: bool,
    /// Trim trailing horizontal whitespace when saving. Default: `false`.
    pub trim_trailing_whitespace_on_save: bool,
    /// Ensure one final newline when saving. Default: `false`.
    pub ensure_final_newline: bool,
    /// Initial/manual language mode: `auto`, `plain`, `json`, `xml` or `rust`.
    /// Default: `"auto"`.
    pub default_language: String,
}

impl Default for EditorSettings {
    fn default() -> Self {
        Self {
            syntax_highlighting: true,
            show_line_numbers: true,
            word_wrap: false,
            tab_size: DEFAULT_TAB_SIZE,
            insert_spaces: true,
            auto_indent: true,
            smart_home: true,
            show_whitespace: false,
            highlight_current_line: true,
            bracket_matching: true,
            trim_trailing_whitespace_on_save: false,
            ensure_final_newline: false,
            default_language: "auto".to_owned(),
        }
    }
}

impl EditorSettings {
    /// Convenience accessor used by callers that only care whether
    /// highlighting is enabled on a fresh or restored profile.
    pub fn highlighting_enabled(&self) -> bool {
        self.syntax_highlighting
    }
}

/// Appearance preferences.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppearanceSettings {
    /// Theme selection. Default: [`Theme::FollowSystem`].
    pub theme: Theme,
    /// Editor font family. Default: `"Monospace"`.
    pub font_family: String,
    /// Editor font size, `6..=72`. Default: `13`.
    pub font_size: u32,
    /// Show the compact toolbar. Default: `true`.
    pub show_toolbar: bool,
    /// Ordered toolbar action names. Missing entries keep the built-in
    /// toolbar default; an empty list intentionally hides all toolbar buttons.
    /// Default: [`DEFAULT_TOOLBAR_ACTIONS`].
    pub toolbar_actions: Vec<String>,
}

impl Default for AppearanceSettings {
    fn default() -> Self {
        Self {
            theme: Theme::FollowSystem,
            font_family: DEFAULT_FONT_FAMILY.to_owned(),
            font_size: DEFAULT_FONT_SIZE,
            show_toolbar: true,
            toolbar_actions: default_toolbar_actions(),
        }
    }
}

/// A user-configured external command. It is only launched through an
/// explicit editor action; arguments are passed as separate values to the
/// process API and never interpreted by a shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserCommand {
    /// Stable identifier used by actions and settings.
    pub id: String,
    /// Human-readable label. Falls back to `id` when omitted in TOML.
    pub label: String,
    /// Executable path or name.
    pub program: String,
    /// Arguments passed literally, one per process argument.
    pub args: Vec<String>,
    /// Per-command timeout in milliseconds. Default: `10_000`.
    pub timeout_ms: u64,
    /// Maximum captured stdout/stderr bytes. Default: `1_048_576`.
    pub max_output_bytes: u64,
}

impl UserCommand {
    pub(super) const MAX_TIMEOUT_MS: u64 = 3_600_000;
    pub(super) const MAX_OUTPUT_BYTES: u64 = 1 << 30;

    pub(super) fn valid_id(value: &str) -> bool {
        !value.trim().is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
    }

    pub(super) fn valid_label(value: &str) -> bool {
        !value.trim().is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
    }

    pub(super) fn valid_program(value: &str) -> bool {
        !value.trim().is_empty() && value.len() <= 4096 && !value.chars().any(char::is_control)
    }

    pub(super) fn valid_argument(value: &str) -> bool {
        value.len() <= 64 * 1024 && !value.contains('\0')
    }

    /// Validate a command entered in Preferences against the settings file limits.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !Self::valid_id(&self.id) {
            return Err(
                "Use a nonempty command ID of at most 128 bytes without control characters",
            );
        }
        if !Self::valid_label(&self.label) {
            return Err(
                "Use a nonempty command label of at most 256 bytes without control characters",
            );
        }
        if !Self::valid_program(&self.program) {
            return Err(
                "Use a nonempty program path of at most 4,096 bytes without control characters",
            );
        }
        if self.args.iter().any(|arg| !Self::valid_argument(arg)) {
            return Err("Each command argument must be at most 64 KiB and contain no NUL bytes");
        }
        if !(1..=Self::MAX_TIMEOUT_MS).contains(&self.timeout_ms) {
            return Err("Command timeout must be between 1 and 3,600,000 milliseconds");
        }
        if !(1..=Self::MAX_OUTPUT_BYTES).contains(&self.max_output_bytes) {
            return Err("Command output limit must be between 1 byte and 1 GiB");
        }
        Ok(())
    }
}

/// Tool-related preferences.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolSettings {
    /// Enable the built-in JSON formatter. Default: `true`.
    pub json_formatter: bool,
    /// Enable the built-in XML formatter. Default: `true`.
    pub xml_formatter: bool,
    /// Optional configured user commands (`[[tools.commands]]`). Default: none.
    pub user_commands: Vec<UserCommand>,
}

impl Default for ToolSettings {
    fn default() -> Self {
        Self {
            json_formatter: true,
            xml_formatter: true,
            user_commands: Vec::new(),
        }
    }
}

impl ToolSettings {
    /// True when the built-in formatter for `kind` is enabled.
    pub fn formatter_enabled(&self, kind: FormatterKind) -> bool {
        match kind {
            FormatterKind::Json => self.json_formatter,
            FormatterKind::Xml => self.xml_formatter,
        }
    }

    pub fn set_formatter_enabled(&mut self, kind: FormatterKind, enabled: bool) {
        match kind {
            FormatterKind::Json => self.json_formatter = enabled,
            FormatterKind::Xml => self.xml_formatter = enabled,
        }
    }
}

/// Keyboard preferences. Base shortcuts come from the command registry and
/// stay usable when this table is empty or only partially migrated.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyboardSettings {
    /// Per-action accelerator overrides. A missing action keeps its base
    /// shortcut; an empty string explicitly disables the action's shortcut.
    /// Default: empty map.
    pub shortcuts: BTreeMap<String, String>,
}

impl KeyboardSettings {
    /// Override for `action`, if any. `Some("")` means explicitly disabled;
    /// `None` means the base registry shortcut remains in effect.
    pub fn shortcut_override(&self, action: &str) -> Option<&str> {
        self.shortcuts.get(action).map(String::as_str)
    }

    pub fn set_shortcut(&mut self, action: impl Into<String>, accelerator: impl Into<String>) {
        self.shortcuts.insert(action.into(), accelerator.into());
    }

    pub fn clear_shortcut(&mut self, action: &str) {
        self.shortcuts.remove(action);
    }
}

/// Performance and resource-limit preferences.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerformanceSettings {
    /// Files larger than this open read-only under the large-file policy.
    /// Default: `8 MiB`.
    pub large_file_threshold_bytes: u64,
    /// Maximum file size read by a folder search. Default: `8 MiB`.
    pub search_max_file_bytes: u64,
    /// Bounded reader/storage window size, `1..=4 MiB`. Default: `64 KiB`.
    pub window_bytes: u64,
    /// Default timeout for configured user commands. Default: `10_000 ms`.
    pub command_timeout_ms: u64,
    /// Default captured output limit for configured user commands.
    /// Default: `1 MiB`.
    pub max_output_bytes: u64,
    /// Background worker thread count, `1..=64`. Default: `3`.
    pub max_workers: usize,
    /// Maximum queued background jobs, `1..=1024`. Default: `16`.
    pub max_pending_jobs: usize,
    /// Shared queued-result byte budget. Default: `4 MiB`.
    pub max_queued_bytes: u64,
}

impl Default for PerformanceSettings {
    fn default() -> Self {
        Self {
            large_file_threshold_bytes: DEFAULT_LARGE_FILE_THRESHOLD_BYTES,
            search_max_file_bytes: DEFAULT_SEARCH_MAX_FILE_BYTES,
            window_bytes: DEFAULT_WINDOW_BYTES,
            command_timeout_ms: DEFAULT_COMMAND_TIMEOUT_MS,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            max_workers: DEFAULT_MAX_WORKERS,
            max_pending_jobs: DEFAULT_MAX_PENDING_JOBS,
            max_queued_bytes: DEFAULT_MAX_QUEUED_BYTES,
        }
    }
}

/// The complete versioned settings model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Schema version stored at the top of the TOML file. Default: `1`.
    pub version: u32,
    pub editor: EditorSettings,
    pub appearance: AppearanceSettings,
    pub tools: ToolSettings,
    pub keyboard: KeyboardSettings,
    pub performance: PerformanceSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            editor: EditorSettings::default(),
            appearance: AppearanceSettings::default(),
            tools: ToolSettings::default(),
            keyboard: KeyboardSettings::default(),
            performance: PerformanceSettings::default(),
        }
    }
}

impl Settings {
    /// True when syntax highlighting is enabled (true for a fresh profile).
    pub fn highlighting_enabled(&self) -> bool {
        self.editor.highlighting_enabled()
    }

    /// True when the built-in formatter for `kind` is enabled. Both JSON and
    /// XML formatters are enabled on a fresh profile.
    pub fn formatter_enabled(&self, kind: FormatterKind) -> bool {
        self.tools.formatter_enabled(kind)
    }

    /// The default toolbar action names.
    pub fn default_toolbar_actions() -> Vec<String> {
        default_toolbar_actions()
    }
}

/// Fresh copy of the built-in toolbar action list.
pub fn default_toolbar_actions() -> Vec<String> {
    DEFAULT_TOOLBAR_ACTIONS
        .iter()
        .map(|action| (*action).to_owned())
        .collect()
}

/// Severity/category for a non-fatal settings diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticKind {
    /// The TOML file could not be parsed at all.
    Syntax,
    /// A known field had the wrong type or an out-of-range value.
    InvalidValue,
    /// A missing or older schema version was migrated in memory.
    Migrated,
    /// The file declares a newer schema version than this release knows.
    NewerVersion,
    /// The file could not be read (permissions, invalid UTF-8, ...).
    Io,
}

/// One recoverable problem found while loading settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub kind: DiagnosticKind,
    /// Dotted key path such as `editor.tab_size`, when applicable.
    pub key: Option<String>,
    pub message: String,
}

impl Diagnostic {
    pub fn new(
        kind: DiagnosticKind,
        key: Option<impl Into<String>>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            key: key.map(Into::into),
            message: message.into(),
        }
    }

    pub fn syntax(message: impl Into<String>) -> Self {
        Self::new(DiagnosticKind::Syntax, None::<String>, message)
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.key {
            Some(key) => {
                let message = &self.message;
                write!(f, "{key}: {message}")
            }
            None => f.write_str(&self.message),
        }
    }
}

/// Outcome of loading a settings file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadStatus {
    /// The file did not exist; defaults are in memory and nothing was written.
    Fresh,
    /// The file parsed cleanly at the current schema version.
    Loaded,
    /// An older or unversioned file was migrated in memory (not rewritten).
    Migrated,
    /// Valid TOML with some invalid known values replaced by defaults.
    Recovered,
    /// The file was malformed; defaults are in memory and the file is untouched.
    InvalidSyntax,
    /// The file was unreadable; defaults are in memory and the file is untouched.
    IoError,
    /// The file declares a future schema version; known fields were read
    /// best-effort and the version is preserved on save.
    NewerVersion,
}

impl LoadStatus {
    /// True when startup recovered from a problem and an explicit save would
    /// write a repaired/migrated file.
    pub fn needs_repair(self) -> bool {
        matches!(
            self,
            LoadStatus::Migrated | LoadStatus::Recovered | LoadStatus::InvalidSyntax
        )
    }
}

/// A settings file path together with the load outcome and the original
/// document needed to preserve unknown future fields on save.
pub struct LoadedSettings {
    pub settings: Settings,
    pub diagnostics: Vec<Diagnostic>,
    pub status: LoadStatus,
    /// The parsed original document when the file was valid TOML. `None` for
    /// fresh/invalid/unreadable files. Internal to the config module/siblings.
    pub(super) document: Option<toml_edit::DocumentMut>,
    /// Path this snapshot was loaded from, if any. Internal to the config
    /// module/siblings.
    pub(super) path: Option<PathBuf>,
}

impl LoadedSettings {
    pub fn fresh() -> Self {
        Self {
            settings: Settings::default(),
            diagnostics: Vec::new(),
            status: LoadStatus::Fresh,
            document: None,
            path: None,
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn settings_mut(&mut self) -> &mut Settings {
        &mut self.settings
    }

    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    pub fn status(&self) -> LoadStatus {
        self.status
    }

    pub fn path(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }

    /// True when the loaded file needs a deliberate repair/migration save.
    pub fn needs_repair(&self) -> bool {
        self.status.needs_repair()
    }

    /// True when the file was malformed or unreadable. In that case the file
    /// on disk has not been changed and defaults are active in memory.
    pub fn recovered_from_invalid_file(&self) -> bool {
        matches!(self.status, LoadStatus::InvalidSyntax | LoadStatus::IoError)
    }

    pub fn into_settings(self) -> Settings {
        self.settings
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        Settings,
        Vec<Diagnostic>,
        LoadStatus,
        Option<toml_edit::DocumentMut>,
        Option<PathBuf>,
    ) {
        (
            self.settings,
            self.diagnostics,
            self.status,
            self.document,
            self.path,
        )
    }

    pub(crate) fn from_parts(
        settings: Settings,
        diagnostics: Vec<Diagnostic>,
        status: LoadStatus,
        document: Option<toml_edit::DocumentMut>,
        path: Option<PathBuf>,
    ) -> Self {
        Self {
            settings,
            diagnostics,
            status,
            document,
            path,
        }
    }
}

impl Default for LoadedSettings {
    fn default() -> Self {
        Self::fresh()
    }
}

impl Clone for LoadedSettings {
    fn clone(&self) -> Self {
        let document = self
            .document
            .as_ref()
            .and_then(|doc| doc.to_string().parse::<toml_edit::DocumentMut>().ok());
        Self {
            settings: self.settings.clone(),
            diagnostics: self.diagnostics.clone(),
            status: self.status,
            document,
            path: self.path.clone(),
        }
    }
}

impl fmt::Debug for LoadedSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoadedSettings")
            .field("settings", &self.settings)
            .field("diagnostics", &self.diagnostics)
            .field("status", &self.status)
            .field("has_document", &self.document.is_some())
            .field("path", &self.path)
            .finish()
    }
}

/// Error returned when a deliberate save fails.
#[derive(Debug)]
pub enum SettingsError {
    Io(std::io::Error),
    Encode(String),
    NoPath,
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SettingsError::Io(error) => write!(f, "could not write settings: {error}"),
            SettingsError::Encode(message) => write!(f, "could not encode settings: {message}"),
            SettingsError::NoPath => f.write_str("settings have no associated file path"),
        }
    }
}

impl std::error::Error for SettingsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SettingsError::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for SettingsError {
    fn from(error: std::io::Error) -> Self {
        SettingsError::Io(error)
    }
}
