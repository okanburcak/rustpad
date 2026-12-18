//! Tolerant parser and schema migration for RustPad settings.
//!
//! Loading never fails startup and never writes to disk.  A malformed file
//! yields [`LoadStatus::InvalidSyntax`] with in-memory defaults while the
//! original bytes stay untouched.  Valid TOML with bad known values keeps the
//! good values, replaces only the bad fields with documented defaults, and
//! records an explicit [`Diagnostic`] for each repair.

use std::collections::BTreeMap;

use toml_edit::{Array, InlineTable, Item, Table, Value};

use super::model::*;
use super::render::parse_document;

/// A borrowed value from either a normal table (`Item`) or an inline table
/// (`Value`), so both `[editor]` and `editor = { ... }` are accepted.
#[derive(Clone, Copy)]
enum ValueRef<'a> {
    Item(&'a Item),
    Value(&'a Value),
}

impl<'a> ValueRef<'a> {
    fn as_bool(self) -> Option<bool> {
        match self {
            ValueRef::Item(item) => item.as_bool(),
            ValueRef::Value(value) => value.as_bool(),
        }
    }

    fn as_integer(self) -> Option<i64> {
        match self {
            ValueRef::Item(item) => item.as_integer(),
            ValueRef::Value(value) => value.as_integer(),
        }
    }

    fn as_str(self) -> Option<&'a str> {
        match self {
            ValueRef::Item(item) => item.as_str(),
            ValueRef::Value(value) => value.as_str(),
        }
    }

    fn as_array(self) -> Option<&'a Array> {
        match self {
            ValueRef::Item(item) => item.as_array(),
            ValueRef::Value(value) => value.as_array(),
        }
    }

    fn as_array_of_tables(self) -> Option<&'a toml_edit::ArrayOfTables> {
        match self {
            ValueRef::Item(item) => item.as_array_of_tables(),
            ValueRef::Value(_) => None,
        }
    }
}

/// A borrowed table section, normal or inline.
#[derive(Clone, Copy)]
enum SectionRef<'a> {
    Table(&'a Table),
    Inline(&'a InlineTable),
}

impl<'a> SectionRef<'a> {
    fn get(self, key: &str) -> Option<ValueRef<'a>> {
        match self {
            SectionRef::Table(table) => table.get(key).map(ValueRef::Item),
            SectionRef::Inline(table) => table.get(key).map(ValueRef::Value),
        }
    }
}

fn as_section<'a>(value: ValueRef<'a>) -> Option<SectionRef<'a>> {
    match value {
        ValueRef::Item(Item::Table(table)) => Some(SectionRef::Table(table)),
        ValueRef::Item(Item::Value(Value::InlineTable(table))) => Some(SectionRef::Inline(table)),
        ValueRef::Value(Value::InlineTable(table)) => Some(SectionRef::Inline(table)),
        _ => None,
    }
}

fn section<'a>(
    root: &'a Table,
    key: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<SectionRef<'a>> {
    let item = root.get(key)?;
    match as_section(ValueRef::Item(item)) {
        Some(section) => Some(section),
        None => {
            diagnostics.push(Diagnostic::new(
                DiagnosticKind::InvalidValue,
                Some(format!("[{key}]")),
                format!("expected a table for `{key}`; using its documented defaults"),
            ));
            None
        }
    }
}

fn lookup<'a>(
    section: Option<SectionRef<'a>>,
    root: &'a Table,
    key: &str,
    legacy: &[&str],
) -> Option<ValueRef<'a>> {
    if let Some(section) = section {
        if let Some(value) = section.get(key) {
            return Some(value);
        }
        for name in legacy {
            if let Some(value) = section.get(name) {
                return Some(value);
            }
        }
    }
    if let Some(item) = root.get(key) {
        return Some(ValueRef::Item(item));
    }
    for name in legacy {
        if let Some(item) = root.get(name) {
            return Some(ValueRef::Item(item));
        }
    }
    None
}

