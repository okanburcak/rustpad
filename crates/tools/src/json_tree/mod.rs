//! Explore JSON as a tree (T067).
//!
//! [`JsonTreeModel`] is a read-only view model for the Tools panel. It parses
//! an immutable UTF-8 snapshot (the non-empty selection when the tree is
//! opened, otherwise the whole document) into expandable rows showing key,
//! type, value preview and source location. Duplicate keys are kept and
//! numbered, so every occurrence is addressable and navigation selects that
//! exact occurrence.
//!
//! The model never produces an [`rustpad_contracts::Edit`]: expanding,
//! collapsing, selecting and refreshing only change panel state. Navigation
//! returns byte ranges for the GTK thread to select, and only after checking
//! that the editor is still at the revision the tree was built from.
//!
//! Workflow for the GTK caller:
//! 1. [`JsonTreeModel::open`] when the user invokes the tool. This decides the
//!    scope from the editor selection.
//! 2. [`JsonTreeModel::refresh`] whenever the document revision changes
//!    (edit, undo, redo, reload). It ignores the editor selection, because
//!    navigation itself moves the selection; a range scope must be passed in
//!    explicitly (for example tracked by text marks).
//! 3. [`JsonTreeModel::navigate`] when a row is activated. A stale or wrong
//!    document error means: refresh, then retry with
//!    [`JsonTreeModel::navigate_selected`], which resolves the remembered path.
//!
//! Expansion and selection are remembered by path (with duplicate key
//! occurrences), so they survive refreshes, invalid intermediate states and
//! undo. Nothing is written to disk or session state.

use std::collections::HashSet;

use rustpad_contracts::{CommandError, Diagnostic, DocumentId, Selection, Snapshot, Version};
use rustpad_format_json::tree::{self as json, Tree};

pub use rustpad_format_json::tree::{Kind, Limits, Segment};

/// Maximum characters shown for a key or value preview.
pub const PREVIEW_CHARS: usize = 80;

/// What the tree covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    Document,
    /// A byte range of the document, e.g. JSON selected inside a log.
    Range(Selection),
}

impl Scope {
    /// A non-empty selection, otherwise the whole document.
    pub fn from_selection(selection: Option<&Selection>) -> Self {
        match selection {
            Some(range) if !range.is_empty() => Scope::Range(range.clone()),
            _ => Scope::Document,
        }
    }
}

/// A node of the current tree. Invalidated by every rebuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NodeRef {
    generation: u64,
    index: usize,
}

/// A position in the whole document. Line and column are one-based and
/// count Unicode scalars; CRLF is one line break (as in diagnostics).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    pub byte: usize,
    pub line: usize,
    pub column: usize,
}

/// One visible row of the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub node: NodeRef,
    pub depth: usize,
    /// Decoded key preview for object members.
    pub key: Option<String>,
    /// `(occurrence, count)` when the key is repeated among its siblings.
    pub duplicate: Option<(usize, usize)>,
    /// Index for array items.
    pub index: Option<usize>,
    pub kind: Kind,
    /// Literal tokens verbatim, decoded string preview, or a member count.
    pub value: String,
    /// Where the member (its key) or value starts.
    pub location: Location,
    pub path: String,
    pub expandable: bool,
    pub expanded: bool,
}

impl Row {
    /// Key column text: `"name"`, `"name" (2 of 3)`, `[4]`, or `(root)`.
    pub fn key_label(&self) -> String {
        match (&self.key, self.index) {
            (Some(key), _) => match self.duplicate {
                Some((occurrence, count)) => format!("\"{key}\" ({occurrence} of {count})"),
                None => format!("\"{key}\""),
            },
            (None, Some(index)) => format!("[{index}]"),
            (None, None) => "(root)".to_owned(),
        }
    }

    pub fn type_label(&self) -> &'static str {
        self.kind.label()
    }

    /// Location column text, e.g. `12:5`.
    pub fn location_label(&self) -> String {
        format!("{}:{}", self.location.line, self.location.column)
    }
}

