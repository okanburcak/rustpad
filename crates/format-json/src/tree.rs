//! A lossless JSON tree for exploration.
//!
//! Every node records the byte range of its literal token (or of the whole
//! container, delimiters included) in the parsed input, and object members
//! record the byte range of their quoted key. Duplicate keys are kept in
//! document order and numbered, so each occurrence stays addressable. The
//! tree never rewrites or normalizes text: number spellings, escapes and
//! whitespace stay in the source and are referenced only through offsets.
//!
//! Invalid input is reported with exactly the diagnostic of [`validate`].
//! Work is bounded by [`Limits`]; the parser uses an explicit stack, so deep
//! nesting cannot overflow the call stack.

use std::collections::HashMap;
use std::ops::Range;

use super::{validate, Diagnostic};

/// The JSON value type of a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Object,
    Array,
    String,
    Number,
    Bool,
    Null,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Object => "object",
            Kind::Array => "array",
            Kind::String => "string",
            Kind::Number => "number",
            Kind::Bool => "boolean",
            Kind::Null => "null",
        }
    }

    pub fn is_container(self) -> bool {
        matches!(self, Kind::Object | Kind::Array)
    }
}

/// Bounds on the work driven by document size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Inputs longer than this are rejected before parsing.
    pub max_bytes: usize,
    /// Maximum number of values (nodes) in the tree.
    pub max_nodes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_bytes: 16 * 1024 * 1024,
            max_nodes: 1_000_000,
        }
    }
}

/// The key of an object member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    /// Byte range of the quoted key token, quotes included.
    pub raw: Range<usize>,
    /// The decoded key. Lone surrogate escapes stay in their escaped form.
    pub name: String,
    /// 1-based position among sibling members with the same decoded name.
    pub occurrence: usize,
    /// Number of sibling members with the same decoded name.
    pub count: usize,
}

impl Key {
    pub fn is_duplicate(&self) -> bool {
        self.count > 1
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub kind: Kind,
    pub parent: Option<usize>,
    /// Child node IDs in document order.
    pub children: Vec<usize>,
    /// Present for object members.
    pub key: Option<Key>,
    /// Position within the parent: the array index for array items.
    pub index: usize,
    pub depth: usize,
    /// Byte range of the value: the literal token, or the container from its
    /// opening to its closing delimiter.
    pub span: Range<usize>,
}

impl Node {
    /// Where the node starts in the source: its key for members.
    pub fn start(&self) -> usize {
        self.key
            .as_ref()
            .map_or(self.span.start, |key| key.raw.start)
    }

