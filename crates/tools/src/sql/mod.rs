//! T068 Format SQL.
//!
//! Formats the non-empty selection, or the whole document when there is no
//! selection or only a collapsed cursor. The formatter only ever changes the
//! whitespace *between* tokens:
//!
//! * string literals (`'..'`, `E'..'`, `N'..'`, `U&'..'`, `$tag$..$tag$`),
//!   quoted identifiers (`".."`, `` `..` ``), comments and placeholders
//!   (`$1`, `?`, `:name`, `@name`, `%s`, `%(name)s`) are copied byte for byte;
//! * keyword and identifier case is never changed;
//! * `[...]` groups (array subscripts, T-SQL names) are copied verbatim;
//! * tokens that were adjacent stay adjacent, except that a space is added
//!   after a comma and line breaks are added at clause boundaries. Whitespace
//!   is removed only after `(` and before `,`, `;` and `)`, which never merges
//!   two tokens.
//!
//! Input that cannot be tokenized safely is rejected with a diagnostic in
//! document coordinates and no edit: unterminated literals or comments,
//! unbalanced brackets, and dialect constructs whose token boundaries would be
//! guessed (MySQL `#` comments and `DELIMITER`, a backslash before a quote in a
//! standard string, psql meta-commands, template braces). Input larger than
//! [`MAX_INPUT_BYTES`] is rejected before any parsing.
//!
//! A leading BOM and surrounding whitespace stay outside the edited range.
//! Introduced line breaks use the content's own line ending (or the
//! document's for single-line content) and repeat the indentation of the
//! first line, so SQL embedded in other source keeps its column. The result
//! is one revision-guarded [`Edit`], committed by the editor as one undo
//! action, so a single Undo restores the exact input.

use rustpad_contracts::{
    Command, CommandError, CommandResult, Diagnostic, Edit, Formatter, Selection, Snapshot, Version,
};

/// Larger targets are refused before tokenizing.
pub const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;

const INDENT: &str = "  ";
const BOM: char = '\u{feff}';
/// Whitespace as SQL lexers define it. Other Unicode spaces are not skipped.
const SQL_WS: [char; 6] = [' ', '\t', '\n', '\r', '\u{b}', '\u{c}'];
const OPERATOR_BYTES: &[u8] = b"+-*/<>=~!@#%^&|";
const NONE: usize = usize::MAX;

const JOIN_MODIFIERS: &[&str] = &[
    "INNER", "LEFT", "RIGHT", "FULL", "OUTER", "CROSS", "NATURAL",
];
const JOIN_FOLLOWERS: &[&str] = &["JOIN", "OUTER", "INNER", "LEFT", "RIGHT", "FULL"];
/// First words that make a statement a query with clause layout.
const QUERY_STARTERS: &[&str] = &[
    "SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "VALUES", "MERGE",
];
/// A `(` followed by one of these opens a nested query.
const SUBQUERY_STARTERS: &[&str] = &["SELECT", "WITH", "VALUES"];
/// Words that start a new line at the query's indentation.
const CLAUSES: &[&str] = &[
    "SELECT",
    "WHERE",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "RETURNING",
    "WINDOW",
    "VALUES",
    "SET",
    "UNION",
    "INTERSECT",
    "EXCEPT",
];

// ---------------------------------------------------------------------------
// Tokens

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Word,
    QuotedIdent,
    Str,
    Number,
    Placeholder,
    Operator,
    Comma,
    Semicolon,
    Open,
    Close,
    OpenBracket,
    CloseBracket,
    Dot,
    Colon,
    LineComment,
    BlockComment,
}

impl Kind {
    fn is_comment(self) -> bool {
        matches!(self, Kind::LineComment | Kind::BlockComment)
    }
}

#[derive(Clone, Copy, Debug)]
struct Token {
    kind: Kind,
    start: usize,
    end: usize,
    /// Whitespace separated this token from the previous one.
    space_before: bool,
    /// That whitespace contained a line break, or this is the first token.
    newline_before: bool,
}

fn fail(src: &str, at: usize, message: impl Into<String>) -> Diagnostic {
    let message = message.into();
    Diagnostic::at(src, at, message.clone()).unwrap_or(Diagnostic {
        line: 1,
        column: 1,
        message,
    })
}

fn ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn ident_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn starts_ident(src: &str, at: usize) -> bool {
    src.get(at..)
        .and_then(|rest| rest.chars().next())
        .is_some_and(ident_start)
}

fn ident_end(src: &str, from: usize) -> usize {
    src[from..]
        .char_indices()
        .find(|&(_, c)| !ident_continue(c))
        .map_or(src.len(), |(i, _)| from + i)
}