/// Where to move the editor selection for a node. Whole-document offsets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Navigation {
    pub node: NodeRef,
    /// Key through value for members, otherwise the value. This is the text
    /// to select; for a duplicate key it is that exact occurrence.
    pub select: Selection,
    pub value: Selection,
    pub key: Option<Selection>,
    pub location: Location,
}

/// Result of [`JsonTreeModel::open`] or [`JsonTreeModel::refresh`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refresh {
    /// Same document, revision and scope: nothing was reparsed.
    Unchanged,
    Built {
        nodes: usize,
    },
    /// The scoped text is not valid JSON. Whole-document coordinates.
    Invalid(Diagnostic),
}

#[derive(Clone, Debug)]
enum Content {
    Empty,
    Ready(Ready),
    Invalid(Diagnostic),
}

#[derive(Clone, Debug)]
struct Ready {
    tree: Tree,
    /// Offset of the parsed text in the document.
    origin: usize,
    /// Per node: location of the member start.
    locations: Vec<Location>,
    /// Per node: key preview and value preview.
    keys: Vec<Option<String>>,
    values: Vec<String>,
}

/// Read-only JSON tree panel state for one document.
#[derive(Clone, Debug)]
pub struct JsonTreeModel {
    limits: Limits,
    generation: u64,
    version: Option<Version>,
    scope: Scope,
    content: Content,
    expanded: HashSet<Vec<Segment>>,
    selected: Option<Vec<Segment>>,
}

impl Default for JsonTreeModel {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonTreeModel {
    pub fn new() -> Self {
        Self::with_limits(Limits::default())
    }

    pub fn with_limits(limits: Limits) -> Self {
        Self {
            limits,
            generation: 0,
            version: None,
            scope: Scope::Document,
            content: Content::Empty,
            expanded: HashSet::new(),
            selected: None,
        }
    }

    /// The document version the tree describes.
    pub fn version(&self) -> Option<Version> {
        self.version
    }