struct Parser<'a> {
    diagnostics: &'a mut Vec<Diagnostic>,
}

impl<'a> Parser<'a> {
    fn invalid(&mut self, key: &str, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic::new(
            DiagnosticKind::InvalidValue,
            Some(key.to_owned()),
            message,
        ));
    }

    fn bool(&mut self, value: Option<ValueRef<'_>>, key: &str, default: bool) -> bool {
        match value {
            None => default,
            Some(value) => match value.as_bool() {
                Some(parsed) => parsed,
                None => {
                    self.invalid(
                        key,
                        format!("expected a boolean; using default `{default}`"),
                    );
                    default
                }
            },
        }
    }

    fn usize_in(
        &mut self,
        value: Option<ValueRef<'_>>,
        key: &str,
        default: usize,
        min: usize,
        max: usize,
    ) -> usize {
        let Some(value) = value else {
            return default;
        };
        match value.as_integer() {
            Some(parsed) if parsed >= 0 => {
                let parsed = parsed as u64;
                if (min as u64..=max as u64).contains(&parsed) {
                    parsed as usize
                } else {
                    self.invalid(
                        key,
                        format!("expected an integer in {min}..={max}; using default `{default}`"),
                    );
                    default
                }
            }
            _ => {
                self.invalid(
                    key,
                    format!("expected an integer in {min}..={max}; using default `{default}`"),
                );
                default
            }
        }
    }

    fn u64_in(
        &mut self,
        value: Option<ValueRef<'_>>,
        key: &str,
        default: u64,
        min: u64,
        max: u64,
    ) -> u64 {
        let Some(value) = value else {
            return default;
        };
        match value.as_integer() {
            Some(parsed) if parsed >= 0 => {
                let parsed = parsed as u64;
                if (min..=max).contains(&parsed) {
                    parsed
                } else {
                    self.invalid(
                        key,
                        format!("expected an integer in {min}..={max}; using default `{default}`"),
                    );
                    default
                }
            }
            _ => {
                self.invalid(
                    key,
                    format!("expected an integer in {min}..={max}; using default `{default}`"),
                );
                default
            }
        }
    }
}

/// Parse TOML text into settings without touching the filesystem.
pub fn parse_text(source: &str) -> LoadedSettings {
    let document = match parse_document(source) {
        Ok(document) => document,
        Err(error) => {
            return LoadedSettings::from_parts(
                Settings::default(),
                vec![Diagnostic::syntax(format!(
                    "settings file is not valid TOML ({error}); using documented defaults without changing the file"
                ))],
                LoadStatus::InvalidSyntax,
                None,
                None,
            );
        }
    };

    let (settings, diagnostics, status) = parse_parsed_document(&document);
    LoadedSettings::from_parts(settings, diagnostics, status, Some(document), None)
}