fn tokenize(src: &str) -> Result<Vec<Token>, Diagnostic> {
    let mut tokens = Vec::new();
    let mut pos = 0;
    let mut space = false;
    let mut line_start = true;
    while let Some(c) = src[pos..].chars().next() {
        if SQL_WS.contains(&c) {
            space = true;
            line_start |= c == '\n' || c == '\r';
            pos += 1;
            continue;
        }
        let (kind, end) = scan(src, pos, line_start)?;
        tokens.push(Token {
            kind,
            start: pos,
            end,
            space_before: space,
            newline_before: line_start,
        });
        pos = end;
        space = false;
        line_start = false;
    }
    Ok(tokens)
}

fn scan(src: &str, pos: usize, line_start: bool) -> Result<(Kind, usize), Diagnostic> {
    let bytes = src.as_bytes();
    let next = bytes.get(pos + 1).copied();
    let one = |kind: Kind| -> Result<(Kind, usize), Diagnostic> { Ok((kind, pos + 1)) };
    match bytes[pos] {
        b'-' if next == Some(b'-') => {
            let end = src[pos..].find(['\n', '\r']).map_or(src.len(), |i| pos + i);
            Ok((Kind::LineComment, end))
        }
        b'/' if next == Some(b'*') => block_comment(src, pos).map(|end| (Kind::BlockComment, end)),
        b'\'' => quoted(src, pos, pos, false).map(|end| (Kind::Str, end)),
        b'"' | b'`' => quoted(src, pos, pos, false).map(|end| (Kind::QuotedIdent, end)),
        b'$' => dollar(src, pos),
        b'?' if matches!(next, Some(b'|' | b'&')) => Ok((Kind::Operator, pos + 2)),
        b'?' => one(Kind::Placeholder),
        b':' if matches!(next, Some(b':' | b'=')) => Ok((Kind::Operator, pos + 2)),
        b':' if starts_ident(src, pos + 1) => Ok((Kind::Placeholder, ident_end(src, pos + 1))),
        b':' => one(Kind::Colon),
        b'@' if starts_ident(src, pos + 1) => Ok((Kind::Placeholder, ident_end(src, pos + 1))),
        b'%' => Ok(match percent_placeholder(src, pos) {
            Some(end) => (Kind::Placeholder, end),
            None => (Kind::Operator, operator_end(bytes, pos)),
        }),
        b'#' if line_start => Err(fail(
            src,
            pos,
            "unsupported: '#' comments are MySQL syntax; use -- or /* */",
        )),
        b'\\' => Err(fail(
            src,
            pos,
            "unsupported: backslash outside a string (psql meta-commands are not SQL)",
        )),
        b'{' | b'}' => Err(fail(
            src,
            pos,
            "unsupported: braces are template or ODBC escape syntax, not SQL",
        )),
        b'(' => one(Kind::Open),
        b')' => one(Kind::Close),
        b'[' => one(Kind::OpenBracket),
        b']' => one(Kind::CloseBracket),
        b',' => one(Kind::Comma),
        b';' => one(Kind::Semicolon),
        b'.' if next.is_some_and(|b| b.is_ascii_digit()) => {
            Ok((Kind::Number, number_end(bytes, pos)))
        }
        b'.' => one(Kind::Dot),
        b'0'..=b'9' => Ok((Kind::Number, number_end(bytes, pos))),
        b if OPERATOR_BYTES.contains(&b) => Ok((Kind::Operator, operator_end(bytes, pos))),
        _ => word(src, pos),
    }
}

/// Nested like PostgreSQL. A comment that only MySQL would close is reported
/// as unterminated rather than guessed.
fn block_comment(src: &str, pos: usize) -> Result<usize, Diagnostic> {
    let bytes = src.as_bytes();
    let mut depth = 0_usize;
    let mut i = pos;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if bytes[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return Ok(i);
            }
        } else {
            i += 1;
        }
    }
    Err(fail(src, pos, "unterminated block comment"))
}

