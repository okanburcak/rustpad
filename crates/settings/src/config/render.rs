//! Documented default TOML and unknown-field-preserving serialization.
//!
//! Saving always starts from the parsed original document (or the documented
//! default template for a fresh profile) and updates only known fields.  Any
//! unknown top-level keys, unknown keys inside known sections, unknown tables
//! and comments survive a compatible save.

use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, TableLike, Value};

use super::model::*;

/// Documented defaults for a fresh profile.  This template is used when the
/// first save creates the file, so users see every supported key, its default
/// and what values mean without consulting source code.
pub const DEFAULT_SETTINGS_TOML: &str = r#"# RustPad settings (schema version 1).
#
# A fresh profile enables syntax highlighting and both built-in formatters.
# Invalid values fall back to the documented defaults in memory.  A malformed
# or invalid file is left untouched on disk until you deliberately save a
# repaired copy.  Unknown future fields are preserved when this file is saved.
version = 1

[editor]
# Syntax highlighting for JSON, XML and Rust. Default: true.
syntax_highlighting = true
# Line-number gutter. Default: true.
show_line_numbers = true
# Soft-wrap long lines. Default: false.
word_wrap = false
# Tab stop width in columns (1..=16). Default: 4.
tab_size = 4
# Indent with spaces rather than a literal tab. Default: true.
insert_spaces = true
# Continue indentation on new lines. Default: true.
auto_indent = true
# Smart Home jumps to the first non-whitespace character. Default: true.
smart_home = true
# Draw whitespace markers. Default: false.
show_whitespace = false
# Highlight the current line. Default: true.
highlight_current_line = true
# Bracket matching. Default: true.
bracket_matching = true
# Trim trailing whitespace when saving. Default: false.
trim_trailing_whitespace_on_save = false
# Ensure a final newline when saving. Default: false.
ensure_final_newline = false
# Initial/manual language: auto, plain, json, xml or rust. Default: "auto".
default_language = "auto"

[appearance]
# Theme: light, dark or follow-system. Default: "follow-system".
theme = "follow-system"
# Editor font family. Default: "Monospace".
font_family = "Monospace"
# Editor font size (6..=72). Default: 13.
font_size = 13
# Show the compact toolbar. Default: true.
show_toolbar = true
# Ordered toolbar actions; an empty list hides toolbar buttons. Missing keys
# fall back to the built-in toolbar on fresh or partially migrated profiles.
toolbar_actions = ["new-tab", "open", "save", "undo", "redo", "pretty-print", "validate"]

[tools]
# Built-in JSON formatter. Default: true.
json_formatter = true
# Built-in XML formatter. Default: true.
xml_formatter = true
#
# User commands are launched only through an explicit editor action. Arguments
# are passed directly to the process API, never through a shell. Runtime and
# captured output are bounded by the limits below or per command.
# [[tools.commands]]
# id = "example"
# label = "Example"
# program = "/usr/bin/printf"
# args = ["hello"]
# timeout_ms = 10000
# max_output_bytes = 1048576

[keyboard.shortcuts]
# Per-action accelerator overrides. Actions not listed keep their base
# shortcut. An empty string disables an action's shortcut, for example:
# save = "<Control><Shift>s"

[performance]
# Files larger than this open read-only under the large-file policy. Default: 8 MiB.
large_file_threshold_bytes = 8388608
# Maximum file size read by a folder search. Default: 8 MiB.
search_max_file_bytes = 8388608
# Bounded reader/storage window (1..=4194304). Default: 64 KiB.
window_bytes = 65536
# Default user-command timeout in milliseconds. Default: 10000.
command_timeout_ms = 10000
# Default user-command captured output limit in bytes. Default: 1048576.
max_output_bytes = 1048576
# Background worker threads (1..=64). Default: 3.
max_workers = 3
# Queued background jobs (1..=1024). Default: 16.
max_pending_jobs = 16
# Shared queued-result byte budget. Default: 4 MiB.
max_queued_bytes = 4194304
"#;

/// The documented default TOML template.
pub fn documented_default_toml() -> &'static str {
    DEFAULT_SETTINGS_TOML
}

/// Parse TOML source into a mutable document.  The error is stringified so
/// callers do not depend on a particular toml_edit error type name.
pub(crate) fn parse_document(source: &str) -> Result<DocumentMut, String> {
    source
        .parse::<DocumentMut>()
        .map_err(|error| error.to_string())
}

/// Render `settings` into the documented default template, including all
/// documented comments.
pub fn settings_to_toml(settings: &Settings) -> String {
    let document = parse_document(DEFAULT_SETTINGS_TOML)
        .expect("the built-in documented defaults are valid TOML");
    apply_settings(document, settings).to_string()
}