pub(crate) fn parse_parsed_document(
    document: &toml_edit::DocumentMut,
) -> (Settings, Vec<Diagnostic>, LoadStatus) {
    let root = document.as_table();
    let mut diagnostics = Vec::new();
    let mut settings = Settings::default();
    let mut migrated = false;
    let mut newer_version = false;
    let mut had_invalid = false;

    // ── Schema version and migration marker ───────────────────────────
    match root.get("version") {
        None => {
            migrated = true;
            settings.version = SETTINGS_VERSION;
            diagnostics.push(Diagnostic::new(
                DiagnosticKind::Migrated,
                Some("version"),
                format!(
                    "missing settings version; migrated in memory to version {SETTINGS_VERSION}"
                ),
            ));
        }
        Some(item) => match item.as_integer() {
            Some(raw) if (0..=i64::from(u32::MAX)).contains(&raw) => {
                let version = raw as u32;
                if version < SETTINGS_VERSION {
                    migrated = true;
                    settings.version = SETTINGS_VERSION;
                    diagnostics.push(Diagnostic::new(
                        DiagnosticKind::Migrated,
                        Some("version"),
                        format!(
                            "migrated settings from version {version} to version {SETTINGS_VERSION}"
                        ),
                    ));
                } else if version > SETTINGS_VERSION {
                    newer_version = true;
                    settings.version = version;
                    diagnostics.push(Diagnostic::new(
                        DiagnosticKind::NewerVersion,
                        Some("version"),
                        format!(
                            "settings version {version} is newer than supported version {SETTINGS_VERSION}; known fields were read and the version is preserved"
                        ),
                    ));
                } else {
                    settings.version = version;
                }
            }
            _ => {
                had_invalid = true;
                migrated = true;
                settings.version = SETTINGS_VERSION;
                diagnostics.push(Diagnostic::new(
                    DiagnosticKind::InvalidValue,
                    Some("version".to_owned()),
                    format!("expected an integer version; using version {SETTINGS_VERSION}"),
                ));
            }
        },
    }

    // ── [editor] ───────────────────────────────────────────────────────
    let editor_section = section(root, "editor", &mut diagnostics);
    {
        let mut parser = Parser {
            diagnostics: &mut diagnostics,
        };
        let editor = &mut settings.editor;

        editor.syntax_highlighting = parser.bool(
            lookup(
                editor_section,
                root,
                "syntax_highlighting",
                &["highlight_syntax", "highlighting", "syntax-highlighting"],
            ),
            "editor.syntax_highlighting",
            editor.syntax_highlighting,
        );
        editor.show_line_numbers = parser.bool(
            lookup(editor_section, root, "show_line_numbers", &["line_numbers"]),
            "editor.show_line_numbers",
            editor.show_line_numbers,
        );
        editor.word_wrap = parser.bool(
            lookup(editor_section, root, "word_wrap", &[]),
            "editor.word_wrap",
            editor.word_wrap,
        );
        editor.tab_size = parser.usize_in(
            lookup(editor_section, root, "tab_size", &[]),
            "editor.tab_size",
            editor.tab_size,
            MIN_TAB_SIZE,
            MAX_TAB_SIZE,
        );
        editor.insert_spaces = parser.bool(
            lookup(editor_section, root, "insert_spaces", &["use_spaces"]),
            "editor.insert_spaces",
            editor.insert_spaces,
        );
        editor.auto_indent = parser.bool(
            lookup(editor_section, root, "auto_indent", &[]),
            "editor.auto_indent",
            editor.auto_indent,
        );
        editor.smart_home = parser.bool(
            lookup(editor_section, root, "smart_home", &[]),
            "editor.smart_home",
            editor.smart_home,
        );
        editor.show_whitespace = parser.bool(
            lookup(editor_section, root, "show_whitespace", &[]),
            "editor.show_whitespace",
            editor.show_whitespace,
        );
        editor.highlight_current_line = parser.bool(
            lookup(editor_section, root, "highlight_current_line", &[]),
            "editor.highlight_current_line",
            editor.highlight_current_line,
        );
        editor.bracket_matching = parser.bool(
            lookup(editor_section, root, "bracket_matching", &[]),
            "editor.bracket_matching",
            editor.bracket_matching,
        );
        editor.trim_trailing_whitespace_on_save = parser.bool(
            lookup(
                editor_section,
                root,
                "trim_trailing_whitespace_on_save",
                &["trim_trailing_whitespace"],
            ),
            "editor.trim_trailing_whitespace_on_save",
            editor.trim_trailing_whitespace_on_save,
        );
        editor.ensure_final_newline = parser.bool(
            lookup(
                editor_section,
                root,
                "ensure_final_newline",
                &["insert_final_newline"],
            ),
            "editor.ensure_final_newline",
            editor.ensure_final_newline,
        );

        match lookup(editor_section, root, "default_language", &["language"]) {
            None => {}
            Some(value) => match value.as_str() {
                Some(raw) => match normalize_language(raw) {
                    Some(language) => editor.default_language = language.to_owned(),
                    None => {
                        had_invalid = true;
                        parser.invalid(
                            "editor.default_language",
                            "expected one of auto, plain, json, xml, rust; using default `auto`",
                        );
                    }
                },
                None => {
                    had_invalid = true;
                    parser.invalid(
                        "editor.default_language",
                        "expected a string; using default `auto`",
                    );
                }
            },
        }
    }

    // ── [appearance] ───────────────────────────────────────────────────
    let appearance_section = section(root, "appearance", &mut diagnostics);
    {
        let mut parser = Parser {
            diagnostics: &mut diagnostics,
        };
        let appearance = &mut settings.appearance;

        if let Some(value) = lookup(appearance_section, root, "theme", &[]) {
            match value.as_str().and_then(Theme::parse) {
                Some(theme) => appearance.theme = theme,
                None => {
                    had_invalid = true;
                    parser.invalid(
                        "appearance.theme",
                        "expected one of light, dark, follow-system; using default `follow-system`",
                    );
                }
            }
        }

        if let Some(value) = lookup(appearance_section, root, "font_family", &[]) {
            match value.as_str() {
                Some(raw)
                    if !raw.trim().is_empty()
                        && raw.len() <= 128
                        && !raw.chars().any(char::is_control) =>
                {
                    appearance.font_family = raw.trim().to_owned();
                }
                _ => {
                    had_invalid = true;
                    parser.invalid(
                        "appearance.font_family",
                        format!(
                            "expected a non-empty font family; using default `{DEFAULT_FONT_FAMILY}`"
                        ),
                    );
                }
            }
        }

        appearance.font_size = parser.usize_in(
            lookup(appearance_section, root, "font_size", &[]),
            "appearance.font_size",
            appearance.font_size as usize,
            MIN_FONT_SIZE as usize,
            MAX_FONT_SIZE as usize,
        ) as u32;

        appearance.show_toolbar = parser.bool(
            lookup(appearance_section, root, "show_toolbar", &[]),
            "appearance.show_toolbar",
            appearance.show_toolbar,
        );

        if let Some(value) = lookup(appearance_section, root, "toolbar_actions", &[]) {
            match parse_string_list(value, "appearance.toolbar_actions", &mut parser) {
                Some(actions) => appearance.toolbar_actions = actions,
                None => {
                    had_invalid = true;
                    parser.invalid(
                        "appearance.toolbar_actions",
                        "expected an array of action names; using the built-in toolbar",
                    );
                    appearance.toolbar_actions = default_toolbar_actions();
                }
            }
        }
    }

    // ── [performance] (before [tools] so command defaults can use it) ──
    let performance_section = section(root, "performance", &mut diagnostics);
    {
        let mut parser = Parser {
            diagnostics: &mut diagnostics,
        };
        let performance = &mut settings.performance;

        performance.large_file_threshold_bytes = parser.u64_in(
            lookup(
                performance_section,
                root,
                "large_file_threshold_bytes",
                &[
                    "large_file_bytes",
                    "large_file_limit_bytes",
                    "large_file_threshold",
                ],
            ),
            "performance.large_file_threshold_bytes",
            performance.large_file_threshold_bytes,
            1,
            MAX_PERFORMANCE_BYTES,
        );
        performance.search_max_file_bytes = parser.u64_in(
            lookup(
                performance_section,
                root,
                "search_max_file_bytes",
                &[
                    "search_max_bytes",
                    "search_limit_bytes",
                    "search_max_file_size",
                ],
            ),
            "performance.search_max_file_bytes",
            performance.search_max_file_bytes,
            1,
            MAX_PERFORMANCE_BYTES,
        );
        performance.window_bytes = parser.u64_in(
            lookup(performance_section, root, "window_bytes", &[]),
            "performance.window_bytes",
            performance.window_bytes,
            1,
            MAX_WINDOW_BYTES,
        );
        performance.command_timeout_ms = parser.u64_in(
            lookup(performance_section, root, "command_timeout_ms", &[]),
            "performance.command_timeout_ms",
            performance.command_timeout_ms,
            1,
            3_600_000,
        );
        performance.max_output_bytes = parser.u64_in(
            lookup(performance_section, root, "max_output_bytes", &[]),
            "performance.max_output_bytes",
            performance.max_output_bytes,
            1,
            1 << 30,
        );
        performance.max_workers = parser.usize_in(
            lookup(
                performance_section,
                root,
                "max_workers",
                &["worker_threads"],
            ),
            "performance.max_workers",
            performance.max_workers,
            1,
            64,
        );
        performance.max_pending_jobs = parser.usize_in(
            lookup(performance_section, root, "max_pending_jobs", &[]),
            "performance.max_pending_jobs",
            performance.max_pending_jobs,
            1,
            1024,
        );
        performance.max_queued_bytes = parser.u64_in(
            lookup(performance_section, root, "max_queued_bytes", &[]),
            "performance.max_queued_bytes",
            performance.max_queued_bytes,
            1,
            MAX_PERFORMANCE_BYTES,
        );
    }

    // ── [tools] ────────────────────────────────────────────────────────
    let tools_section = section(root, "tools", &mut diagnostics);
    let performance_defaults = settings.performance.clone();
    {
        let mut parser = Parser {
            diagnostics: &mut diagnostics,
        };
        let tools = &mut settings.tools;

        tools.json_formatter = parser.bool(
            lookup_tool_formatter(
                root,
                tools_section,
                "json_formatter",
                &["json", "format_json"],
                "json",
            ),
            "tools.json_formatter",
            tools.json_formatter,
        );
        tools.xml_formatter = parser.bool(
            lookup_tool_formatter(
                root,
                tools_section,
                "xml_formatter",
                &["xml", "format_xml"],
                "xml",
            ),
            "tools.xml_formatter",
            tools.xml_formatter,
        );

        tools.user_commands =
            parse_user_commands(root, tools_section, &performance_defaults, &mut parser);
    }

    // ── [keyboard] ─────────────────────────────────────────────────────
    let keyboard_section = section(root, "keyboard", &mut diagnostics);
    {
        let mut parser = Parser {
            diagnostics: &mut diagnostics,
        };
        if let Some(shortcuts) = shortcut_table(root, keyboard_section) {
            let parsed = parse_shortcuts_table(shortcuts, &mut parser);
            settings.keyboard.shortcuts = parsed;
        }
    }

    let status = if newer_version {
        LoadStatus::NewerVersion
    } else if had_invalid
        || diagnostics
            .iter()
            .any(|d| d.kind == DiagnosticKind::InvalidValue)
    {
        LoadStatus::Recovered
    } else if migrated {
        LoadStatus::Migrated
    } else {
        LoadStatus::Loaded
    };

    (settings, diagnostics, status)
}