/// A quoted token whose quote character is at `open`; `start` is where the
/// token (including any `E`, `N` or `U&` prefix) begins. Doubled quotes
/// escape. With `backslash_escapes` (E-strings) a backslash escapes the next
/// byte. Otherwise an odd run of backslashes before a quote is rejected:
/// PostgreSQL ends the literal there and MySQL does not, so the token
/// boundary, and everything after it, would be a guess.
fn quoted(
    src: &str,
    start: usize,
    open: usize,
    backslash_escapes: bool,
) -> Result<usize, Diagnostic> {
    let bytes = src.as_bytes();
    let quote = bytes[open];
    let check_ambiguous = !backslash_escapes && quote != b'`';
    let mut i = open + 1;
    let mut backslashes = 0_usize;
    while let Some(&b) = bytes.get(i) {
        if backslash_escapes && b == b'\\' {
            i += 2;
            continue;
        }
        if b == quote {
            if check_ambiguous && backslashes % 2 == 1 {
                return Err(fail(
                    src,
                    i - 1,
                    "unsupported: a backslash before a quote is ambiguous between SQL dialects; \
                     double the quote or use E'...'",
                ));
            }
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
                backslashes = 0;
                continue;
            }
            return Ok(i + 1);
        }
        backslashes = if b == b'\\' { backslashes + 1 } else { 0 };
        i += 1;
    }
    let what = if quote == b'\'' {
        "unterminated string literal"
    } else {
        "unterminated quoted identifier"
    };
    Err(fail(src, start, what))
}

/// `$1` and `$name` are placeholders; `$$` and `$tag$` open a dollar-quoted
/// string that ends at the same delimiter.
fn dollar(src: &str, pos: usize) -> Result<(Kind, usize), Diagnostic> {
    let bytes = src.as_bytes();
    let after = pos + 1;
    if bytes.get(after).is_some_and(u8::is_ascii_digit) {
        let digits = bytes[after..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        return Ok((Kind::Placeholder, after + digits));
    }
    let tag_end = if starts_ident(src, after) {
        src[after..]
            .char_indices()
            .find(|&(_, c)| c == '$' || !ident_continue(c))
            .map_or(src.len(), |(i, _)| after + i)
    } else {
        after
    };
    if bytes.get(tag_end) != Some(&b'$') {
        return if tag_end > after {
            Ok((Kind::Placeholder, tag_end))
        } else {
            Err(fail(src, pos, "unexpected '$' outside a string"))
        };
    }
    let delimiter = &src[pos..=tag_end];
    let body = tag_end + 1;
    match src[body..].find(delimiter) {
        Some(i) => Ok((Kind::Str, body + i + delimiter.len())),
        None => Err(fail(
            src,
            pos,
            format!("unterminated dollar-quoted string {delimiter}"),
        )),
    }
}

/// Python DB-API placeholders: `%s` and `%(name)s`.
fn percent_placeholder(src: &str, pos: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let end = match *bytes.get(pos + 1)? {
        b'(' => {
            let name_start = pos + 2;
            let name_len: usize = src
                .get(name_start..)?
                .chars()
                .take_while(|&c| ident_continue(c) && c != '$')
                .map(char::len_utf8)
                .sum();
            let close = name_start + name_len;
            if name_len == 0
                || bytes.get(close) != Some(&b')')
                || bytes.get(close + 1) != Some(&b's')
            {
                return None;
            }
            close + 2
        }
        b's' => pos + 2,
        _ => return None,
    };
    let continues = src
        .get(end..)
        .and_then(|rest| rest.chars().next())
        .is_some_and(ident_continue);
    (!continues).then_some(end)
}

fn number_end(bytes: &[u8], pos: usize) -> usize {
    let mut end = pos;
    let mut hex = false;
    while let Some(&b) = bytes.get(end) {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' {
            hex |= matches!(b, b'x' | b'X');
            end += 1;
        } else if matches!(b, b'+' | b'-')
            && !hex
            && matches!(bytes[end - 1], b'e' | b'E')
            && bytes.get(end + 1).is_some_and(u8::is_ascii_digit)
        {
            end += 1;
        } else {
            break;
        }
    }
    end
}

/// A run of operator characters, stopping before a comment start.
fn operator_end(bytes: &[u8], pos: usize) -> usize {
    let mut end = pos + 1;
    while end < bytes.len()
        && OPERATOR_BYTES.contains(&bytes[end])
        && !bytes[end..].starts_with(b"--")
        && !bytes[end..].starts_with(b"/*")
    {
        end += 1;
    }
    end
}

