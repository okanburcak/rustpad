//! Indentation and language-aware comment actions.
//!
//! Provides smart newline, indent, outdent and toggle-comment operations that
//! work on the focused SourceEngine through the EditorEngine trait and expose
//! action descriptors the shell can bind.
//!
//! ## Supported languages and their comment syntax
//!
//! | Language | Line comment | Block comment open | Block comment close |
//! |----------|-------------|-------------------|-------------------|
//! | Rust     | `//`       | `/*`              | `*/`              |
//! | SQL      | `--`       | `/*`              | `*/`              |
//! | XML      | —          | `<!--`            | `-->`             |
//! | JSON     | —          | —                 | —                 |
//! | Plain    | —          | —                 | —                 |
//!
//! Actions that are unsupported for the current language (e.g. toggle comment
//! in JSON) are clearly rejected.

use sourceview5::prelude::*;

/// Comment syntax for a language.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommentSyntax {
    /// Line comment prefix (e.g. "//", "--"). None if the language has no line
    /// comments.
    pub line: Option<&'static str>,
    /// Block comment open delimiter (e.g. "/*", "<!--"). None if unavailable.
    pub block_open: Option<&'static str>,
    /// Block comment close delimiter (e.g. "*/", "-->"). None if unavailable.
    pub block_close: Option<&'static str>,
}

impl CommentSyntax {
    pub fn none() -> Self {
        Self {
            line: None,
            block_open: None,
            block_close: None,
        }
    }
}

/// Resolve comment syntax from the GtkSourceView language ID string attached
/// to the buffer. This covers languages beyond the contracts::Language enum
/// (e.g. SQL, which is known to GtkSourceView but not in the contracts).
pub fn comment_syntax_from_source_id(source_id: Option<&str>) -> CommentSyntax {
    match source_id {
        Some("rust") => CommentSyntax {
            line: Some("//"),
            block_open: Some("/*"),
            block_close: Some("*/"),
        },
        Some("sql") => CommentSyntax {
            line: Some("--"),
            block_open: Some("/*"),
            block_close: Some("*/"),
        },
        Some("xml") => CommentSyntax {
            line: None,
            block_open: Some("<!--"),
            block_close: Some("-->"),
        },
        _ => CommentSyntax::none(),
    }
}

/// Extract the GtkSourceView language ID from a buffer.
pub fn buffer_source_id(buffer: &sourceview5::Buffer) -> Option<String> {
    buffer.language().map(|lang| lang.id().to_string())
}

/// Action descriptors for indentation and comment commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndentActionDescriptor {
    pub action: &'static str,
    pub label: &'static str,
    pub accelerator: &'static str,
}

/// All indent-related action descriptors.
pub fn indent_action_descriptors() -> [IndentActionDescriptor; 4] {
    [
        IndentActionDescriptor {
            action: "indent",
            label: "Indent",
            accelerator: "<Control>bracketright",
        },
        IndentActionDescriptor {
            action: "outdent",
            label: "Outdent",
            accelerator: "<Control>bracketleft",
        },
        IndentActionDescriptor {
            action: "toggle-comment",
            label: "Toggle Comment",
            accelerator: "<Control>slash",
        },
        IndentActionDescriptor {
            action: "smart-newline",
            label: "Smart Newline",
            accelerator: "Return",
        },
    ]
}

// ---------------------------------------------------------------------------
// Public operations
// ---------------------------------------------------------------------------

/// Indent the current selection or the line at the cursor.
///
/// Inserts one level of indentation (tab or the configured number of spaces).
/// When text is selected, each line in the selection gets an indentation level
/// added. The selection is preserved.
pub fn indent(
    buffer: &sourceview5::Buffer,
    tab_width: usize,
    use_spaces: bool,
) -> Result<(), &'static str> {
    let indent_str = if use_spaces {
        " ".repeat(tab_width)
    } else {
        "\t".to_string()
    };

    let (sel_start, sel_end) = selection_or_cursor(buffer);

    let text = buffer_text(buffer);
    let start_byte = byte_offset(&text, &sel_start).unwrap_or(0);
    let end_byte = byte_offset(&text, &sel_end).unwrap_or(text.len());

    if start_byte == end_byte {
        // Collapsed cursor: insert indent at cursor position.
        buffer.begin_user_action();
        let mut iter = buffer.iter_at_offset(sel_start.offset());
        buffer.insert(&mut iter, &indent_str);
        buffer.end_user_action();
        return Ok(());
    }

    // Selection: indent every line the selection touches.
    let line_start = text[..start_byte]
        .rfind('\n')
        .map(|pos| pos + 1)
        .unwrap_or(0);
    let line_end = text[end_byte..]
        .find('\n')
        .map(|pos| end_byte + pos + 1)
        .unwrap_or(text.len());

    let range_text = &text[line_start..line_end];
    let indented = indent_lines(range_text, &indent_str);

    let old_char_start = char_offset(&text, line_start).unwrap_or(0);
    let old_char_end = char_offset(&text, line_end).unwrap_or(text.len() as i32);

    buffer.begin_user_action();
    let mut start_iter = buffer.iter_at_offset(old_char_start);
    let mut end_iter = buffer.iter_at_offset(old_char_end);
    buffer.delete(&mut start_iter, &mut end_iter);
    buffer.insert(&mut start_iter, &indented);
    buffer.end_user_action();

    // Restore the selection: its start moves by one indent (its line was
    // indented) and its end by one indent per line starting before it.
    let indented_lines = 1 + text.as_bytes()[line_start..end_byte - 1]
        .iter()
        .filter(|&&b| b == b'\n')
        .count();
    let new_text = buffer_text(buffer);
    let new_sel_start = start_byte + indent_str.len();
    let new_sel_end = end_byte + indent_str.len() * indented_lines;
    if let (Some(start), Some(end)) = (
        char_offset(&new_text, new_sel_start),
        char_offset(&new_text, new_sel_end),
    ) {
        buffer.select_range(&buffer.iter_at_offset(start), &buffer.iter_at_offset(end));
    }

    Ok(())
}