fn normalize_language(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some("auto"),
        "plain" | "text" | "txt" => Some("plain"),
        "json" => Some("json"),
        "xml" => Some("xml"),
        "rust" => Some("rust"),
        _ => None,
    }
}

fn lookup_tool_formatter<'a>(
    root: &'a Table,
    tools: Option<SectionRef<'a>>,
    canonical: &str,
    alternates: &[&str],
    nested_key: &str,
) -> Option<ValueRef<'a>> {
    if let Some(value) = lookup(tools, root, canonical, alternates) {
        return Some(value);
    }
    let nested = tools
        .and_then(|section| section.get("formatters"))
        .and_then(as_section);
    if let Some(value) = nested.and_then(|nested| nested.get(canonical).or(nested.get(nested_key)))
    {
        return Some(value);
    }
    let nested = root
        .get("formatters")
        .and_then(|item| as_section(ValueRef::Item(item)));
    if let Some(value) = nested.and_then(|nested| nested.get(canonical).or(nested.get(nested_key)))
    {
        return Some(value);
    }
    None
}

fn parse_string_list(
    value: ValueRef<'_>,
    key: &str,
    parser: &mut Parser<'_>,
) -> Option<Vec<String>> {
    let array = value.as_array()?;
    let mut out = Vec::new();
    for (index, entry) in array.iter().enumerate() {
        match entry.as_str() {
            Some(text)
                if !text.trim().is_empty()
                    && text.len() <= 256
                    && !text.chars().any(char::is_control) =>
            {
                out.push(text.trim().to_owned());
            }
            _ => parser.invalid(
                &format!("{key}[{index}]"),
                "expected a non-empty string; ignoring this entry",
            ),
        }
    }
    Some(out)
}