/// Update only known fields in `document`, preserving unknown fields and
/// comments from the parsed original.
pub fn apply_settings(mut document: DocumentMut, settings: &Settings) -> DocumentMut {
    {
        let root = document.as_table_mut();

        set_u32(root, "version", settings.version);

        // [editor]
        {
            let editor = child_table(root, "editor");
            let s = &settings.editor;
            set_bool(editor, "syntax_highlighting", s.syntax_highlighting);
            set_bool(editor, "show_line_numbers", s.show_line_numbers);
            set_bool(editor, "word_wrap", s.word_wrap);
            set_usize(editor, "tab_size", s.tab_size);
            set_bool(editor, "insert_spaces", s.insert_spaces);
            set_bool(editor, "auto_indent", s.auto_indent);
            set_bool(editor, "smart_home", s.smart_home);
            set_bool(editor, "show_whitespace", s.show_whitespace);
            set_bool(editor, "highlight_current_line", s.highlight_current_line);
            set_bool(editor, "bracket_matching", s.bracket_matching);
            set_bool(
                editor,
                "trim_trailing_whitespace_on_save",
                s.trim_trailing_whitespace_on_save,
            );
            set_bool(editor, "ensure_final_newline", s.ensure_final_newline);
            set_str(editor, "default_language", &s.default_language);
        }

        // [appearance]
        {
            let appearance = child_table(root, "appearance");
            let s = &settings.appearance;
            set_str(appearance, "theme", s.theme.as_str());
            set_str(appearance, "font_family", &s.font_family);
            set_u32(appearance, "font_size", s.font_size);
            set_bool(appearance, "show_toolbar", s.show_toolbar);
            set_string_array(appearance, "toolbar_actions", &s.toolbar_actions);
        }

        // [tools] (commands are patched after the scalar keys)
        {
            if !settings.tools.user_commands.is_empty() {
                promote_tools_table(root);
            }
            let tools = child_table(root, "tools");
            let s = &settings.tools;
            set_bool(tools, "json_formatter", s.json_formatter);
            set_bool(tools, "xml_formatter", s.xml_formatter);
            set_user_commands(tools, &s.user_commands, &settings.performance);
        }

        // [keyboard.shortcuts]
        {
            let keyboard = child_table(root, "keyboard");
            let shortcuts = child_table(keyboard, "shortcuts");
            let existing: Vec<_> = shortcuts.iter().map(|(key, _)| key.to_owned()).collect();
            for key in existing {
                if !settings.keyboard.shortcuts.contains_key(&key) {
                    shortcuts.remove(&key);
                }
            }
            for (action, accelerator) in &settings.keyboard.shortcuts {
                set_str(shortcuts, action, accelerator);
            }
        }

        // [performance]
        {
            let performance = child_table(root, "performance");
            let s = &settings.performance;
            set_u64(
                performance,
                "large_file_threshold_bytes",
                s.large_file_threshold_bytes,
            );
            set_u64(
                performance,
                "search_max_file_bytes",
                s.search_max_file_bytes,
            );
            set_u64(performance, "window_bytes", s.window_bytes);
            set_u64(performance, "command_timeout_ms", s.command_timeout_ms);
            set_u64(performance, "max_output_bytes", s.max_output_bytes);
            set_usize(performance, "max_workers", s.max_workers);
            set_usize(performance, "max_pending_jobs", s.max_pending_jobs);
            set_u64(performance, "max_queued_bytes", s.max_queued_bytes);
        }
    }
    document
}

/// Keep standard and inline tables in their original representation when editing.
fn child_table<'a>(parent: &'a mut dyn TableLike, key: &str) -> &'a mut dyn TableLike {
    if !parent.get(key).is_some_and(Item::is_table_like) {
        parent.insert(key, Item::Table(Table::new()));
    }
    parent
        .get_mut(key)
        .and_then(Item::as_table_like_mut)
        .expect("the settings section is a table")
}

// A user-command array of tables needs a standard tools table. Convert
// only that section and carry its existing entries and comments with it.
fn promote_tools_table(root: &mut Table) {
    let Some(inline) = root.get("tools").and_then(Item::as_inline_table) else {
        return;
    };
    let mut expanded = inline.clone().into_table();
    *expanded.decor_mut() = inline.decor().clone();
    if let Some(prefix) = root.key("tools").and_then(|key| key.leaf_decor().prefix()) {
        expanded.decor_mut().set_prefix(prefix.clone());
    }
    root.insert("tools", Item::Table(expanded));
}

fn write_value(table: &mut dyn TableLike, key: &str, value: Value) {
    if let Some(Item::Value(existing)) = table.get_mut(key) {
        replace_value_preserving_decor(existing, value);
    } else {
        table.insert(key, Item::Value(value));
    }
}

fn replace_value_preserving_decor(existing: &mut Value, new_value: Value) {
    let decor = existing.decor().clone();
    *existing = new_value;
    *existing.decor_mut() = decor;
}

fn set_bool(table: &mut dyn TableLike, key: &str, new_value: bool) {
    if table.get(key).and_then(Item::as_bool) == Some(new_value) {
        return;
    }
    write_value(table, key, Value::from(new_value));
}

fn set_str(table: &mut dyn TableLike, key: &str, new_value: &str) {
    if table.get(key).and_then(Item::as_str) == Some(new_value) {
        return;
    }
    write_value(table, key, Value::from(new_value));
}