    /// The key (if any) through the end of the value.
    pub fn member_span(&self) -> Range<usize> {
        self.start()..self.span.end
    }
}

/// One step of a path from the root. Paths stay unambiguous with duplicate
/// keys because each key step carries its occurrence.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Segment {
    Key { name: String, occurrence: usize },
    Index(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tree {
    nodes: Vec<Node>,
}

impl Tree {
    pub const ROOT: usize = 0;

    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    pub fn node(&self, id: usize) -> Option<&Node> {
        self.nodes.get(id)
    }

    pub fn root(&self) -> &Node {
        &self.nodes[Self::ROOT]
    }

    /// Number of values. A tree always has a root.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The path from the root to `id`.
    pub fn path(&self, id: usize) -> Option<Vec<Segment>> {
        let mut node = self.nodes.get(id)?;
        let mut path = Vec::with_capacity(node.depth);
        while let Some(parent) = node.parent {
            path.push(match &node.key {
                Some(key) => Segment::Key {
                    name: key.name.clone(),
                    occurrence: key.occurrence,
                },
                None => Segment::Index(node.index),
            });
            node = &self.nodes[parent];
        }
        path.reverse();
        Some(path)
    }

    /// The node at `path`, if it still exists.
    pub fn find(&self, path: &[Segment]) -> Option<usize> {
        let mut id = Self::ROOT;
        for segment in path {
            let node = self.nodes.get(id)?;
            id = match (node.kind, segment) {
                (Kind::Object, Segment::Key { name, occurrence }) => {
                    node.children.iter().copied().find(|&child| {
                        self.nodes[child]
                            .key
                            .as_ref()
                            .is_some_and(|k| &k.name == name && k.occurrence == *occurrence)
                    })?
                }
                (Kind::Array, Segment::Index(index)) => *node.children.get(*index)?,
                _ => return None,
            };
        }
        Some(id)
    }

    /// A readable path such as `$.items[0].tag#2`, where `#n` numbers a
    /// duplicate key occurrence.
    pub fn path_label(&self, id: usize) -> Option<String> {
        let mut ids = Vec::new();
        let mut node = self.nodes.get(id)?;
        let mut current = id;
        while let Some(parent) = node.parent {
            ids.push(current);
            current = parent;
            node = &self.nodes[parent];
        }
        let mut label = String::from("$");
        for &id in ids.iter().rev() {
            let node = &self.nodes[id];
            match &node.key {
                Some(key) => {
                    let plain = !key.name.is_empty()
                        && !key.name.starts_with(|c: char| c.is_ascii_digit())
                        && key.name.chars().all(|c| c.is_alphanumeric() || c == '_');
                    if plain {
                        label.push('.');
                        label.push_str(&key.name);
                    } else {
                        label.push_str("[\"");
                        for c in key.name.chars() {
                            match c {
                                '"' => label.push_str("\\\""),
                                '\\' => label.push_str("\\\\"),
                                c if c.is_control() => label.extend(c.escape_default()),
                                c => label.push(c),
                            }
                        }
                        label.push_str("\"]");
                    }
                    if key.is_duplicate() {
                        label.push_str(&format!("#{}", key.occurrence));
                    }
                }
                None => label.push_str(&format!("[{}]", node.index)),
            }
        }
        Some(label)
    }
}

/// Parse `input` into a tree with the default [`Limits`].
pub fn parse_tree(input: &str) -> Result<Tree, Diagnostic> {
    parse_tree_with(input, Limits::default())
}

/// Parse `input` into a tree. Offsets are relative to `input`.
pub fn parse_tree_with(input: &str, limits: Limits) -> Result<Tree, Diagnostic> {
    if input.len() > limits.max_bytes {
        return Err(Diagnostic {
            line: 1,
            column: 1,
            message: format!(
                "JSON is too large for the tree view ({} bytes, limit {} bytes)",
                input.len(),
                limits.max_bytes
            ),
        });
    }
    // The validator is the single source of syntax diagnostics.
    validate(input)?;
    Builder {
        input,
        pos: 0,
        nodes: Vec::new(),
        limits,
    }
    .build()
}

/// Decode a JSON string token. The quotes are optional, so a truncated
/// prefix of a token can be decoded for a preview. Escapes that do not form a
/// Unicode scalar (lone surrogates) are kept in their `\uXXXX` form so that
/// decoding is never lossy and distinct keys never collide.
pub fn decode_string(token: &str) -> String {
    let inner = token.strip_prefix('"').unwrap_or(token);
    let inner = inner.strip_suffix('"').unwrap_or(inner);
    let mut out = String::with_capacity(inner.len());
    let mut rest = inner;
    while let Some(i) = rest.find('\\') {
        out.push_str(&rest[..i]);
        rest = &rest[i + 1..];
        match rest.chars().next() {
            Some('u') => {
                let Some(high) = hex4(&rest[1..]) else {
                    out.push('\\');
                    continue;
                };
                rest = &rest[5..];
                if (0xD800..0xDC00).contains(&high) {
                    let low = rest
                        .strip_prefix("\\u")
                        .and_then(hex4)
                        .filter(|low| (0xDC00..0xE000).contains(low));
                    if let Some(low) = low {
                        let scalar = 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00);
                        if let Some(c) = char::from_u32(scalar) {
                            out.push(c);
                            rest = &rest[6..];
                            continue;
                        }
                    }
                }
                match char::from_u32(high) {
                    Some(c) => out.push(c),
                    None => out.push_str(&format!("\\u{high:04X}")),
                }
            }
            Some(c) => {
                out.push(match c {
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    other => other,
                });
                rest = &rest[c.len_utf8()..];
            }
            None => out.push('\\'),
        }
    }
    out.push_str(rest);
    out
}

fn hex4(s: &str) -> Option<u32> {
    let digits = s.get(..4)?;
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

/// One-based scalar coordinates, matching the validator.
fn location(input: &str, pos: usize, message: &str) -> Diagnostic {
    let mut line = 1;
    let mut column = 1;
    let mut chars = input[..pos.min(input.len())].chars().peekable();
    while let Some(c) = chars.next() {
        if matches!(c, '\r' | '\n') {
            if c == '\r' {
                chars.next_if_eq(&'\n');
            }
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    Diagnostic {
        line,
        column,
        message: message.into(),
    }
}

/// Builds the tree from input that already passed validation.
struct Builder<'a> {
    input: &'a str,
    pos: usize,
    nodes: Vec<Node>,
    limits: Limits,
}

impl Builder<'_> {
    fn error(&self, message: &str) -> Diagnostic {
        location(self.input, self.pos, message)
    }

    fn peek(&self) -> Option<u8> {
        self.input.as_bytes().get(self.pos).copied()
    }

    fn take(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn build(mut self) -> Result<Tree, Diagnostic> {
        if self.input.starts_with('\u{feff}') {
            self.pos = '\u{feff}'.len_utf8();
        }
        self.ws();
        // Open nonempty containers.
        let mut stack: Vec<usize> = Vec::new();
        let mut key = None;
        'value: loop {
            let id = self.push(stack.last().copied(), key.take())?;
            match self.peek() {
                Some(open @ (b'{' | b'[')) => {
                    let close = if open == b'{' { b'}' } else { b']' };
                    self.pos += 1;
                    self.ws();
                    if !self.take(close) {
                        stack.push(id);
                        if open == b'{' {
                            key = Some(self.key()?);
                        }
                        continue 'value;
                    }
                }
                Some(b'"') => self.skip_string()?,
                Some(b'-' | b'0'..=b'9') => {
                    while matches!(
                        self.peek(),
                        Some(b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
                    ) {
                        self.pos += 1;
                    }
                }
                Some(b't' | b'n') => self.pos += 4,
                Some(b'f') => self.pos += 5,
                _ => return Err(self.error("Expected a JSON value")),
            }
            self.nodes[id].span.end = self.pos;
            self.ws();
            while let Some(&top) = stack.last() {
                let object = self.nodes[top].kind == Kind::Object;
                if self.take(b',') {
                    self.ws();
                    if object {
                        key = Some(self.key()?);
                    }
                    continue 'value;
                }
                if !self.take(if object { b'}' } else { b']' }) {
                    return Err(self.error(if object {
                        "Expected ',' or '}'"
                    } else {
                        "Expected ',' or ']'"
                    }));
                }
                self.nodes[top].span.end = self.pos;
                stack.pop();
                self.ws();
            }
            break;
        }
        if self.pos != self.input.len() || self.nodes.is_empty() {
            return Err(self.error("Unexpected text after JSON value"));
        }
        self.number_duplicates();
        Ok(Tree { nodes: self.nodes })
    }

    fn push(
        &mut self,
        parent: Option<usize>,
        key: Option<(Range<usize>, String)>,
    ) -> Result<usize, Diagnostic> {
        if self.nodes.len() >= self.limits.max_nodes {
            return Err(self.error(&format!(
                "JSON has more than {} values, the tree view limit",
                self.limits.max_nodes
            )));
        }
        let kind = match self.peek() {
            Some(b'{') => Kind::Object,
            Some(b'[') => Kind::Array,
            Some(b'"') => Kind::String,
            Some(b'-' | b'0'..=b'9') => Kind::Number,
            Some(b't' | b'f') => Kind::Bool,
            Some(b'n') => Kind::Null,
            _ => return Err(self.error("Expected a JSON value")),
        };
        let id = self.nodes.len();
        let (index, depth) = match parent {
            Some(parent) => {
                let node = &mut self.nodes[parent];
                node.children.push(id);
                (node.children.len() - 1, node.depth + 1)
            }
            None => (0, 0),
        };
        self.nodes.push(Node {
            kind,
            parent,
            children: Vec::new(),
            key: key.map(|(raw, name)| Key {
                raw,
                name,
                occurrence: 1,
                count: 1,
            }),
            index,
            depth,
            span: self.pos..self.pos,
        });
        Ok(id)
    }

    fn key(&mut self) -> Result<(Range<usize>, String), Diagnostic> {
        let start = self.pos;
        self.skip_string()?;
        let raw = start..self.pos;
        let name = decode_string(&self.input[raw.clone()]);
        self.ws();
        if !self.take(b':') {
            return Err(self.error("Expected ':' after object key"));
        }
        self.ws();
        Ok((raw, name))
    }

    fn skip_string(&mut self) -> Result<(), Diagnostic> {
        if !self.take(b'"') {
            return Err(self.error("Expected a quoted object key"));
        }
        loop {
            match self.peek() {
                None => return Err(self.error("Unterminated string")),
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(());
                }
                // Escapes are ASCII; `\u` digits are scanned as plain bytes.
                Some(b'\\') => self.pos += 2,
                Some(_) => self.pos += 1,
            }
        }
    }

    fn number_duplicates(&mut self) {
        for id in 0..self.nodes.len() {
            if self.nodes[id].kind != Kind::Object {
                continue;
            }
            let children = std::mem::take(&mut self.nodes[id].children);
            let mut counts: HashMap<String, usize> = HashMap::new();
            for &child in &children {
                if let Some(key) = self.nodes[child].key.as_mut() {
                    let seen = counts.entry(key.name.clone()).or_insert(0);
                    *seen += 1;
                    key.occurrence = *seen;
                }
            }
            for &child in &children {
                if let Some(key) = self.nodes[child].key.as_mut() {
                    key.count = counts.get(&key.name).copied().unwrap_or(1);
                }
            }
            self.nodes[id].children = children;
        }
    }
}

#[cfg(test)]
mod t067_tests {
    use super::*;

    const NESTED: &str = "{\n  \"items\": [\n    {\"id\": 1, \"tag\": \"a\", \"tag\": \"b\"},\n    [1.50e+2, -0, true, null]\n  ],\n  \"items\": {\"tag\": \"z\"},\n  \"\\u0074ag\": 3,\n  \"tag\": 4\n}";

    fn text<'a>(input: &'a str, range: &Range<usize>) -> &'a str {
        &input[range.clone()]
    }