/// Outdent the current selection or line at the cursor.
///
/// Removes one level of indentation (tab or configured number of spaces) from
/// each line in the selection.
pub fn outdent(
    buffer: &sourceview5::Buffer,
    tab_width: usize,
    use_spaces: bool,
) -> Result<(), &'static str> {
    let (sel_start, sel_end) = selection_or_cursor(buffer);
    let had_selection = sel_start.offset() != sel_end.offset();
    let text = buffer_text(buffer);
    let start_byte = byte_offset(&text, &sel_start).unwrap_or(0);
    let end_byte = byte_offset(&text, &sel_end).unwrap_or(text.len());

    let line_start = text[..start_byte]
        .rfind('\n')
        .map(|pos| pos + 1)
        .unwrap_or(0);
    let line_end = text[end_byte..]
        .find('\n')
        .map(|pos| end_byte + pos + 1)
        .unwrap_or(text.len());

    let range_text = &text[line_start..line_end];
    let outdented = outdent_lines(range_text, tab_width, use_spaces);
    if outdented == range_text {
        // Nothing to remove: no edit and no empty undo step.
        return Ok(());
    }

    let old_char_start = char_offset(&text, line_start).unwrap_or(0);
    let old_char_end = char_offset(&text, line_end).unwrap_or(text.len() as i32);

    buffer.begin_user_action();
    let mut start_iter = buffer.iter_at_offset(old_char_start);
    let mut end_iter = buffer.iter_at_offset(old_char_end);
    buffer.delete(&mut start_iter, &mut end_iter);
    buffer.insert(&mut start_iter, &outdented);
    buffer.end_user_action();

    if had_selection {
        // Keep the outdented lines selected.
        let inserted = outdented.chars().count() as i32;
        buffer.select_range(
            &buffer.iter_at_offset(old_char_start),
            &buffer.iter_at_offset(old_char_start + inserted),
        );
    }

    Ok(())
}

/// Toggle comment on the current selection or line.
///
/// Returns `Err` with a descriptive message when the action is unsupported
/// for the current language (e.g. JSON or plain text).
pub fn toggle_comment(
    buffer: &sourceview5::Buffer,
    language_source_id: Option<&str>,
) -> Result<(), &'static str> {
    let syntax = comment_syntax_from_source_id(language_source_id);
    if syntax.line.is_none() && syntax.block_open.is_none() {
        return Err("Comments are not supported for the current language");
    }

    let (sel_start, sel_end) = selection_or_cursor(buffer);
    let text = buffer_text(buffer);
    let start_byte = byte_offset(&text, &sel_start).unwrap_or(0);
    let end_byte = byte_offset(&text, &sel_end).unwrap_or(text.len());

    if start_byte == end_byte {
        // Collapsed cursor on a single line.
        let line_start = text[..start_byte]
            .rfind('\n')
            .map(|pos| pos + 1)
            .unwrap_or(0);
        let line_end = content_end(&text, line_start, start_byte);
        let line = &text[line_start..line_end];
        toggle_single_line(buffer, &text, line_start, line_end, line, &syntax, false)
    } else {
        // Multi-character selection.
        let line_start = text[..start_byte]
            .rfind('\n')
            .map(|pos| pos + 1)
            .unwrap_or(0);
        let line_end = text[end_byte..]
            .find('\n')
            .map(|pos| end_byte + pos + 1)
            .unwrap_or(text.len());

        let line_count = text[start_byte..end_byte].lines().count();

        if line_count <= 1 {
            // Single physical line: toggle line comment. The line's own
            // newline stays outside the replaced range.
            let line_end = content_end(&text, line_start, start_byte);
            let the_line = &text[line_start..line_end];
            toggle_single_line(buffer, &text, line_start, line_end, the_line, &syntax, true)
        } else if syntax.block_open.is_some() {
            // Multi-line: use block comment (round-trip safe).
            toggle_block_comment(buffer, &text, start_byte, end_byte, &syntax)
        } else if syntax.line.is_some() {
            // Multi-line with line comments: toggle each line.
            toggle_lines_range(buffer, &text, line_start, line_end, &syntax)
        } else {
            Err("No comment syntax available for multi-line selection")
        }
    }
}