fn word(src: &str, pos: usize) -> Result<(Kind, usize), Diagnostic> {
    let c = src[pos..].chars().next().unwrap_or('\0');
    if !ident_start(c) {
        return Err(fail(
            src,
            pos,
            format!("unsupported character {c:?} outside a string"),
        ));
    }
    let end = ident_end(src, pos);
    let bytes = src.as_bytes();
    match (&src[pos..end], bytes.get(end)) {
        ("E" | "e", Some(b'\'')) => quoted(src, pos, end, true).map(|e| (Kind::Str, e)),
        ("N" | "n" | "B" | "b" | "X" | "x", Some(b'\'')) => {
            quoted(src, pos, end, false).map(|e| (Kind::Str, e))
        }
        ("U" | "u", Some(b'&')) => match bytes.get(end + 1) {
            Some(b'\'') => quoted(src, pos, end + 1, false).map(|e| (Kind::Str, e)),
            Some(b'"') => quoted(src, pos, end + 1, false).map(|e| (Kind::QuotedIdent, e)),
            _ => Ok((Kind::Word, end)),
        },
        _ => Ok((Kind::Word, end)),
    }
}

struct Parsed {
    tokens: Vec<Token>,
    /// Matching bracket for `(`, `)`, `[` and `]`; [`NONE`] otherwise.
    partner: Vec<usize>,
    /// Index of the next non-comment token after each token; [`NONE`] at the end.
    next_code: Vec<usize>,
}

/// Tokenize and check bracket balance and statement-level constructs.
fn parse(src: &str) -> Result<Parsed, Diagnostic> {
    if src.len() > MAX_INPUT_BYTES {
        return Err(Diagnostic {
            line: 1,
            column: 1,
            message: format!(
                "SQL text is larger than {} MiB; select a smaller part",
                MAX_INPUT_BYTES >> 20
            ),
        });
    }
    let tokens = tokenize(src)?;
    let mut partner = vec![NONE; tokens.len()];
    let mut stack: Vec<usize> = Vec::new();
    let mut statement_start = true;
    for (i, token) in tokens.iter().enumerate() {
        match token.kind {
            Kind::Open | Kind::OpenBracket => stack.push(i),
            Kind::Close | Kind::CloseBracket => {
                let (want, close, open) = if token.kind == Kind::Close {
                    (Kind::Open, ')', '(')
                } else {
                    (Kind::OpenBracket, ']', '[')
                };
                match stack.pop() {
                    Some(j) if tokens[j].kind == want => {
                        partner[i] = j;
                        partner[j] = i;
                    }
                    Some(_) => {
                        let other = if open == '(' { '[' } else { '(' };
                        return Err(fail(
                            src,
                            token.start,
                            format!("'{close}' does not match the open '{other}'"),
                        ));
                    }
                    None => {
                        return Err(fail(src, token.start, format!("unmatched '{close}'")));
                    }
                }
            }
            _ => {}
        }
        if token.kind.is_comment() {
            continue;
        }
        if statement_start
            && token.kind == Kind::Word
            && src[token.start..token.end].eq_ignore_ascii_case("DELIMITER")
        {
            return Err(fail(
                src,
                token.start,
                "unsupported: DELIMITER is a MySQL client command, not SQL",
            ));
        }
        statement_start = token.kind == Kind::Semicolon && stack.is_empty();
    }
    if let Some(&open) = stack.last() {
        let c = if tokens[open].kind == Kind::Open {
            '('
        } else {
            '['
        };
        return Err(fail(src, tokens[open].start, format!("unclosed '{c}'")));
    }
    let mut next_code = vec![NONE; tokens.len()];
    let mut following = NONE;
    for i in (0..tokens.len()).rev() {
        next_code[i] = following;
        if !tokens[i].kind.is_comment() {
            following = i;
        }
    }
    Ok(Parsed {
        tokens,
        partner,
        next_code,
    })
}