    fn seg(name: &str, occurrence: usize) -> Segment {
        Segment::Key {
            name: name.into(),
            occurrence,
        }
    }

    #[test]
    fn t067_nested_tree_keeps_duplicate_keys_and_offsets() {
        let tree = parse_tree(NESTED).unwrap();
        let root = tree.root();
        assert_eq!(root.kind, Kind::Object);
        assert_eq!(root.span, 0..NESTED.len());
        assert_eq!(root.children.len(), 4);

        let second_tag = tree
            .find(&[seg("items", 1), Segment::Index(0), seg("tag", 2)])
            .unwrap();
        let node = tree.node(second_tag).unwrap();
        assert_eq!(node.kind, Kind::String);
        assert_eq!(text(NESTED, &node.span), "\"b\"");
        assert_eq!(text(NESTED, &node.member_span()), "\"tag\": \"b\"");
        let key = node.key.as_ref().unwrap();
        assert_eq!((key.occurrence, key.count), (2, 2));
        // The exact occurrence: the second "tag" in the source.
        let first = NESTED.find("\"tag\": \"a\"").unwrap();
        assert!(key.raw.start > first);
        assert_eq!(
            tree.path_label(second_tag).as_deref(),
            Some("$.items#1[0].tag#2")
        );
        assert_eq!(
            tree.path(second_tag).and_then(|p| tree.find(&p)),
            Some(second_tag)
        );

        // The second "items" member is a different node with its own type.
        let items2 = tree.find(&[seg("items", 2)]).unwrap();
        assert_eq!(tree.node(items2).unwrap().kind, Kind::Object);
        let z = tree.find(&[seg("items", 2), seg("tag", 1)]).unwrap();
        assert_eq!(text(NESTED, &tree.node(z).unwrap().span), "\"z\"");
        assert_eq!(tree.node(z).unwrap().key.as_ref().unwrap().count, 1);

        // Escaped and plain spellings of one key are duplicates.
        let escaped = tree.find(&[seg("tag", 1)]).unwrap();
        let plain = tree.find(&[seg("tag", 2)]).unwrap();
        let escaped_key = tree.node(escaped).unwrap().key.clone().unwrap();
        assert_eq!(text(NESTED, &escaped_key.raw), "\"\\u0074ag\"");
        assert_eq!(escaped_key.count, 2);
        assert_eq!(text(NESTED, &tree.node(plain).unwrap().span), "4");

        // Literal tokens are referenced verbatim.
        let array = tree.find(&[seg("items", 1), Segment::Index(1)]).unwrap();
        let tokens: Vec<_> = tree
            .node(array)
            .unwrap()
            .children
            .iter()
            .map(|&c| {
                (
                    tree.node(c).unwrap().kind,
                    text(NESTED, &tree.node(c).unwrap().span),
                )
            })
            .collect();
        assert_eq!(
            tokens,
            [
                (Kind::Number, "1.50e+2"),
                (Kind::Number, "-0"),
                (Kind::Bool, "true"),
                (Kind::Null, "null"),
            ]
        );
        assert_eq!(tree.find(&[seg("items", 3)]), None);
        assert_eq!(tree.find(&[Segment::Index(0)]), None);
    }