/// Insert a newline and auto-indent to match the indentation of the current
/// line. When the cursor follows `{`, `(`, or `[`, an extra indentation level
/// is added along with a closing bracket on a new line (smart brace).
pub fn smart_newline(
    buffer: &sourceview5::Buffer,
    tab_width: usize,
    use_spaces: bool,
    _language_source_id: Option<&str>,
) -> Result<(), &'static str> {
    let cursor_offset = buffer.cursor_position();
    let text = buffer_text(buffer);
    let byte_offset = byte_offset(&text, &buffer.iter_at_offset(cursor_offset)).unwrap_or(0);

    // Find the indentation of the current line.
    let line_start = text[..byte_offset]
        .rfind('\n')
        .map(|pos| pos + 1)
        .unwrap_or(0);
    let indent_end = text[line_start..byte_offset]
        .find(|c: char| c != ' ' && c != '\t')
        .map(|pos| line_start + pos)
        .unwrap_or(byte_offset);
    let indent = &text[line_start..indent_end];

    // Check if the cursor is right after an opening bracket.
    let after_opener = if byte_offset > 0 {
        let prev_char = text.as_bytes()[byte_offset - 1] as char;
        matches!(prev_char, '{' | '(' | '[')
    } else {
        false
    };

    let extra_indent = if use_spaces {
        " ".repeat(tab_width)
    } else {
        "\t".to_string()
    };

    let close_bracket = if after_opener && byte_offset > 0 {
        match text.as_bytes()[byte_offset - 1] as char {
            '{' => "}",
            '(' => ")",
            '[' => "]",
            _ => "",
        }
    } else {
        ""
    };

    buffer.begin_user_action();

    let mut iter = buffer.iter_at_offset(cursor_offset);
    let insertion = if after_opener {
        format!("\n{indent}{extra_indent}\n{indent}{close_bracket}")
    } else {
        format!("\n{indent}")
    };
    buffer.insert(&mut iter, &insertion);

    if after_opener {
        // Place cursor on the indented middle line.
        let mid_offset = cursor_offset + 1 + indent.len() as i32 + extra_indent.len() as i32;
        let cursor_iter = buffer.iter_at_offset(mid_offset);
        buffer.place_cursor(&cursor_iter);
    } else {
        // Caret goes after the new line's indent.
        let after = cursor_offset + insertion.chars().count() as i32;
        buffer.place_cursor(&buffer.iter_at_offset(after));
    }

    buffer.end_user_action();
    Ok(())
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn buffer_text(buffer: &sourceview5::Buffer) -> String {
    buffer
        .text(&buffer.start_iter(), &buffer.end_iter(), true)
        .to_string()
}

fn byte_offset(text: &str, iter: &gtk::TextIter) -> Option<usize> {
    rustpad_contracts::char_to_byte(text, usize::try_from(iter.offset()).ok()?)
}

fn char_offset(text: &str, byte: usize) -> Option<i32> {
    rustpad_contracts::byte_to_char(text, byte).and_then(|chars| i32::try_from(chars).ok())
}

/// End of the content of the line starting at `line_start` that contains
/// byte `from`, excluding its LF or CRLF ending.
fn content_end(text: &str, line_start: usize, from: usize) -> usize {
    let end = text[from..]
        .find('\n')
        .map(|pos| from + pos)
        .unwrap_or(text.len());
    if end > line_start && text[..end].ends_with('\r') {
        end - 1
    } else {
        end
    }
}

/// Split a line produced by `split_inclusive('\n')` into its content and its
/// original line ending (`"\r\n"`, `"\n"` or `""`).
fn split_ending(piece: &str) -> (&str, &str) {
    if let Some(content) = piece.strip_suffix("\r\n") {
        (content, "\r\n")
    } else if let Some(content) = piece.strip_suffix('\n') {
        (content, "\n")
    } else {
        (piece, "")
    }
}

/// Indent every line in `text` by prepending `indent_str`. Line endings
/// (LF or CRLF) are kept byte for byte.
fn indent_lines(text: &str, indent_str: &str) -> String {
    let mut result = String::with_capacity(text.len() + indent_str.len() * 4);
    for piece in text.split_inclusive('\n') {
        result.push_str(indent_str);
        result.push_str(piece);
    }
    result
}

/// Remove one level of indentation from each line, keeping line endings.
fn outdent_lines(text: &str, tab_width: usize, use_spaces: bool) -> String {
    let mut result = String::with_capacity(text.len());
    for piece in text.split_inclusive('\n') {
        let (line, ending) = split_ending(piece);
        result.push_str(strip_one_indent(line, tab_width, use_spaces));
        result.push_str(ending);
    }
    result
}

/// Strip one indentation level from the start of a line.
fn strip_one_indent(line: &str, tab_width: usize, use_spaces: bool) -> &str {
    if use_spaces {
        let leading_spaces = line.len() - line.trim_start_matches(' ').len();
        let to_remove = tab_width.min(leading_spaces);
        &line[to_remove..]
    } else {
        line.strip_prefix('\t').unwrap_or(line)
    }
}