// ---------------------------------------------------------------------------
// Layout

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameKind {
    /// A statement that is not (yet) a query: single-line layout.
    Plain,
    /// A query at top level or in parentheses: clause layout.
    Query,
    /// Parentheses around an expression or column list: inline.
    Expr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Clause {
    Other,
    /// WHERE, HAVING and JOIN conditions: AND and OR start lines.
    Filter,
}

#[derive(Clone, Copy, Debug)]
struct Frame {
    kind: FrameKind,
    /// Indent level of clause keywords.
    base: usize,
    /// Indent level of the closing parenthesis of a nested query.
    close_indent: usize,
    clause: Clause,
    between: bool,
    case_depth: usize,
    /// No code token has been placed in this frame yet.
    first: bool,
}

impl Frame {
    fn new(kind: FrameKind, base: usize, close_indent: usize) -> Self {
        Self {
            kind,
            base,
            close_indent,
            clause: Clause::Other,
            between: false,
            case_depth: 0,
            first: true,
        }
    }
}

fn clause_of(upper: &str) -> Option<Clause> {
    match upper {
        "WHERE" | "HAVING" | "JOIN" | "INNER" | "LEFT" | "RIGHT" | "FULL" | "CROSS" | "NATURAL" => {
            Some(Clause::Filter)
        }
        "FROM" | "GROUP" | "ORDER" | "ON" | "WITH" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" => {
            Some(Clause::Other)
        }
        w if CLAUSES.contains(&w) => Some(Clause::Other),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
struct Break {
    indent: usize,
    /// Leave an empty line (between statements).
    blank: bool,
}

struct Layout<'a> {
    src: &'a str,
    parsed: &'a Parsed,
    newline: &'a str,
    prefix: &'a str,
    compact: bool,
    out: String,
    frames: Vec<Frame>,
    line_indent: usize,
    /// A line break owed before the next code token.
    pending: Option<Break>,
    /// The previous code token.
    prev: Option<usize>,
    /// The previous emitted token, including comments.
    last: Option<usize>,
}

fn render(src: &str, newline: &str, prefix: &str, compact: bool) -> Result<String, Diagnostic> {
    let parsed = parse(src)?;
    let mut layout = Layout {
        src,
        parsed: &parsed,
        newline,
        prefix,
        compact,
        out: String::with_capacity(src.len() + src.len() / 4),
        frames: vec![Frame::new(FrameKind::Plain, 0, 0)],
        line_indent: 0,
        pending: None,
        prev: None,
        last: None,
    };
    let mut i = 0;
    while i < parsed.tokens.len() {
        i = layout.step(i);
    }
    Ok(layout.out)
}

impl Layout<'_> {
    fn token(&self, i: usize) -> Token {
        self.parsed.tokens[i]
    }

    fn text(&self, i: usize) -> &str {
        let t = self.token(i);
        &self.src[t.start..t.end]
    }

    fn frame(&self) -> &Frame {
        self.frames
            .last()
            .expect("the statement frame is never popped")
    }

    fn frame_mut(&mut self) -> &mut Frame {
        self.frames
            .last_mut()
            .expect("the statement frame is never popped")
    }

    fn next_code(&self, i: usize) -> Option<usize> {
        Some(self.parsed.next_code[i]).filter(|&j| j != NONE)
    }

    fn word_in(&self, i: usize, words: &[&str]) -> bool {
        self.token(i).kind == Kind::Word
            && words.iter().any(|w| self.text(i).eq_ignore_ascii_case(w))
    }

    fn prev_word_in(&self, words: &[&str]) -> bool {
        self.prev.is_some_and(|p| self.word_in(p, words))
    }

    fn next_word_in(&self, i: usize, words: &[&str]) -> bool {
        self.next_code(i).is_some_and(|j| self.word_in(j, words))
    }

    fn cont_indent(&self) -> usize {
        let frame = self.frame();
        match frame.kind {
            FrameKind::Query => frame.base + 1,
            FrameKind::Plain | FrameKind::Expr => frame.base,
        }
    }

    /// `CREATE VIEW v AS SELECT`, `EXPLAIN SELECT`: a plain statement turns
    /// into a query. Privilege lists (`GRANT SELECT, INSERT`) do not.
    fn plain_select_switch(&self, i: usize) -> bool {
        let frame = self.frame();
        frame.kind == FrameKind::Plain
            && !frame.first
            && self.word_in(i, &["SELECT"])
            && !self.prev_word_in(&["GRANT", "REVOKE"])
            && !self.prev.is_some_and(|p| self.token(p).kind == Kind::Comma)
    }

    /// The clause break for a code token, from the current state only.
    fn decide(&self, i: usize) -> Option<usize> {
        if self.compact {
            return None;
        }
        let frame = self.frame();
        match self.token(i).kind {
            Kind::Close if self.frames.len() > 1 && frame.kind == FrameKind::Query => {
                Some(frame.close_indent)
            }
            Kind::Word if !frame.first => self.word_break(i, frame),
            _ => None,
        }
    }

    fn word_break(&self, i: usize, frame: &Frame) -> Option<usize> {
        if self.prev.is_some_and(|p| self.token(p).kind == Kind::Dot) {
            return None;
        }
        let base = frame.base;
        match frame.kind {
            FrameKind::Plain => self.plain_select_switch(i).then_some(base),
            FrameKind::Expr => None,
            FrameKind::Query if frame.case_depth > 0 => None,
            FrameKind::Query => {
                let upper = self.text(i).to_ascii_uppercase();
                let yes = match upper.as_str() {
                    "FROM" => !self.prev_word_in(&["DISTINCT", "DELETE"]),
                    "VALUES" => !self.prev_word_in(&["DEFAULT"]),
                    "GROUP" | "ORDER" => self.next_word_in(i, &["BY"]),
                    "ON" => self.next_word_in(i, &["CONFLICT"]),
                    "JOIN" => !self.prev_word_in(JOIN_MODIFIERS),
                    "INNER" | "LEFT" | "RIGHT" | "FULL" | "CROSS" | "NATURAL" => {
                        !self.prev_word_in(JOIN_MODIFIERS) && self.next_word_in(i, JOIN_FOLLOWERS)
                    }
                    "AND" | "OR" => {
                        let in_between = upper == "AND" && frame.between;
                        if frame.clause == Clause::Filter && !in_between {
                            return Some(base + 1);
                        }
                        false
                    }
                    w => CLAUSES.contains(&w),
                };
                yes.then_some(base)
            }
        }
    }

    fn newline(&mut self, brk: Break) {
        self.out.push_str(self.newline);
        if brk.blank {
            self.out.push_str(self.newline);
        }
        self.out.push_str(self.prefix);
        if !self.compact {
            for _ in 0..brk.indent {
                self.out.push_str(INDENT);
            }
        }
        self.line_indent = brk.indent;
    }

    fn space_before(&self, i: usize) -> bool {
        let Some(last) = self.last else {
            return false;
        };
        let token = self.token(i);
        let prev = self.token(last).kind;
        if matches!(token.kind, Kind::Comma | Kind::Semicolon | Kind::Close) || prev == Kind::Open {
            return false;
        }
        matches!(prev, Kind::Comma | Kind::Semicolon) || token.space_before
    }

    fn step(&mut self, i: usize) -> usize {
        if self.token(i).kind.is_comment() {
            self.comment(i);
            return i + 1;
        }
        let decided = self.decide(i);
        let brk = match (self.pending.take(), decided) {
            (Some(p), Some(indent)) => Some(Break {
                indent,
                blank: p.blank,
            }),
            (Some(p), None) => Some(p),
            (None, Some(indent)) => Some(Break {
                indent,
                blank: false,
            }),
            (None, None) => None,
        };
        if !self.out.is_empty() {
            match brk {
                Some(brk) => self.newline(brk),
                None if self.space_before(i) => self.out.push(' '),
                None => {}
            }
        }
        self.emit(i, decided.is_some())
    }

    fn emit(&mut self, i: usize, clause_break: bool) -> usize {
        let token = self.token(i);
        let compact = self.compact;
        let mut last = i;
        match token.kind {
            Kind::OpenBracket => {
                self.frame_mut().first = false;
                last = self.parsed.partner[i];
            }
            Kind::Open => {
                self.frame_mut().first = false;
                let query = self
                    .next_code(i)
                    .is_some_and(|j| self.word_in(j, SUBQUERY_STARTERS));
                let kind = if query {
                    FrameKind::Query
                } else {
                    FrameKind::Expr
                };
                let frame = Frame::new(kind, self.line_indent + 1, self.line_indent);
                if query && !compact {
                    self.pending = Some(Break {
                        indent: frame.base,
                        blank: false,
                    });
                }
                self.frames.push(frame);
            }
            Kind::Close => {
                if self.frames.len() > 1 {
                    self.frames.pop();
                }
            }
            Kind::Comma => {
                let frame = self.frame_mut();
                frame.first = false;
                if frame.kind == FrameKind::Query && frame.case_depth == 0 && !compact {
                    let indent = frame.base + 1;
                    self.pending = Some(Break {
                        indent,
                        blank: false,
                    });
                }
            }
            Kind::Semicolon if self.frames.len() == 1 => {
                self.frames[0] = Frame::new(FrameKind::Plain, 0, 0);
                if !compact {
                    self.pending = Some(Break {
                        indent: 0,
                        blank: true,
                    });
                }
            }
            Kind::Word => self.note_word(i, clause_break),
            _ => self.frame_mut().first = false,
        }
        let end = self.token(last).end;
        self.out.push_str(&self.src[token.start..end]);
        self.prev = Some(last);
        self.last = Some(last);
        last + 1
    }

    fn note_word(&mut self, i: usize, clause_break: bool) {
        let upper = self.text(i).to_ascii_uppercase();
        let switch = self.plain_select_switch(i);
        let frame = self.frame_mut();
        let first = frame.first;
        if first && frame.kind == FrameKind::Plain && QUERY_STARTERS.contains(&upper.as_str()) {
            frame.kind = FrameKind::Query;
        } else if switch {
            frame.kind = FrameKind::Query;
        }
        if frame.kind == FrameKind::Query && frame.case_depth == 0 && (first || clause_break) {
            if let Some(clause) = clause_of(&upper) {
                frame.clause = clause;
                frame.between = false;
            }
        }
        match upper.as_str() {
            "BETWEEN" => frame.between = true,
            "AND" => frame.between = false,
            "CASE" => frame.case_depth += 1,
            "END" => frame.case_depth = frame.case_depth.saturating_sub(1),
            _ => {}
        }
        frame.first = false;
    }

    /// Comments are copied verbatim. A comment that began a line in the
    /// input begins a line in the output, aligned with the code after it.
    /// Code never follows a line comment on the same line.
    fn comment(&mut self, i: usize) {
        let token = self.token(i);
        let next_on_new_line = self
            .parsed
            .tokens
            .get(i + 1)
            .is_some_and(|t| t.newline_before);
        let break_after = token.kind == Kind::LineComment || (next_on_new_line && !self.compact);
        let pending = self.pending.take();
        let (carry, fallback) = if self.out.is_empty() {
            (pending, self.cont_indent())
        } else if token.newline_before && (!self.compact || pending.is_some()) {
            let indent = self
                .next_code(i)
                .and_then(|j| self.decide(j))
                .or(pending.map(|p| p.indent))
                .unwrap_or_else(|| self.cont_indent());
            self.newline(Break {
                indent,
                blank: pending.is_some_and(|p| p.blank),
            });
            (None, indent)
        } else {
            let after_separator = self
                .last
                .is_some_and(|l| matches!(self.token(l).kind, Kind::Comma | Kind::Semicolon));
            if token.space_before || after_separator {
                self.out.push(' ');
            }
            (pending, self.cont_indent())
        };
        self.out.push_str(&self.src[token.start..token.end]);
        self.last = Some(i);
        self.pending = if break_after {
            Some(carry.unwrap_or(Break {
                indent: fallback,
                blank: false,
            }))
        } else {
            carry
        };
    }
}