    pub fn document(&self) -> Option<DocumentId> {
        self.version.map(|v| v.document)
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    pub fn diagnostic(&self) -> Option<&Diagnostic> {
        match &self.content {
            Content::Invalid(diagnostic) => Some(diagnostic),
            _ => None,
        }
    }

    pub fn node_count(&self) -> usize {
        match &self.content {
            Content::Ready(ready) => ready.tree.len(),
            _ => 0,
        }
    }

    /// A status bar message. Never requires a modal dialog.
    pub fn status_message(&self) -> String {
        match &self.content {
            Content::Empty => "No JSON tree".to_owned(),
            Content::Ready(ready) => match ready.tree.len() {
                1 => "JSON tree: 1 value".to_owned(),
                n => format!("JSON tree: {n} values"),
            },
            Content::Invalid(diagnostic) => format!("Invalid JSON: {diagnostic}"),
        }
    }

    /// Open the tree for a snapshot, as when the user invokes the tool. The
    /// non-empty selection becomes the scope. Expansion and selection reset
    /// unless the same document is reopened with the same scope.
    ///
    /// An out-of-bounds or character-splitting selection is rejected with
    /// [`CommandError::InvalidSelection`] and the model is left unchanged.
    pub fn open(&mut self, snapshot: &Snapshot<'_>) -> Result<Refresh, CommandError> {
        let scope = Scope::from_selection(snapshot.selection.as_ref());
        let same = self.document() == Some(snapshot.version.document) && self.scope == scope;
        if !same {
            check_scope(snapshot.text, &scope)?;
            self.expanded.clear();
            self.expanded.insert(Vec::new());
            self.selected = None;
        }
        self.rebuild(snapshot, scope, same)
    }

    /// Rebuild after a revision change. The editor selection in `snapshot`
    /// is ignored. `scope` replaces the current scope when given; a range
    /// scope otherwise keeps its byte range, which the caller should update
    /// when text before or inside it changes.
    ///
    /// Errors leave the model unchanged: [`CommandError::WrongDocument`] when
    /// the snapshot belongs to another document (use [`Self::open`]) and
    /// [`CommandError::InvalidSelection`] when the range no longer fits.
    pub fn refresh(
        &mut self,
        snapshot: &Snapshot<'_>,
        scope: Option<Scope>,
    ) -> Result<Refresh, CommandError> {
        if self.document() != Some(snapshot.version.document) {
            return Err(CommandError::WrongDocument);
        }
        let scope = scope.unwrap_or_else(|| self.scope.clone());
        check_scope(snapshot.text, &scope)?;
        self.rebuild(snapshot, scope, true)
    }

    fn rebuild(
        &mut self,
        snapshot: &Snapshot<'_>,
        scope: Scope,
        allow_unchanged: bool,
    ) -> Result<Refresh, CommandError> {
        let range = check_scope(snapshot.text, &scope)?;
        if allow_unchanged
            && self.version == Some(snapshot.version)
            && self.scope == scope
            && !matches!(self.content, Content::Empty)
        {
            return Ok(Refresh::Unchanged);
        }
        let text = snapshot.text;
        let content = match json::parse_tree_with(&text[range.clone()], self.limits) {
            Ok(tree) => Content::Ready(Ready::new(text, range.start, tree)),
            Err(relative) => {
                let relative = crate::from_json(relative);
                Content::Invalid(relative.shifted(text, range.start).unwrap_or(relative))
            }
        };
        self.generation += 1;
        self.version = Some(snapshot.version);
        self.scope = scope;
        self.content = content;
        Ok(match &self.content {
            Content::Ready(ready) => Refresh::Built {
                nodes: ready.tree.len(),
            },
            Content::Invalid(diagnostic) => Refresh::Invalid(diagnostic.clone()),
            Content::Empty => Refresh::Unchanged,
        })
    }

    fn ready(&self) -> Option<&Ready> {
        match &self.content {
            Content::Ready(ready) => Some(ready),
            _ => None,
        }
    }

    fn resolve(&self, node: NodeRef) -> Result<(&Ready, usize), CommandError> {
        match &self.content {
            Content::Ready(ready)
                if node.generation == self.generation && node.index < ready.tree.len() =>
            {
                Ok((ready, node.index))
            }
            Content::Invalid(diagnostic) => Err(CommandError::Diagnostic(diagnostic.clone())),
            _ => Err(CommandError::StaleRevision),
        }
    }

    fn node_ref(&self, index: usize) -> NodeRef {
        NodeRef {
            generation: self.generation,
            index,
        }
    }

    pub fn root(&self) -> Option<NodeRef> {
        self.ready().map(|_| self.node_ref(Tree::ROOT))
    }

    /// The node at `path` in the current tree.
    pub fn find(&self, path: &[Segment]) -> Option<NodeRef> {
        let ready = self.ready()?;
        ready.tree.find(path).map(|index| self.node_ref(index))
    }

    pub fn path(&self, node: NodeRef) -> Option<Vec<Segment>> {
        let (ready, index) = self.resolve(node).ok()?;
        ready.tree.path(index)
    }

    /// The node last navigated to, resolved in the current tree.
    pub fn selected(&self) -> Option<NodeRef> {
        self.find(self.selected.as_deref()?)
    }

    /// The remembered selection path, kept while the document is invalid.
    pub fn selected_path(&self) -> Option<&[Segment]> {
        self.selected.as_deref()
    }

    /// Expand or collapse a node. Only panel state changes; the document is
    /// never touched and no revision is required. Returns whether the node
    /// can be expanded at all.
    pub fn set_expanded(&mut self, node: NodeRef, expanded: bool) -> Result<bool, CommandError> {
        let (ready, index) = self.resolve(node)?;
        let n = &ready.tree.nodes()[index];
        if n.children.is_empty() {
            return Ok(false);
        }
        let path = ready.tree.path(index).unwrap_or_default();
        if expanded {
            self.expanded.insert(path);
        } else {
            self.expanded.remove(&path);
        }
        Ok(true)
    }

    pub fn toggle(&mut self, node: NodeRef) -> Result<bool, CommandError> {
        let expanded = self.is_expanded(node);
        self.set_expanded(node, !expanded)
    }

    pub fn is_expanded(&self, node: NodeRef) -> bool {
        self.path(node)
            .is_some_and(|path| self.expanded.contains(&path))
    }

    /// Expand every container below `node` (inclusive).
    pub fn expand_all(&mut self, node: NodeRef) -> Result<(), CommandError> {
        let (ready, index) = self.resolve(node)?;
        let mut paths = Vec::new();
        let mut stack = vec![index];
        while let Some(id) = stack.pop() {
            let n = &ready.tree.nodes()[id];
            if !n.children.is_empty() {
                paths.extend(ready.tree.path(id));
                stack.extend(n.children.iter().copied());
            }
        }
        self.expanded.extend(paths);
        Ok(())
    }

    /// Collapse everything except the root.
    pub fn collapse_all(&mut self) {
        self.expanded.clear();
        self.expanded.insert(Vec::new());
    }

    /// Visible rows in document order: the root and the children of every
    /// expanded node whose ancestors are expanded too.
    pub fn rows(&self) -> Vec<Row> {
        let Some(ready) = self.ready() else {
            return Vec::new();
        };
        let tree = &ready.tree;
        let mut rows = Vec::new();
        // (node, path to node)
        let mut stack = vec![(Tree::ROOT, Vec::new())];
        while let Some((id, path)) = stack.pop() {
            let node = &tree.nodes()[id];
            let expandable = !node.children.is_empty();
            let expanded = expandable && self.expanded.contains(&path);
            rows.push(Row {
                node: self.node_ref(id),
                depth: node.depth,
                key: ready.keys[id].clone(),
                duplicate: node
                    .key
                    .as_ref()
                    .filter(|k| k.is_duplicate())
                    .map(|k| (k.occurrence, k.count)),
                index: match (node.parent, &node.key) {
                    (Some(_), None) => Some(node.index),
                    _ => None,
                },
                kind: node.kind,
                value: ready.values[id].clone(),
                location: ready.locations[id],
                path: tree.path_label(id).unwrap_or_default(),
                expandable,
                expanded,
            });
            if expanded {
                for &child in node.children.iter().rev() {
                    let c = &tree.nodes()[child];
                    let mut child_path = path.clone();
                    child_path.push(match &c.key {
                        Some(key) => Segment::Key {
                            name: key.name.clone(),
                            occurrence: key.occurrence,
                        },
                        None => Segment::Index(c.index),
                    });
                    stack.push((child, child_path));
                }
            }
        }
        rows
    }

    /// Navigate to a node's original text. `current` is the live editor
    /// version; a mismatch returns [`CommandError::StaleRevision`] or
    /// [`CommandError::WrongDocument`] without selecting anything.
    pub fn navigate(
        &mut self,
        node: NodeRef,
        current: Version,
    ) -> Result<Navigation, CommandError> {
        self.check_current(current)?;
        let (ready, index) = self.resolve(node)?;
        let navigation = ready.navigation(node, index);
        let path = ready.tree.path(index);
        self.selected = path;
        Ok(navigation)
    }

    /// Navigate to the remembered node, e.g. to retry after a stale
    /// navigation and a refresh. None when nothing was selected or the node
    /// no longer exists.
    pub fn navigate_selected(
        &mut self,
        current: Version,
    ) -> Result<Option<Navigation>, CommandError> {
        self.check_current(current)?;
        match self.selected() {
            Some(node) => self.navigate(node, current).map(Some),
            None => match &self.content {
                Content::Invalid(diagnostic) => Err(CommandError::Diagnostic(diagnostic.clone())),
                _ => Ok(None),
            },
        }
    }

    fn check_current(&self, current: Version) -> Result<(), CommandError> {
        let version = self.version.ok_or(CommandError::StaleRevision)?;
        if version.document != current.document {
            return Err(CommandError::WrongDocument);
        }
        if version.revision != current.revision {
            return Err(CommandError::StaleRevision);
        }
        Ok(())
    }
}

/// The byte range a scope covers, checked against the text.
fn check_scope(text: &str, scope: &Scope) -> Result<Selection, CommandError> {
    match scope {
        Scope::Document => Ok(0..text.len()),
        Scope::Range(range) if range.is_empty() || text.get(range.clone()).is_none() => {
            Err(CommandError::InvalidSelection)
        }
        Scope::Range(range) => Ok(range.clone()),
    }
}

impl Ready {
    fn new(text: &str, origin: usize, tree: Tree) -> Self {
        let parsed = &text[origin..];
        let starts: Vec<usize> = tree.nodes().iter().map(|n| origin + n.start()).collect();
        let locations = locate(text, &starts);
        let keys = tree
            .nodes()
            .iter()
            .map(|n| {
                n.key
                    .as_ref()
                    .map(|k| preview(&json::decode_string(&bounded(parsed, &k.raw))))
            })
            .collect();
        let values = tree
            .nodes()
            .iter()
            .map(|n| value_preview(parsed, n))
            .collect();
        Self {
            tree,
            origin,
            locations,
            keys,
            values,
        }
    }