fn shortcut_table<'a>(root: &'a Table, keyboard: Option<SectionRef<'a>>) -> Option<ValueRef<'a>> {
    if let Some(section) = keyboard {
        for key in ["shortcuts", "bindings"] {
            if let Some(value) = section.get(key) {
                return Some(value);
            }
        }
    }
    for key in ["shortcuts", "keybindings"] {
        if let Some(item) = root.get(key) {
            return Some(ValueRef::Item(item));
        }
    }
    None
}

fn parse_shortcuts_table(value: ValueRef<'_>, parser: &mut Parser<'_>) -> BTreeMap<String, String> {
    let mut shortcuts = BTreeMap::new();
    match value {
        ValueRef::Item(Item::Table(table)) => {
            for (action, item) in table.iter() {
                parse_shortcut_entry(action, ValueRef::Item(item), &mut shortcuts, parser);
            }
        }
        ValueRef::Item(Item::Value(Value::InlineTable(table)))
        | ValueRef::Value(Value::InlineTable(table)) => {
            for (action, item) in table.iter() {
                parse_shortcut_entry(action, ValueRef::Value(item), &mut shortcuts, parser);
            }
        }
        _ => parser.invalid(
            "keyboard.shortcuts",
            "expected a table of action = accelerator pairs; using no overrides",
        ),
    }
    shortcuts
}