// ---------------------------------------------------------------------------
// Formatter adapter

/// SQL as a [`Formatter`]. Pretty print lays out clauses; minify puts the
/// statement on as few lines as comments allow; validate checks that the
/// text tokenizes and brackets balance (it is not a grammar check).
///
/// The whole input is formatted, so surrounding whitespace is dropped; use
/// [`run_sql`] for documents and selections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlFormatter {
    /// Line ending for introduced line breaks.
    pub newline: &'static str,
    /// Written after every introduced line break, before the indentation.
    pub line_prefix: String,
}

impl Default for SqlFormatter {
    fn default() -> Self {
        Self {
            newline: "\n",
            line_prefix: String::new(),
        }
    }
}

impl SqlFormatter {
    fn run(&self, input: &str, compact: bool) -> Result<String, Diagnostic> {
        match input.strip_prefix(BOM) {
            Some(body) => render(body, self.newline, &self.line_prefix, compact)
                .map(|out| format!("{BOM}{out}"))
                .map_err(|d| d.shifted(input, BOM.len_utf8()).unwrap_or(d)),
            None => render(input, self.newline, &self.line_prefix, compact),
        }
    }
}

impl Formatter for SqlFormatter {
    fn pretty_print(&self, input: &str) -> Result<String, Diagnostic> {
        self.run(input, false)
    }