/// Toggle comment on a single line.
fn toggle_single_line(
    buffer: &sourceview5::Buffer,
    text: &str,
    line_start: usize,
    line_end: usize,
    line: &str,
    syntax: &CommentSyntax,
    select_result: bool,
) -> Result<(), &'static str> {
    let trimmed = line.trim();

    // Try line-comment uncomment first.
    if let Some(prefix) = syntax.line {
        let trimmed_prefix = prefix.trim();
        // Check "prefix " (with space) and "prefix" (no space)
        let with_space = format!("{} ", trimmed_prefix);
        if trimmed.starts_with(&with_space) || trimmed.starts_with(trimmed_prefix) {
            // Already commented: uncomment.
            let indent = &line[..line.len() - trimmed.len()];
            let rest = if trimmed.starts_with(&with_space) {
                &trimmed[with_space.len()..]
            } else {
                &trimmed[trimmed_prefix.len()..]
            };
            let replacement = format!("{indent}{}", rest.trim_start());
            return replace_line(
                buffer,
                text,
                line_start,
                line_end,
                &replacement,
                select_result,
            );
        }
    }

    // Check for block comment wrapping on a single line.
    if let (Some(open), Some(close)) = (syntax.block_open, syntax.block_close) {
        if trimmed.starts_with(open) && trimmed.ends_with(close) {
            let inner = trimmed[open.len()..trimmed.len() - close.len()].trim();
            let indent = &line[..line.len() - trimmed.len()];
            let replacement = format!("{indent}{inner}");
            return replace_line(
                buffer,
                text,
                line_start,
                line_end,
                &replacement,
                select_result,
            );
        }
    }

    // Not commented: comment it.
    if let Some(prefix) = syntax.line {
        let indent = &line[..line.len() - trimmed.len()];
        let replacement = format!("{indent}{prefix} {trimmed}");
        replace_line(
            buffer,
            text,
            line_start,
            line_end,
            &replacement,
            select_result,
        )
    } else if let (Some(open), Some(close)) = (syntax.block_open, syntax.block_close) {
        let indent = &line[..line.len() - trimmed.len()];
        let replacement = format!("{indent}{open} {trimmed} {close}");
        replace_line(
            buffer,
            text,
            line_start,
            line_end,
            &replacement,
            select_result,
        )
    } else {
        Err("No comment syntax available for this language")
    }
}

/// Toggle line comments on a range spanning multiple lines.
fn toggle_lines_range(
    buffer: &sourceview5::Buffer,
    text: &str,
    range_start: usize,
    range_end: usize,
    syntax: &CommentSyntax,
) -> Result<(), &'static str> {
    let prefix = syntax.line.ok_or("No line comment syntax")?;
    let lines_text = &text[range_start..range_end];
    let lines: Vec<&str> = lines_text.lines().collect();
    if lines.is_empty() {
        return Ok(());
    }
    let trimmed_prefix = prefix.trim();
    let non_empty: Vec<&&str> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.is_empty() {
        // All blank lines: comment them.
        return toggle_lines_comment(buffer, text, range_start, range_end, prefix);
    }
    let all_commented = non_empty
        .iter()
        .all(|l| l.trim().starts_with(trimmed_prefix));

    if all_commented {
        // Uncomment every non-empty line, keeping line endings.
        let mut result = String::new();
        for piece in lines_text.split_inclusive('\n') {
            let (line, ending) = split_ending(piece);
            let trimmed = line.trim_start();
            let indent = &line[..line.len() - trimmed.len()];
            if let Some(rest) = trimmed.strip_prefix(trimmed_prefix) {
                result.push_str(indent);
                result.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            } else {
                result.push_str(line);
            }
            result.push_str(ending);
        }
        replace_range(buffer, text, range_start, range_end, &result)
    } else {
        toggle_lines_comment(buffer, text, range_start, range_end, prefix)
    }
}

/// Comment every non-empty line in the range with a line comment prefix.
fn toggle_lines_comment(
    buffer: &sourceview5::Buffer,
    text: &str,
    range_start: usize,
    range_end: usize,
    prefix: &str,
) -> Result<(), &'static str> {
    let lines_text = &text[range_start..range_end];
    let mut result = String::new();
    for piece in lines_text.split_inclusive('\n') {
        let (line, ending) = split_ending(piece);
        let trimmed = line.trim_start();
        if trimmed.trim().is_empty() {
            result.push_str(line);
        } else {
            let indent = &line[..line.len() - trimmed.len()];
            result.push_str(indent);
            result.push_str(prefix);
            result.push(' ');
            result.push_str(trimmed);
        }
        result.push_str(ending);
    }
    replace_range(buffer, text, range_start, range_end, &result)
}

/// Toggle block comment wrapping on a multi-line selection.
fn toggle_block_comment(
    buffer: &sourceview5::Buffer,
    text: &str,
    start_byte: usize,
    end_byte: usize,
    syntax: &CommentSyntax,
) -> Result<(), &'static str> {
    let open = syntax.block_open.ok_or("No block comment syntax")?;
    let close = syntax.block_close.ok_or("No block comment syntax")?;
    let selected = &text[start_byte..end_byte];
    let trimmed = selected.trim();

    // Check if already block-commented.
    if trimmed.starts_with(open) && trimmed.ends_with(close) {
        let inner = trimmed[open.len()..trimmed.len() - close.len()].trim();
        let first_non_ws = selected.find(|c: char| !c.is_whitespace()).unwrap_or(0);
        let last_content = selected
            .rfind(|c: char| !c.is_whitespace())
            .map(|p| p + 1)
            .unwrap_or(selected.len());
        let leading = &selected[..first_non_ws];
        let trailing = &selected[last_content..];
        let replacement = format!("{leading}{inner}{trailing}");
        replace_range(buffer, text, start_byte, end_byte, &replacement)
    } else {
        let replacement = format!("{open} {selected} {close}");
        replace_range(buffer, text, start_byte, end_byte, &replacement)
    }
}