fn parse_shortcut_entry(
    action: &str,
    value: ValueRef<'_>,
    shortcuts: &mut BTreeMap<String, String>,
    parser: &mut Parser<'_>,
) {
    let action = action.trim();
    if action.is_empty() || action.len() > 128 {
        parser.invalid(
            "keyboard.shortcuts",
            "ignoring empty or overlong shortcut action name",
        );
        return;
    }
    let Some(accelerator) = value.as_str() else {
        parser.invalid(
            &format!("keyboard.shortcuts.{action}"),
            "expected a string accelerator (`\"\"` disables the shortcut); ignoring this override",
        );
        return;
    };
    let accelerator = accelerator.trim();
    if accelerator.len() > 256
        || accelerator.chars().any(char::is_control)
        || (!accelerator.is_empty() && accelerator.chars().any(char::is_whitespace))
    {
        parser.invalid(
            &format!("keyboard.shortcuts.{action}"),
            "invalid accelerator string; ignoring this override",
        );
        return;
    }
    shortcuts.insert(action.to_owned(), accelerator.to_owned());
}

fn parse_user_commands(
    root: &Table,
    tools: Option<SectionRef<'_>>,
    performance: &PerformanceSettings,
    parser: &mut Parser<'_>,
) -> Vec<UserCommand> {
    let value = tools
        .and_then(|section| section.get("commands"))
        .or_else(|| root.get("commands").map(ValueRef::Item));
    let Some(value) = value else {
        return Vec::new();
    };
    let Some(commands) = value.as_array_of_tables() else {
        parser.invalid(
            "tools.commands",
            "expected an array of tables (`[[tools.commands]]`); ignoring commands",
        );
        return Vec::new();
    };

    let mut out = Vec::new();
    for (index, table) in commands.iter().enumerate() {
        if out.len() >= MAX_USER_COMMANDS {
            parser.invalid(
                &format!("tools.commands[{index}]"),
                format!("only the first {MAX_USER_COMMANDS} user commands are supported; ignoring the rest"),
            );
            break;
        }
        let prefix = format!("tools.commands[{index}]");
        let id = match table.get("id").and_then(Item::as_str) {
            Some(id) if !id.trim().is_empty() && id.len() <= 128 => id.trim().to_owned(),
            _ => {
                parser.invalid(
                    &format!("{prefix}.id"),
                    "expected a non-empty command id; ignoring this command",
                );
                continue;
            }
        };
        if out.iter().any(|command: &UserCommand| command.id == id) {
            parser.invalid(
                &format!("{prefix}.id"),
                format!("duplicate command id `{id}`; ignoring this command"),
            );
            continue;
        }
        let label = match table.get("label") {
            None => id.clone(),
            Some(item) => match item.as_str() {
                Some(label)
                    if !label.trim().is_empty()
                        && label.len() <= 256
                        && !label.chars().any(char::is_control) =>
                {
                    label.trim().to_owned()
                }
                _ => {
                    parser.invalid(
                        &format!("{prefix}.label"),
                        format!("expected a non-empty label; using id `{id}`"),
                    );
                    id.clone()
                }
            },
        };
        let program = match table.get("program").and_then(Item::as_str) {
            Some(program)
                if !program.trim().is_empty()
                    && program.len() <= 4096
                    && !program.chars().any(char::is_control) =>
            {
                program.to_owned()
            }
            _ => {
                parser.invalid(
                    &format!("{prefix}.program"),
                    "expected a non-empty program path; ignoring this command",
                );
                continue;
            }
        };
        let args = match table.get("args") {
            None => Vec::new(),
            Some(item) => {
                let Some(array) = item.as_array() else {
                    parser.invalid(
                        &format!("{prefix}.args"),
                        "expected an array of strings; ignoring this command",
                    );
                    continue;
                };
                let mut args = Vec::new();
                let mut invalid = false;
                for (arg_index, value) in array.iter().enumerate() {
                    match value.as_str() {
                        Some(arg)
                            if !arg.chars().any(|ch| ch == '\0') && arg.len() <= 64 * 1024 =>
                        {
                            args.push(arg.to_owned());
                        }
                        _ => {
                            parser.invalid(
                                &format!("{prefix}.args[{arg_index}]"),
                                "expected a string argument without NUL bytes; ignoring this command",
                            );
                            invalid = true;
                            break;
                        }
                    }
                }
                if invalid {
                    continue;
                }
                args
            }
        };
        let timeout_ms = match table.get("timeout_ms") {
            None => performance.command_timeout_ms,
            Some(item) => match item.as_integer() {
                Some(raw) if (1..=3_600_000).contains(&raw) => raw as u64,
                _ => {
                    parser.invalid(
                        &format!("{prefix}.timeout_ms"),
                        format!(
                            "expected an integer in 1..=3600000; using default `{}`",
                            performance.command_timeout_ms
                        ),
                    );
                    performance.command_timeout_ms
                }
            },
        };
        let max_output_bytes = match table.get("max_output_bytes") {
            None => performance.max_output_bytes,
            Some(item) => match item.as_integer() {
                Some(raw) if (1..=(1i64 << 30)).contains(&raw) => raw as u64,
                _ => {
                    parser.invalid(
                        &format!("{prefix}.max_output_bytes"),
                        format!(
                            "expected an integer in 1..=1073741824; using default `{}`",
                            performance.max_output_bytes
                        ),
                    );
                    performance.max_output_bytes
                }
            },
        };
        out.push(UserCommand {
            id,
            label,
            program,
            args,
            timeout_ms,
            max_output_bytes,
        });
    }
    out
}