    fn minify(&self, input: &str) -> Result<String, Diagnostic> {
        self.run(input, true)
    }

    fn validate(&self, input: &str) -> Result<(), Diagnostic> {
        let body = input.strip_prefix(BOM).unwrap_or(input);
        let offset = input.len() - body.len();
        parse(body)
            .map(drop)
            .map_err(|d| d.shifted(input, offset).unwrap_or(d))
    }
}

/// Pretty-print SQL text with `\n` line endings.
pub fn format(input: &str) -> Result<String, Diagnostic> {
    SqlFormatter::default().pretty_print(input)
}

// ---------------------------------------------------------------------------
// Document entry point

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqlOutcome {
    /// The command succeeded. `changed` is false for validation and for
    /// output identical to the input; `result` then carries no edit.
    Applied {
        command: Command,
        /// Byte range handed to the formatter.
        range: Selection,
        result: CommandResult,
        changed: bool,
    },
    /// The SQL cannot be formatted safely. Document coordinates.
    Rejected {
        command: Command,
        range: Selection,
        diagnostic: Diagnostic,
    },
    /// The target holds only whitespace.
    Empty { command: Command, range: Selection },
}

impl SqlOutcome {
    /// The single edit to commit as one undo action, checked against the
    /// live document. Rejected and empty targets never edit.
    pub fn into_edit(self, current: Version) -> Result<Option<Edit>, CommandError> {
        match self {
            SqlOutcome::Applied { result, .. } => result.into_edit(current),
            SqlOutcome::Rejected { .. } | SqlOutcome::Empty { .. } => Ok(None),
        }
    }

