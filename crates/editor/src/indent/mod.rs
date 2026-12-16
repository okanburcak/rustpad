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
        // Collapsed cursor: indent the line containing the caret by prefixing
        // it with one indentation level. The caret keeps its offset relative
        // to the line's text.
        let line_start = line_start_at(&text, start_byte);
        let old_char_start = char_offset(&text, line_start).unwrap_or(0);
        let caret = sel_start.offset() + indent_str.chars().count() as i32;

        buffer.begin_user_action();
        let mut iter = buffer.iter_at_offset(old_char_start);
        buffer.insert(&mut iter, &indent_str);
        buffer.end_user_action();

        buffer.place_cursor(&buffer.iter_at_offset(caret));
        return Ok(());
    }

    // Selection: indent every line the selection touches. The selection is
    // half-open, so a selection ending at the start of a line (for example
    // after its trailing newline) must not include that following line.
    let (line_start, line_end) = selection_line_range(&text, start_byte, end_byte);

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
    // indented) and its end by one indent per line whose start is before it.
    let indented_lines = indented_line_count(&text, line_start, end_byte);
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

    let (line_start, line_end) = if had_selection {
        selection_line_range(&text, start_byte, end_byte)
    } else {
        cursor_line_range(&text, start_byte)
    };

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

    let new_text = buffer_text(buffer);
    let new_start_byte =
        line_start + outdent_new_offset(range_text, start_byte - line_start, tab_width, use_spaces);
    let new_end_byte =
        line_start + outdent_new_offset(range_text, end_byte - line_start, tab_width, use_spaces);
    if let (Some(start), Some(end)) = (
        char_offset(&new_text, new_start_byte),
        char_offset(&new_text, new_end_byte),
    ) {
        if had_selection {
            // Keep the selected range after the indentation was removed.
            buffer.select_range(&buffer.iter_at_offset(start), &buffer.iter_at_offset(end));
        } else {
            buffer.place_cursor(&buffer.iter_at_offset(start));
        }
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
        } else if syntax
            .line
            .is_some_and(|prefix| all_lines_line_commented(&text[line_start..line_end], prefix))
        {
            // Multi-line line-commented text must be uncommented line by
            // line, not wrapped in a block comment.
            toggle_lines_range(buffer, &text, line_start, line_end, &syntax)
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

/// The document's line ending, inferred from its first line break.
fn document_newline(text: &str) -> &'static str {
    match text.find(['\r', '\n']).map(|i| &text[i..]) {
        Some(rest) if rest.starts_with("\r\n") => "\r\n",
        Some(rest) if rest.starts_with('\r') => "\r",
        _ => "\n",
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
    let (sel_start, sel_end) = selection_or_cursor(buffer);
    let has_selection = sel_start.offset() != sel_end.offset();
    // With a selection, replace it like Return normally does; the indentation
    // is based on the line where the selection begins.
    let anchor_iter = if has_selection {
        sel_start
    } else {
        buffer.iter_at_mark(&buffer.get_insert())
    };
    let cursor_offset = anchor_iter.offset();
    let text = buffer_text(buffer);
    let cursor_byte = byte_offset(&text, &anchor_iter).unwrap_or(0);

    // Find the indentation of the current line.
    let line_start = text[..cursor_byte]
        .rfind('\n')
        .map(|pos| pos + 1)
        .unwrap_or(0);
    let indent_end = text[line_start..cursor_byte]
        .find(|c: char| c != ' ' && c != '\t')
        .map(|pos| line_start + pos)
        .unwrap_or(cursor_byte);
    let indent = &text[line_start..indent_end];

    // Check if the cursor is right after an opening bracket.
    let after_opener = if cursor_byte > 0 {
        let prev_char = text.as_bytes()[cursor_byte - 1] as char;
        matches!(prev_char, '{' | '(' | '[')
    } else {
        false
    };

    let extra_indent = if use_spaces {
        " ".repeat(tab_width)
    } else {
        "\t".to_string()
    };

    let close_bracket = if after_opener && cursor_byte > 0 {
        match text.as_bytes()[cursor_byte - 1] as char {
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
    if has_selection {
        // Replace exactly the selected range; text outside the selection is
        // never consumed.
        let mut end_iter = buffer.iter_at_offset(sel_end.offset());
        buffer.delete(&mut iter, &mut end_iter);
    }
    let newline = document_newline(&text);
    let insertion = if after_opener {
        format!("{newline}{indent}{extra_indent}{newline}{indent}{close_bracket}")
    } else {
        format!("{newline}{indent}")
    };
    buffer.insert(&mut iter, &insertion);

    if after_opener {
        // Place cursor on the indented middle line.
        let mid_offset = cursor_offset
            + newline.chars().count() as i32
            + indent.chars().count() as i32
            + extra_indent.chars().count() as i32;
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

/// Start byte of the line containing `byte` (clamped to a scalar boundary).
fn line_start_at(text: &str, byte: usize) -> usize {
    let mut boundary = byte.min(text.len());
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text[..boundary].rfind('\n').map(|pos| pos + 1).unwrap_or(0)
}

/// Zero-based byte range of all whole lines touched by non-empty selection
/// `[start_byte, end_byte)`. A selection ending at the start of a line (after
/// the previous line's newline) does not include that following line.
fn selection_line_range(text: &str, start_byte: usize, end_byte: usize) -> (usize, usize) {
    let line_start = line_start_at(text, start_byte);
    let mut last_selected = end_byte.saturating_sub(1).min(text.len().saturating_sub(1));
    while last_selected > 0 && !text.is_char_boundary(last_selected) {
        last_selected -= 1;
    }
    let line_end = text[last_selected..]
        .find('\n')
        .map(|pos| last_selected + pos + 1)
        .unwrap_or(text.len());
    (line_start, line_end)
}

/// Zero-based byte range of the whole line containing a collapsed caret.
fn cursor_line_range(text: &str, byte: usize) -> (usize, usize) {
    let mut from = byte.min(text.len());
    while from > 0 && !text.is_char_boundary(from) {
        from -= 1;
    }
    let line_start = line_start_at(text, from);
    let line_end = text[from..]
        .find('\n')
        .map(|pos| from + pos + 1)
        .unwrap_or(text.len());
    (line_start, line_end)
}

/// Number of lines whose start lies before `end_byte` inside the range
/// beginning at `line_start`. This is how many indentation prefixes are
/// inserted before the selection's end boundary.
fn indented_line_count(text: &str, line_start: usize, end_byte: usize) -> usize {
    let start = line_start.min(text.len());
    let end = end_byte.min(text.len());
    if end <= start {
        return 1;
    }
    let newlines = text[start..end]
        .bytes()
        .filter(|&byte| byte == b'\n')
        .count();
    let ends_with_newline = text.as_bytes().get(end - 1) == Some(&b'\n');
    1 + newlines.saturating_sub(usize::from(ends_with_newline))
}

/// Map an offset inside an outdented range to its offset after removing the
/// per-line indentation prefixes.
fn outdent_new_offset(
    range_text: &str,
    old_offset: usize,
    tab_width: usize,
    use_spaces: bool,
) -> usize {
    let target = old_offset.min(range_text.len());
    if target == 0 {
        return 0;
    }
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;
    for piece in range_text.split_inclusive('\n') {
        let (line, _ending) = split_ending(piece);
        let removed = line.len() - strip_one_indent(line, tab_width, use_spaces).len();
        let piece_end = old_pos + piece.len();
        if target < piece_end {
            let within = target - old_pos;
            return new_pos + within - removed.min(within);
        }
        if target == piece_end {
            return new_pos + piece.len() - removed;
        }
        old_pos = piece_end;
        new_pos += piece.len() - removed;
    }
    new_pos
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

/// True when every non-empty line in `range_text` starts with the line-comment
/// prefix. A range of only blank lines is not considered commented.
fn all_lines_line_commented(range_text: &str, prefix: &str) -> bool {
    let trimmed_prefix = prefix.trim();
    let mut saw_non_empty = false;
    for line in range_text.lines() {
        let trimmed = line.trim_start();
        if trimmed.trim().is_empty() {
            continue;
        }
        saw_non_empty = true;
        if !trimmed.starts_with(trimmed_prefix) {
            return false;
        }
    }
    saw_non_empty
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
    // Separate leading indentation only; trailing whitespace stays part of
    // the line body so every byte round-trips.
    let indent_len = line.len() - line.trim_start().len();
    let indent = &line[..indent_len];
    let body = &line[indent_len..];

    // Try line-comment uncomment first. Remove the prefix plus at most the
    // single separator space added when commenting, preserving any extra
    // spaces that belong to the source.
    if let Some(prefix) = syntax.line {
        let trimmed_prefix = prefix.trim();
        let with_space = format!("{trimmed_prefix} ");
        if body.starts_with(&with_space) || body.starts_with(trimmed_prefix) {
            let rest = body
                .strip_prefix(&with_space)
                .unwrap_or_else(|| &body[trimmed_prefix.len()..]);
            let replacement = format!("{indent}{rest}");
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

    // Single-line block comments wrap the entire line verbatim so inner
    // leading/trailing spaces round-trip losslessly. Use strip_prefix and
    // strip_suffix so overlapping or truncated delimiters such as `/*/` and
    // `<!-->` are treated as uncommented instead of slicing a reversed range.
    if let (Some(open), Some(close)) = (syntax.block_open, syntax.block_close) {
        let trimmed_end = body.trim_end();
        let trailing = &body[trimmed_end.len()..];
        if let Some(inner) = trimmed_end
            .strip_prefix(open)
            .and_then(|rest| rest.strip_suffix(close))
        {
            let inner = inner.strip_prefix(' ').unwrap_or(inner);
            let inner = inner.strip_suffix(' ').unwrap_or(inner);
            let replacement = format!("{indent}{inner}{trailing}");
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
        let trimmed_prefix = prefix.trim();
        let replacement = format!("{indent}{trimmed_prefix} {body}");
        replace_line(
            buffer,
            text,
            line_start,
            line_end,
            &replacement,
            select_result,
        )
    } else if let (Some(open), Some(close)) = (syntax.block_open, syntax.block_close) {
        let replacement = format!("{open} {line} {close}");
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
    let trimmed_start = selected.trim_start();
    let leading = &selected[..selected.len() - trimmed_start.len()];
    let trimmed = trimmed_start.trim_end();
    let trailing = &trimmed_start[trimmed.len()..];

    // Check if already block-commented. strip_prefix/strip_suffix rejects
    // overlapping or truncated delimiters (`/*/`, `<!-->`) safely.
    if let Some(inner) = trimmed
        .strip_prefix(open)
        .and_then(|rest| rest.strip_suffix(close))
    {
        // Adding wraps with exactly one space after the opener and before the
        // closer, so removing exactly those preserves the selected text's own
        // leading/trailing whitespace (including indentation and newlines).
        let inner = inner.strip_prefix(' ').unwrap_or(inner);
        let inner = inner.strip_suffix(' ').unwrap_or(inner);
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
        (cursor, cursor)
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
    fn t036_smart_newline_preserves_crlf() {
        gtk_thread::run(|| {
            let original = "a\r\n  hello";
            let (buffer, _) = setup_buffer(original);
            let end = buffer.iter_at_offset(original.chars().count() as i32);
            buffer.place_cursor(&end);
            smart_newline(&buffer, 4, true, None).unwrap();
            assert_eq!(cursor_text(&buffer), "a\r\n  hello\r\n  ");
            assert!(buffer.can_undo());
            buffer.undo();
            assert_eq!(cursor_text(&buffer), original);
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

    #[test]
    fn t036_indent_selection_ending_at_line_start_skips_next_line() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("a\nb\nc");
            // Select "a\n": the selection ends at the start of line 2.
            buffer.select_range(&buffer.iter_at_offset(0), &buffer.iter_at_offset(2));
            indent(&buffer, 4, true).unwrap();
            assert_eq!(cursor_text(&buffer), "    a\nb\nc");
            let (start, end) = buffer.selection_bounds().unwrap();
            assert_eq!(buffer.text(&start, &end, true).as_str(), "a\n");
            buffer.undo();
            assert_eq!(cursor_text(&buffer), "a\nb\nc");
        });
    }

    #[test]
    fn t036_outdent_selection_ending_at_line_start_skips_next_line() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("    a\n    b\n    c");
            // Select "    a\n": the selection ends at the start of line 2.
            buffer.select_range(&buffer.iter_at_offset(0), &buffer.iter_at_offset(6));
            outdent(&buffer, 4, true).unwrap();
            assert_eq!(cursor_text(&buffer), "a\n    b\n    c");
            buffer.undo();
            assert_eq!(cursor_text(&buffer), "    a\n    b\n    c");
        });
    }

    #[test]
    fn t036_indent_collapsed_caret_indents_current_line() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("hello");
            buffer.place_cursor(&buffer.iter_at_offset(2));
            indent(&buffer, 4, true).unwrap();
            assert_eq!(cursor_text(&buffer), "    hello");
            assert_eq!(buffer.cursor_position(), 6);
            buffer.undo();
            assert_eq!(cursor_text(&buffer), "hello");
        });
    }

    #[test]
    fn t036_indent_selection_utf8_ending_at_line_start() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("İ\nb\nc");
            // "İ\n" is three UTF-8 bytes; selection ends at line 2 start.
            buffer.select_range(&buffer.iter_at_offset(0), &buffer.iter_at_offset(2));
            indent(&buffer, 2, true).unwrap();
            assert_eq!(cursor_text(&buffer), "  İ\nb\nc");
            let (start, end) = buffer.selection_bounds().unwrap();
            assert_eq!(buffer.text(&start, &end, true).as_str(), "İ\n");
        });
    }

    #[test]
    fn t036_toggle_comment_malformed_block_delimiters_no_panic() {
        gtk_thread::run(|| {
            // Truncated/overlapping delimiters used to panic when slicing the
            // inner range. Each language must handle them as uncommented text.
            let cases = [
                ("rust", "/*/", "// /*/"),
                ("sql", "/*/", "-- /*/"),
                ("xml", "<!-->", "<!-- <!--> -->"),
            ];
            for (language, original, expected) in cases {
                let (buffer, _) = setup_buffer(original);
                set_language(&buffer, language);
                buffer.place_cursor(&buffer.iter_at_offset(0));
                toggle_comment(&buffer, Some(language)).unwrap();
                assert_eq!(cursor_text(&buffer), expected, "{language}");
            }

            // The multi-line block helper also rejects overlapping delimiters
            // instead of panicking on a reversed slice.
            let syntax = comment_syntax_from_source_id(Some("xml"));
            let (buffer, text) = setup_buffer("<!-->");
            toggle_block_comment(&buffer, &text, 0, text.len(), &syntax).unwrap();
            assert_eq!(cursor_text(&buffer), "<!-- <!--> -->");
        });
    }

    #[test]
    fn t036_toggle_comment_single_line_preserves_trailing_whitespace() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("foo  ");
            set_language(&buffer, "rust");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), "// foo  ");
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), "foo  ");

            let (buffer, _) = setup_buffer("İ ");
            set_language(&buffer, "rust");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), "// İ ");
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), "İ ");
        });
    }

    #[test]
    fn t036_toggle_block_comment_multiline_is_lossless() {
        gtk_thread::run(|| {
            let cases = [
                ("rust", "fn main() {\n    let x = 1;\n}\n"),
                ("rust", "    let x = 1;\n    let y = 2;"),
                ("sql", "  SELECT a\n  FROM b\n"),
                ("xml", "\n  <root>\n    <child/>\n  </root>\n"),
            ];
            for (language, original) in cases {
                let (buffer, _) = setup_buffer(original);
                set_language(&buffer, language);
                buffer.select_range(&buffer.start_iter(), &buffer.end_iter());
                toggle_comment(&buffer, Some(language)).unwrap();
                assert!(
                    cursor_text(&buffer).starts_with("/*")
                        || cursor_text(&buffer).starts_with("<!--"),
                    "{language} should be block-commented"
                );
                toggle_comment(&buffer, Some(language)).unwrap();
                assert_eq!(cursor_text(&buffer), original, "{language} round trip");
            }
        });
    }

    #[test]
    fn t036_smart_newline_selection_does_not_eat_following_space() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("abc def");
            buffer.select_range(&buffer.iter_at_offset(0), &buffer.iter_at_offset(3));
            smart_newline(&buffer, 4, true, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), "\n def");
            buffer.undo();
            assert_eq!(cursor_text(&buffer), "abc def");
            assert!(!buffer.can_undo(), "one undo restores the selection edit");
        });
    }

    #[test]
    fn t036_toggle_comment_empty_line_round_trips() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("");
            set_language(&buffer, "rust");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), "// ");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), "", "empty line round trips");
        });
    }

    #[test]
    fn t036_toggle_comment_single_line_preserves_inner_spaces() {
        gtk_thread::run(|| {
            let (buffer, _) = setup_buffer("//   code");
            set_language(&buffer, "rust");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), "  code");

            let (buffer, _) = setup_buffer("/*  code  */");
            set_language(&buffer, "rust");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            toggle_comment(&buffer, Some("rust")).unwrap();
            assert_eq!(cursor_text(&buffer), " code ");

            let (buffer, _) = setup_buffer("<!--  code  -->");
            set_language(&buffer, "xml");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            toggle_comment(&buffer, Some("xml")).unwrap();
            assert_eq!(cursor_text(&buffer), " code ");
            buffer.place_cursor(&buffer.iter_at_offset(0));
            toggle_comment(&buffer, Some("xml")).unwrap();
            assert_eq!(cursor_text(&buffer), "<!--  code  -->");
        });
    }

    #[test]
    fn t036_toggle_comment_uncomments_multiline_line_comments() {
        gtk_thread::run(|| {
            for (language, original, uncommented) in [
                ("rust", "// one\n// two", "one\ntwo"),
                ("sql", "-- one\n-- two", "one\ntwo"),
            ] {
                let (buffer, _) = setup_buffer(original);
                set_language(&buffer, language);
                buffer.select_range(&buffer.start_iter(), &buffer.end_iter());
                toggle_comment(&buffer, Some(language)).unwrap();
                assert_eq!(cursor_text(&buffer), uncommented, "{language}");
                buffer.undo();
                assert_eq!(cursor_text(&buffer), original, "{language} undo");
            }
        });
    }
}