    #[test]
    fn t067_every_span_is_standalone_json() {
        let tree = parse_tree(NESTED).unwrap();
        for (id, node) in tree.nodes().iter().enumerate() {
            validate(text(NESTED, &node.span)).unwrap_or_else(|d| panic!("node {id}: {d:?}"));
            if let Some(parent) = node.parent {
                let parent = tree.node(parent).unwrap();
                assert!(parent.span.start < node.start() && node.span.end < parent.span.end);
                assert_eq!(node.depth, parent.depth + 1);
            }
            if let Some(key) = &node.key {
                assert!(text(NESTED, &key.raw).starts_with('"'));
                assert!(key.raw.end <= node.span.start);
            }
        }
        // Node IDs follow document order.
        let starts: Vec<_> = tree.nodes().iter().map(Node::start).collect();
        assert!(starts.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn t067_invalid_input_uses_validator_diagnostics() {
        for input in [
            "",
            "{\"a\": [1, 2,]}",
            "{\n  \"a\": 1,\n}",
            "[1 2]",
            "{\"a\" 1}",
            "\u{feff}{\"a\":}",
            "\"abc",
            "[1] x",
        ] {
            assert_eq!(
                parse_tree(input).unwrap_err(),
                validate(input).unwrap_err(),
                "{input:?}"
            );
        }
    }

    #[test]
    fn t067_decode_keys_without_loss() {
        assert_eq!(decode_string(r#""a\"b\\c\/\n\t""#), "a\"b\\c/\n\t");
        assert_eq!(decode_string(r#""\ud83d\ude00 \u00e7""#), "😀 ç");
        // Lone surrogates stay escaped instead of becoming U+FFFD.
        assert_eq!(decode_string(r#""\ud800""#), "\\uD800");
        assert_eq!(decode_string(r#""\udc00x""#), "\\uDC00x");
        let tree = parse_tree(r#"{"\ud800": 1, "\udc00": 2, "😀": 3, "\ud83d\ude00": 4}"#).unwrap();
        let counts: Vec<_> = tree
            .root()
            .children
            .iter()
            .map(|&c| {
                let key = tree.node(c).unwrap().key.as_ref().unwrap();
                (key.occurrence, key.count)
            })
            .collect();
        assert_eq!(counts, [(1, 1), (1, 1), (1, 2), (2, 2)]);
    }

    #[test]
    fn t067_bom_crlf_and_scalars() {
        let input = "\u{feff}\r\n[\"ş\", {}]\r\n";
        let tree = parse_tree(input).unwrap();
        assert_eq!(text(input, &tree.root().span), "[\"ş\", {}]");
        let empty = tree.root().children[1];
        assert_eq!(text(input, &tree.node(empty).unwrap().span), "{}");
        assert!(tree.node(empty).unwrap().children.is_empty());
        let scalar = parse_tree("  -1.5E-3 ").unwrap();
        assert_eq!(scalar.len(), 1);
        assert_eq!(scalar.root().span, 2..9);
        assert_eq!(scalar.path_label(Tree::ROOT).as_deref(), Some("$"));
        let odd = parse_tree(r#"{"a b": {"0": [true]}}"#).unwrap();
        let leaf = odd
            .find(&[seg("a b", 1), seg("0", 1), Segment::Index(0)])
            .unwrap();
        assert_eq!(
            odd.path_label(leaf).as_deref(),
            Some("$[\"a b\"][\"0\"][0]")
        );
    }

    #[test]
    fn t067_limits_bound_work() {
        let limits = Limits {
            max_bytes: 10,
            max_nodes: 100,
        };
        let err = parse_tree_with("[1, 2, 3, 4, 5]", limits).unwrap_err();
        assert_eq!((err.line, err.column), (1, 1));
        assert!(err.message.contains("too large"));
        let limits = Limits {
            max_bytes: 100,
            max_nodes: 3,
        };
        assert_eq!(parse_tree_with("[1, 2]", limits).unwrap().len(), 3);
        let err = parse_tree_with("[1, 2,\n 3]", limits).unwrap_err();
        assert_eq!((err.line, err.column), (2, 2));
        assert!(err.message.contains("limit"));
    }

    #[test]
    fn t067_deep_nesting_uses_explicit_stack() {
        let input = format!("{}0{}", "[".repeat(50_000), "]".repeat(50_000));
        let tree = parse_tree(&input).unwrap();
        assert_eq!(tree.len(), 50_001);
        assert_eq!(tree.nodes()[50_000].depth, 50_000);
        let path = tree.path(50_000).unwrap();
        assert_eq!(tree.find(&path), Some(50_000));
    }
}