    /// A status bar message. Never requires a modal dialog.
    pub fn status_message(&self) -> String {
        match self {
            SqlOutcome::Applied {
                command, changed, ..
            } => match (command, changed) {
                (Command::Validate, _) => "SQL tokens and brackets are well formed".to_owned(),
                (Command::PrettyPrint, true) => "Formatted SQL".to_owned(),
                (Command::PrettyPrint, false) => "SQL is already formatted".to_owned(),
                (Command::Minify, true) => "Minified SQL".to_owned(),
                (Command::Minify, false) => "SQL is already minified".to_owned(),
            },
            SqlOutcome::Rejected {
                command,
                diagnostic,
                ..
            } => match command {
                Command::PrettyPrint => format!("Cannot format SQL: {diagnostic}"),
                Command::Minify => format!("Cannot minify SQL: {diagnostic}"),
                Command::Validate => format!("Invalid SQL: {diagnostic}"),
            },
            SqlOutcome::Empty { .. } => "No SQL to format".to_owned(),
        }
    }
}

/// The target without a leading BOM and surrounding whitespace.
fn content_range(text: &str, target: &Selection) -> Selection {
    let slice = &text[target.clone()];
    let after_bom = slice.strip_prefix(BOM).unwrap_or(slice);
    let trimmed_start = after_bom.trim_start_matches(SQL_WS);
    let start = target.start + (slice.len() - trimmed_start.len());
    start..start + trimmed_start.trim_end_matches(SQL_WS).len()
}

fn first_newline(text: &str) -> Option<&'static str> {
    let rest = &text[text.find(['\r', '\n'])?..];
    Some(if rest.starts_with("\r\n") {
        "\r\n"
    } else if rest.starts_with('\r') {
        "\r"
    } else {
        "\n"
    })
}

/// Spaces and tabs before `start` on its line, when nothing else precedes it.
fn line_prefix(text: &str, start: usize) -> &str {
    let line_start = text[..start].rfind(['\n', '\r']).map_or(0, |i| i + 1);
    let lead = &text[line_start..start];
    let lead = lead.strip_prefix(BOM).unwrap_or(lead);
    if lead.bytes().all(|b| b == b' ' || b == b'\t') {
        lead
    } else {
        ""
    }
}

/// Run a SQL command on a snapshot without touching the document.
///
/// Errors: [`CommandError::InvalidSelection`] for a range that is out of
/// bounds or splits a character. Unformattable SQL is a
/// [`SqlOutcome::Rejected`], never an edit.
pub fn run_sql(snapshot: &Snapshot<'_>, command: Command) -> Result<SqlOutcome, CommandError> {
    let text = snapshot.text;
    let target = match &snapshot.selection {
        Some(range) if text.get(range.clone()).is_none() => {
            return Err(CommandError::InvalidSelection)
        }
        Some(range) if !range.is_empty() => range.clone(),
        _ => 0..text.len(),
    };
    let range = content_range(text, &target);
    if range.is_empty() {
        return Ok(SqlOutcome::Empty {
            command,
            range: target,
        });
    }
    let content = &text[range.clone()];
    let formatter = SqlFormatter {
        newline: first_newline(content)
            .or_else(|| first_newline(text))
            .unwrap_or("\n"),
        line_prefix: line_prefix(text, range.start).to_owned(),
    };
    let scoped = Snapshot {
        version: snapshot.version,
        text,
        selection: Some(range.clone()),
    };
    match scoped.run(command, &formatter) {
        Ok(result) => {
            let changed = matches!(result.clone().into_edit(snapshot.version), Ok(Some(_)));
            Ok(SqlOutcome::Applied {
                command,
                range,
                result,
                changed,
            })
        }
        Err(CommandError::Diagnostic(relative)) => Ok(SqlOutcome::Rejected {
            command,
            diagnostic: relative.shifted(text, range.start).unwrap_or(relative),
            range,
        }),
        Err(other) => Err(other),
    }
}

/// Format SQL in the selection or the whole document.
pub fn format_sql(snapshot: &Snapshot<'_>) -> Result<SqlOutcome, CommandError> {
    run_sql(snapshot, Command::PrettyPrint)
}

#[cfg(test)]
mod tests;