fn set_int(table: &mut dyn TableLike, key: &str, new_value: i64) {
    if table.get(key).and_then(Item::as_integer) == Some(new_value) {
        return;
    }
    write_value(table, key, Value::from(new_value));
}

fn set_u32(table: &mut dyn TableLike, key: &str, new_value: u32) {
    set_int(table, key, i64::from(new_value));
}

fn set_u64(table: &mut dyn TableLike, key: &str, new_value: u64) {
    set_int(table, key, new_value.min(i64::MAX as u64) as i64);
}

fn set_usize(table: &mut dyn TableLike, key: &str, new_value: usize) {
    set_int(table, key, new_value.min(i64::MAX as usize) as i64);
}

fn set_string_array(table: &mut dyn TableLike, key: &str, values: &[String]) {
    if item_array_matches(table.get(key).and_then(Item::as_array), values) {
        return;
    }
    let mut array = Array::new();
    for item in values {
        array.push(Value::from(item.as_str()));
    }
    write_value(table, key, Value::Array(array));
}

fn item_array_matches(array: Option<&Array>, values: &[String]) -> bool {
    let Some(array) = array else {
        return false;
    };
    if array.len() != values.len() {
        return false;
    }
    array
        .iter()
        .zip(values.iter())
        .all(|(stored, wanted)| stored.as_str() == Some(wanted.as_str()))
}

fn item_section_array_matches(item: &Item, values: &[String]) -> bool {
    item_array_matches(item.as_array(), values)
}

fn set_user_commands(
    tools: &mut dyn TableLike,
    commands: &[UserCommand],
    defaults: &PerformanceSettings,
) {
    if tools.contains_key("commands") {
        if commands_match(tools, commands, defaults) {
            return;
        }
    } else if commands.is_empty() {
        return;
    }

    if commands.is_empty() {
        tools.remove("commands");
        return;
    }

    let existing = tools.get("commands").and_then(Item::as_array_of_tables);
    let position = existing.and_then(|rows| rows.iter().next()?.position());
    let mut array = ArrayOfTables::new();
    for command in commands {
        let saved = existing.and_then(|rows| {
            rows.iter()
                .find(|row| row.get("id").and_then(Item::as_str) == Some(command.id.as_str()))
        });
        let mut table = saved.cloned().unwrap_or_default();
        set_str(&mut table, "id", &command.id);
        set_str(&mut table, "label", &command.label);
        set_str(&mut table, "program", &command.program);
        set_string_array(&mut table, "args", &command.args);
        set_u64(&mut table, "timeout_ms", command.timeout_ms);
        set_u64(&mut table, "max_output_bytes", command.max_output_bytes);
        if let Some(position) = position {
            place_command_tables(&mut table, position);
        }
        array.push(table);
    }
    tools.insert("commands", Item::ArrayOfTables(array));
}

// toml_edit sorts parsed tables by their original document position. Group
// each command with its nested tables at the old array position so a reorder
// keeps both the new order and each command's unknown fields.
fn place_command_tables(table: &mut Table, position: usize) {
    table.set_position(position);
    for (_, item) in table.iter_mut() {
        match item {
            Item::Table(child) => place_command_tables(child, position),
            Item::ArrayOfTables(children) => {
                for child in children.iter_mut() {
                    place_command_tables(child, position);
                }
            }
            _ => {}
        }
    }
}

fn commands_match(
    tools: &dyn TableLike,
    commands: &[UserCommand],
    defaults: &PerformanceSettings,
) -> bool {
    match tools.get("commands") {
        Some(Item::ArrayOfTables(array)) => {
            array.len() == commands.len()
                && array
                    .iter()
                    .zip(commands.iter())
                    .all(|(table, command)| command_table_matches(table, command, defaults))
        }
        Some(Item::Value(Value::Array(array))) => commands.is_empty() && array.is_empty(),
        _ => false,
    }
}

fn command_table_matches(
    table: &Table,
    command: &UserCommand,
    defaults: &PerformanceSettings,
) -> bool {
    if table.get("id").and_then(Item::as_str) != Some(command.id.as_str()) {
        return false;
    }
    match table.get("label") {
        None => {
            if command.label != command.id {
                return false;
            }
        }
        Some(item) if item.as_str() == Some(command.label.as_str()) => {}
        _ => return false,
    }
    if table.get("program").and_then(Item::as_str) != Some(command.program.as_str()) {
        return false;
    }
    match table.get("args") {
        None => {
            if !command.args.is_empty() {
                return false;
            }
        }
        Some(item) if item_section_array_matches(item, &command.args) => {}
        _ => return false,
    }
    match table.get("timeout_ms") {
        None => {
            if command.timeout_ms != defaults.command_timeout_ms {
                return false;
            }
        }
        Some(item) if item.as_integer() == Some(command.timeout_ms as i64) => {}
        _ => return false,
    }
    match table.get("max_output_bytes") {
        None => {
            if command.max_output_bytes != defaults.max_output_bytes {
                return false;
            }
        }
        Some(item) if item.as_integer() == Some(command.max_output_bytes as i64) => {}
        _ => return false,
    }
    true
}