    fn navigation(&self, node: NodeRef, index: usize) -> Navigation {
        let n = &self.tree.nodes()[index];
        let shift = |r: &Selection| r.start + self.origin..r.end + self.origin;
        Navigation {
            node,
            select: shift(&n.member_span()),
            value: shift(&n.span),
            key: n.key.as_ref().map(|k| shift(&k.raw)),
            location: self.locations[index],
        }
    }
}

/// Enough of a token to produce a preview: one decoded character takes at
/// most 12 source bytes (an escaped surrogate pair). Bounds work on huge
/// strings.
fn bounded(text: &str, range: &Selection) -> String {
    let limit = (PREVIEW_CHARS + 1) * 12;
    let token = &text[range.clone()];
    if token.len() <= limit {
        return token.to_owned();
    }
    let mut end = limit;
    while !token.is_char_boundary(end) {
        end -= 1;
    }
    token[..end].to_owned()
}

/// Truncate to [`PREVIEW_CHARS`] and escape control characters so a row
/// stays on one line.
fn preview(decoded: &str) -> String {
    let mut out = String::new();
    for (count, c) in decoded.chars().enumerate() {
        if count == PREVIEW_CHARS {
            out.push('…');
            break;
        }
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn value_preview(parsed: &str, node: &json::Node) -> String {
    let count = node.children.len();
    match node.kind {
        Kind::Object => match count {
            1 => "{1 member}".to_owned(),
            n => format!("{{{n} members}}"),
        },
        Kind::Array => match count {
            1 => "[1 item]".to_owned(),
            n => format!("[{n} items]"),
        },
        Kind::String => preview(&json::decode_string(&bounded(parsed, &node.span))),
        Kind::Number | Kind::Bool | Kind::Null => preview(&bounded(parsed, &node.span)),
    }
}

/// Locations for byte offsets in one forward pass over the text, using the
/// same line and column rules as [`Diagnostic::at`].
fn locate(text: &str, offsets: &[usize]) -> Vec<Location> {
    let mut order: Vec<usize> = (0..offsets.len()).collect();
    order.sort_by_key(|&i| offsets[i]);
    let mut out = vec![
        Location {
            byte: 0,
            line: 1,
            column: 1,
        };
        offsets.len()
    ];
    let mut chars = text.char_indices().peekable();
    let (mut line, mut column, mut after_cr) = (1, 1, false);
    for i in order {
        let target = offsets[i];
        while let Some(&(byte, ch)) = chars.peek() {
            if byte >= target {
                break;
            }
            chars.next();
            match ch {
                '\n' if after_cr => {}
                '\r' | '\n' => {
                    line += 1;
                    column = 1;
                }
                _ => column += 1,
            }
            after_cr = ch == '\r';
        }
        out[i] = Location {
            byte: target,
            line,
            column,
        };
    }
    out
}

#[cfg(test)]
mod tests;