/// Replace a single line in the buffer (one undo step). With
/// `select_result` the replacement is selected afterwards; otherwise the
/// caret stays on the line.
fn replace_line(
    buffer: &sourceview5::Buffer,
    text: &str,
    line_start: usize,
    line_end: usize,
    replacement: &str,
    select_result: bool,
) -> Result<(), &'static str> {
    replace_chars(
        buffer,
        text,
        line_start,
        line_end,
        replacement,
        select_result,
    )
}

/// Replace a selected byte range in the buffer (one undo step) and keep the
/// replacement selected, so toggling again round-trips.
fn replace_range(
    buffer: &sourceview5::Buffer,
    text: &str,
    start_byte: usize,
    end_byte: usize,
    replacement: &str,
) -> Result<(), &'static str> {
    replace_chars(buffer, text, start_byte, end_byte, replacement, true)
}

fn replace_chars(
    buffer: &sourceview5::Buffer,
    text: &str,
    start_byte: usize,
    end_byte: usize,
    replacement: &str,
    select_result: bool,
) -> Result<(), &'static str> {
    let start = char_offset(text, start_byte).ok_or("Range is not on a character boundary")?;
    let end = char_offset(text, end_byte).ok_or("Range is not on a character boundary")?;
    let mut start_iter = buffer.iter_at_offset(start);
    let mut end_iter = buffer.iter_at_offset(end);
    buffer.begin_user_action();
    buffer.delete(&mut start_iter, &mut end_iter);
    buffer.insert(&mut start_iter, replacement);
    buffer.end_user_action();
    if select_result {
        let inserted = replacement.chars().count() as i32;
        buffer.select_range(
            &buffer.iter_at_offset(start),
            &buffer.iter_at_offset(start + inserted),
        );
    }
    Ok(())
}

/// The selection bounds, or the caret twice when nothing is selected
/// (`selection_bounds` returns `None` for a collapsed caret).
fn selection_or_cursor(buffer: &sourceview5::Buffer) -> (gtk::TextIter, gtk::TextIter) {
    buffer.selection_bounds().unwrap_or_else(|| {
        let cursor = buffer.iter_at_mark(&buffer.get_insert());
        (cursor.clone(), cursor)
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gtk_thread;

    fn setup_buffer(text: &str) -> (sourceview5::Buffer, String) {
        let buffer = sourceview5::Buffer::new(None);
        buffer.set_text(text);
        buffer.set_enable_undo(true);
        let text = buffer_text(&buffer);
        (buffer, text)
    }

    fn cursor_text(buffer: &sourceview5::Buffer) -> String {
        buffer_text(buffer)
    }

    /// Set the buffer's language for comment tests.
    fn set_language(buffer: &sourceview5::Buffer, source_id: &str) {
        let manager = sourceview5::LanguageManager::default();
        if let Some(lang) = manager.language(source_id) {
            buffer.set_language(Some(&lang));
        }
    }

    // ------------------------------------------------------------------
    // t028: indent (tab and spaces, cursor and selection)
    // ------------------------------------------------------------------

    #[test]
    fn t028_indent_adds_tab_at_cursor() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("hello\nworld");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            indent(&buffer, 4, false).unwrap();
            assert_eq!(cursor_text(&buffer), "\thello\nworld");
        });
    }

    #[test]
    fn t028_indent_spaces_at_cursor() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("hello\nworld");
            buffer.place_cursor(&buffer.iter_at_offset(6));
            indent(&buffer, 4, true).unwrap();
            assert_eq!(cursor_text(&buffer), "hello\n    world");
        });
    }

    #[test]
    fn t028_indent_selection_indents_each_line() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("a\nb\nc\nd");
            let start = buffer.iter_at_offset(2);
            let end = buffer.iter_at_offset(5);
            buffer.select_range(&start, &end);
            indent(&buffer, 2, true).unwrap();
            let text = cursor_text(&buffer);
            // "b\nc" should become "  b\n  c" in the output "a\n  b\n  c\nd"
            assert!(text.contains("  b"), "expected indented b: {text:?}");
            assert!(text.contains("  c"), "expected indented c: {text:?}");
        });
    }

    // ------------------------------------------------------------------
    // t028: outdent
    // ------------------------------------------------------------------

    #[test]
    fn t028_outdent_removes_tab() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("\thello\nworld");
            buffer.place_cursor(&buffer.iter_at_offset(1));
            outdent(&buffer, 4, false).unwrap();
            assert_eq!(cursor_text(&buffer), "hello\nworld");
        });
    }

    #[test]
    fn t028_outdent_removes_spaces() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("    hello\nworld");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            outdent(&buffer, 4, true).unwrap();
            assert_eq!(cursor_text(&buffer), "hello\nworld");
        });
    }

    #[test]
    fn t028_outdent_no_change_when_no_indent() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("hello\nworld");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            outdent(&buffer, 4, true).unwrap();
            assert_eq!(cursor_text(&buffer), "hello\nworld");
        });
    }

    #[test]
    fn t028_outdent_partial_spaces() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("  hello");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            outdent(&buffer, 4, true).unwrap();
            assert_eq!(cursor_text(&buffer), "hello");
        });
    }

    #[test]
    fn t028_outdent_with_selection() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("    a\n    b\n    c");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(19);
            buffer.select_range(&start, &end);
            outdent(&buffer, 4, true).unwrap();
            let text = cursor_text(&buffer);
            assert_eq!(text, "a\nb\nc");
        });
    }

    // ------------------------------------------------------------------
    // t028: toggle comment – errors for unsupported languages
    // ------------------------------------------------------------------

    #[test]
    fn t028_toggle_comment_json_returns_error() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("hello");
            set_language(&buffer, "json");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            let err = toggle_comment(&buffer, Some("json")).unwrap_err();
            assert_eq!(err, "Comments are not supported for the current language");
        });
    }

    #[test]
    fn t028_toggle_comment_plain_text_returns_error() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("hello");
            let err = toggle_comment(&buffer, None).unwrap_err();
            assert_eq!(err, "Comments are not supported for the current language");
        });
    }

    // ------------------------------------------------------------------
    // t028: toggle comment – Rust
    // ------------------------------------------------------------------

    #[test]
    fn t028_toggle_comment_rust_line_add() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("let x = 1;");
            set_language(&buffer, "rust");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(10);
            buffer.select_range(&start, &end);
            toggle_comment(&buffer, Some("rust")).unwrap();
            let text = cursor_text(&buffer);
            assert!(text.contains("//"), "Expected line comment: {text:?}");
        });
    }

    #[test]
    fn t028_toggle_comment_rust_line_remove() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("// hello world");
            set_language(&buffer, "rust");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(14);
            buffer.select_range(&start, &end);
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), "hello world");
        });
    }

    #[test]
    fn t028_toggle_comment_rust_block_add() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("fn main() {\n    let x = 1;\n}");
            set_language(&buffer, "rust");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(26); // "fn main() {\n    let x = 1;\n}"
            buffer.select_range(&start, &end);
            toggle_comment(&buffer, Some("rust")).unwrap();
            let text = cursor_text(&buffer);
            assert!(text.contains("/*"), "Expected block comment open: {text:?}");
        });
    }

    #[test]
    fn t028_toggle_comment_rust_block_remove() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("/* fn main() {} */");
            set_language(&buffer, "rust");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(18);
            buffer.select_range(&start, &end);
            toggle_comment(&buffer, Some("rust")).unwrap();
            let text = cursor_text(&buffer);
            assert_eq!(text, "fn main() {}");
        });
    }

    // ------------------------------------------------------------------
    // t028: toggle comment – SQL
    // ------------------------------------------------------------------

    #[test]
    fn t028_toggle_comment_sql_line_add() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("SELECT * FROM users");
            set_language(&buffer, "sql");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(19);
            buffer.select_range(&start, &end);
            toggle_comment(&buffer, Some("sql")).unwrap();
            let text = cursor_text(&buffer);
            assert!(text.contains("--"), "Expected SQL comment: {text:?}");
        });
    }

    #[test]
    fn t028_toggle_comment_sql_line_remove() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("-- SELECT * FROM users");
            set_language(&buffer, "sql");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(22);
            buffer.select_range(&start, &end);
            toggle_comment(&buffer, Some("sql")).unwrap();
            assert_eq!(cursor_text(&buffer), "SELECT * FROM users");
        });
    }

    #[test]
    fn t028_toggle_comment_sql_block_add() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("SELECT a\nFROM b");
            set_language(&buffer, "sql");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(15);
            buffer.select_range(&start, &end);
            toggle_comment(&buffer, Some("sql")).unwrap();
            let text = cursor_text(&buffer);
            assert!(text.contains("/*"), "Expected SQL block: {text:?}");
        });
    }

    // ------------------------------------------------------------------
    // t028: toggle comment – XML
    // ------------------------------------------------------------------

    #[test]
    fn t028_toggle_comment_xml_block_add() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("<root><child/></root>");
            set_language(&buffer, "xml");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(20);
            buffer.select_range(&start, &end);
            toggle_comment(&buffer, Some("xml")).unwrap();
            let text = cursor_text(&buffer);
            assert!(text.contains("<!--"), "Expected XML comment: {text:?}");
            assert!(text.contains("-->"), "Expected XML close: {text:?}");
        });
    }

    #[test]
    fn t028_toggle_comment_xml_block_remove() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("<!-- <root/> -->");
            set_language(&buffer, "xml");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(18);
            buffer.select_range(&start, &end);
            toggle_comment(&buffer, Some("xml")).unwrap();
            let text = cursor_text(&buffer);
            assert!(
                !text.contains("<!--"),
                "Comment should be removed: {text:?}"
            );
        });
    }

    // ------------------------------------------------------------------
    // t028: smart newline
    // ------------------------------------------------------------------

    #[test]
    fn t028_smart_newline_matches_indent() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("    hello");
            let end = buffer.iter_at_offset(9);
            buffer.place_cursor(&end);
            smart_newline(&buffer, 4, true, None).unwrap();
            let text = cursor_text(&buffer);
            // The new line repeats the current line's four-space indent.
            assert_eq!(text, "    hello\n    ", "Should preserve indent: {text:?}");
            assert_eq!(buffer.cursor_position(), 14, "caret after the indent");
        });
    }

    #[test]
    fn t028_smart_newline_brace_indent() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("fn main() {");
            set_language(&buffer, "rust");
            let end = buffer.iter_at_offset(11);
            buffer.place_cursor(&end);
            smart_newline(&buffer, 4, true, Some("rust")).unwrap();
            let text = cursor_text(&buffer);
            assert!(text.contains('{'), "Brace kept: {text:?}");
            assert!(text.contains('}'), "Closing brace added: {text:?}");
            assert!(text.contains("    \n"), "Extra indent present: {text:?}");
        });
    }

    #[test]
    fn t028_smart_newline_no_brace_no_change() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("hello");
            let end = buffer.iter_at_offset(5);
            buffer.place_cursor(&end);
            smart_newline(&buffer, 2, true, None).unwrap();
            let text = cursor_text(&buffer);
            assert_eq!(text, "hello\n");
        });
    }

    // ------------------------------------------------------------------
    // t028: round-trip multiline comments – Rust, SQL, XML
    // ------------------------------------------------------------------

    #[test]
    fn t028_rust_multiline_comment_round_trip() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("line1\nline2\nline3");
            set_language(&buffer, "rust");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(17);
            buffer.select_range(&start, &end);

            // Block comment the multiline selection.
            toggle_comment(&buffer, Some("rust")).unwrap();
            let commented = cursor_text(&buffer);
            assert!(
                commented.contains("/*"),
                "Expected block comment: {commented:?}"
            );

            // Uncomment.
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), "line1\nline2\nline3");
        });
    }

    #[test]
    fn t028_sql_multiline_comment_round_trip() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("SELECT a\nFROM b\nWHERE c");
            set_language(&buffer, "sql");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(26);
            buffer.select_range(&start, &end);

            toggle_comment(&buffer, Some("sql")).unwrap();
            let commented = cursor_text(&buffer);
            assert!(
                commented.contains("/*"),
                "Expected SQL block: {commented:?}"
            );

            toggle_comment(&buffer, Some("sql")).unwrap();
            assert_eq!(cursor_text(&buffer), "SELECT a\nFROM b\nWHERE c");
        });
    }

    #[test]
    fn t028_xml_multiline_comment_round_trip() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("<a>\n  <b/>\n</a>");
            set_language(&buffer, "xml");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(16);
            buffer.select_range(&start, &end);

            toggle_comment(&buffer, Some("xml")).unwrap();
            let commented = cursor_text(&buffer);
            assert!(
                commented.contains("<!--"),
                "Expected XML comment: {commented:?}"
            );

            toggle_comment(&buffer, Some("xml")).unwrap();
            assert_eq!(cursor_text(&buffer), "<a>\n  <b/>\n</a>");
        });
    }

    // ------------------------------------------------------------------
    // t028: preserve selection, undo history, blank lines
    // ------------------------------------------------------------------

    #[test]
    fn t028_indent_one_undo_restores() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("hello\nworld");
            assert!(!buffer.can_undo());
            buffer.place_cursor(&buffer.iter_at_offset(0));
            indent(&buffer, 4, false).unwrap();
            assert!(buffer.can_undo(), "indent should be undoable");
            buffer.undo();
            assert_eq!(cursor_text(&buffer), "hello\nworld");
        });
    }

    #[test]
    fn t028_toggle_comment_one_undo_restores() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("let x = 1;");
            set_language(&buffer, "rust");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(10);
            buffer.select_range(&start, &end);
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert!(buffer.can_undo());
            buffer.undo();
            assert_eq!(cursor_text(&buffer), "let x = 1;");
        });
    }

    #[test]
    fn t028_toggle_comment_preserves_blank_lines() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("fn a() {\n\n    let x = 1;\n}");
            set_language(&buffer, "rust");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(30);
            buffer.select_range(&start, &end);
            let result = toggle_comment(&buffer, Some("rust"));
            assert!(result.is_ok(), "comment should succeed: {result:?}");
            // Blank line should still be present.
            let text = cursor_text(&buffer);
            assert!(text.contains("\n\n"), "Blank lines preserved: {text:?}");
        });
    }

    // ------------------------------------------------------------------
    // t028: UTF-8 boundary preservation
    // ------------------------------------------------------------------

    #[test]
    fn t028_indent_utf8_preserves_multibyte() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("İstanbul\nAnkara");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            indent(&buffer, 4, false).unwrap();
            let text = cursor_text(&buffer);
            assert!(text.starts_with('\t'), "Tab inserted: {text:?}");
            assert!(text.contains("İstanbul"), "UTF-8 preserved: {text:?}");
        });
    }

    #[test]
    fn t028_toggle_comment_utf8_preserves_non_ascii() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("// İstanbul'da hava güzel");
            set_language(&buffer, "rust");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(28);
            buffer.select_range(&start, &end);
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), "İstanbul'da hava güzel");
        });
    }

    #[test]
    fn t028_smart_newline_utf8_preserves_multibyte() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("    İstanbul");
            // End of the line: 4 spaces + 8 characters ("İ" is one
            // character but two UTF-8 bytes).
            let end = buffer.iter_at_offset(12);
            buffer.place_cursor(&end);
            smart_newline(&buffer, 4, true, None).unwrap();
            let text = cursor_text(&buffer);
            assert!(
                text.contains("İstanbul"),
                "UTF-8 content preserved: {text:?}"
            );
            assert_eq!(text, "    İstanbul\n    ");
        });
    }

    // ------------------------------------------------------------------
    // t028: Action descriptors
    // ------------------------------------------------------------------

    #[test]
    fn t028_action_descriptors_are_unique() {
        let descriptors = indent_action_descriptors();
        for (i, a) in descriptors.iter().enumerate() {
            for b in &descriptors[i + 1..] {
                assert_ne!(a.action, b.action);
                assert_ne!(a.accelerator, b.accelerator);
            }
        }
        assert_eq!(descriptors.len(), 4);
    }

    #[test]
    fn t028_indent_action_descriptor_contents() {
        let descriptors = indent_action_descriptors();
        let indent_desc = descriptors.iter().find(|d| d.action == "indent").unwrap();
        assert_eq!(indent_desc.label, "Indent");
        assert_eq!(indent_desc.accelerator, "<Control>bracketright");

        let comment_desc = descriptors
            .iter()
            .find(|d| d.action == "toggle-comment")
            .unwrap();
        assert_eq!(comment_desc.label, "Toggle Comment");
        assert_eq!(comment_desc.accelerator, "<Control>slash");

        let newline_desc = descriptors
            .iter()
            .find(|d| d.action == "smart-newline")
            .unwrap();
        assert_eq!(newline_desc.label, "Smart Newline");
    }

    // ------------------------------------------------------------------
    // t028: comment_syntax_from_source_id
    // ------------------------------------------------------------------

    #[test]
    fn t028_comment_syntax_resolves_correctly() {
        let rust = comment_syntax_from_source_id(Some("rust"));
        assert_eq!(rust.line, Some("//"));
        assert_eq!(rust.block_open, Some("/*"));
        assert_eq!(rust.block_close, Some("*/"));

        let sql = comment_syntax_from_source_id(Some("sql"));
        assert_eq!(sql.line, Some("--"));
        assert_eq!(sql.block_open, Some("/*"));
        assert_eq!(sql.block_close, Some("*/"));

        let xml = comment_syntax_from_source_id(Some("xml"));
        assert_eq!(xml.line, None);
        assert_eq!(xml.block_open, Some("<!--"));
        assert_eq!(xml.block_close, Some("-->"));

        let json = comment_syntax_from_source_id(Some("json"));
        assert_eq!(json, CommentSyntax::none());

        let none = comment_syntax_from_source_id(None);
        assert_eq!(none, CommentSyntax::none());
    }

    // ------------------------------------------------------------------
    // t028: disable unsupported actions clearly
    // ------------------------------------------------------------------

    #[test]
    fn t028_toggle_comment_unsupported_language_error() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("{}");
            set_language(&buffer, "json");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(2);
            buffer.select_range(&start, &end);
            let err = toggle_comment(&buffer, Some("json")).unwrap_err();
            assert_eq!(err, "Comments are not supported for the current language");
        });
    }

    // ------------------------------------------------------------------
    // t028: caret-only actions, CRLF endings, selection kept for round trips
    // ------------------------------------------------------------------

    #[test]
    fn t028_toggle_comment_at_caret_round_trips_one_undo_each() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("fn a() {}\n    let x = 1;\nend");
            set_language(&buffer, "rust");
            // Caret inside the second line, nothing selected.
            buffer.place_cursor(&buffer.iter_at_offset(16));
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), "fn a() {}\n    // let x = 1;\nend");
            buffer.place_cursor(&buffer.iter_at_offset(16));
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), "fn a() {}\n    let x = 1;\nend");
            buffer.undo();
            assert_eq!(cursor_text(&buffer), "fn a() {}\n    // let x = 1;\nend");
            buffer.undo();
            assert_eq!(cursor_text(&buffer), "fn a() {}\n    let x = 1;\nend");
            assert!(!buffer.can_undo());
        });
    }

    #[test]
    fn t028_crlf_line_endings_survive_every_action() {
        gtk_thread::run(|| {
            let original = "a\r\n  b\r\nc";
            let (buffer, _) = setup_buffer(original);
            set_language(&buffer, "sql");
            buffer.select_range(&buffer.iter_at_offset(0), &buffer.end_iter());
            indent(&buffer, 2, true).unwrap();
            assert_eq!(cursor_text(&buffer), "  a\r\n    b\r\n  c");
            outdent(&buffer, 2, true).unwrap();
            assert_eq!(cursor_text(&buffer), original);

            // Single CRLF line: the comment goes before the content and the
            // `\r\n` stays.
            buffer.place_cursor(&buffer.iter_at_offset(0));
            toggle_comment(&buffer, Some("sql")).unwrap();
            assert_eq!(cursor_text(&buffer), "-- a\r\n  b\r\nc");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            toggle_comment(&buffer, Some("sql")).unwrap();
            assert_eq!(cursor_text(&buffer), original);
        });
    }

    #[test]
    fn t028_indent_selection_keeps_selected_text() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("a\nb\nc\nd");
            buffer.select_range(&buffer.iter_at_offset(2), &buffer.iter_at_offset(5));
            indent(&buffer, 2, true).unwrap();
            assert_eq!(cursor_text(&buffer), "a\n  b\n  c\nd");
            let (start, end) = buffer.selection_bounds().unwrap();
            assert_eq!(buffer.text(&start, &end, true).as_str(), "b\n  c");
            // One undo restores the original text.
            buffer.undo();
            assert_eq!(cursor_text(&buffer), "a\nb\nc\nd");
        });
    }

    #[test]
    fn t028_toggle_comment_no_language_error() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("text");
            let start = buffer.iter_at_offset(0);
            let end = buffer.iter_at_offset(4);
            buffer.select_range(&start, &end);
            let err = toggle_comment(&buffer, None).unwrap_err();
            assert_eq!(err, "Comments are not supported for the current language");
        });
    }
}
