//! Command registry shared by menus, the toolbar and keyboard shortcuts.
//!
//! Every user command has exactly one entry and one handler. Menus and toolbar
//! buttons both refer to the same `win.<action>`, which dispatches through
//! [`CommandRegistry::dispatch`], so each activation runs the handler once.
//!
//! Shortcut ownership is explicit. A [`Binding::Shell`] accelerator is
//! registered by the shell. A [`Binding::Native`] accelerator (Ctrl+Z, Ctrl+A,
//! Ctrl+C, ...) belongs to the GtkTextView key bindings: menus display it, but
//! the shell never registers it, so the key cannot fire twice. Two commands can
//! never claim the same normalized accelerator.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;

use crate::ports::{Command, SHELL_ACTIONS};

/// Top-level menu a command lives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MenuSlot {
    File,
    Edit,
    View,
    Tools,
    Help,
}

impl MenuSlot {
    pub const ALL: [MenuSlot; 5] = [
        MenuSlot::File,
        MenuSlot::Edit,
        MenuSlot::View,
        MenuSlot::Tools,
        MenuSlot::Help,
    ];

    pub fn label(self) -> &'static str {
        match self {
            MenuSlot::File => "_File",
            MenuSlot::Edit => "_Edit",
            MenuSlot::View => "_View",
            MenuSlot::Tools => "_Tools",
            MenuSlot::Help => "_Help",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binding {
    /// No keyboard shortcut.
    None,
    /// Registered by the shell's shortcut controller.
    Shell(&'static str),
    /// Handled by the focused text view; shown in menus only.
    Native(&'static str),
}

impl Binding {
    pub fn accelerator(self) -> Option<&'static str> {
        match self {
            Binding::None => None,
            Binding::Shell(accel) | Binding::Native(accel) => Some(accel),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    /// Action name without the `win.` prefix.
    pub action: &'static str,
    pub label: &'static str,
    pub menu: MenuSlot,
    /// Commands with the same group share a menu section and toolbar cluster.
    pub group: u8,
    pub binding: Binding,
    /// Symbolic icon. Commands with an icon get a toolbar button.
    pub toolbar_icon: Option<&'static str>,
}

impl CommandSpec {
    pub fn detailed_action(&self) -> String {
        format!("win.{}", self.action)
    }

    /// Tooltip with a human-readable shortcut, e.g. "Save (Ctrl+S)".
    pub fn tooltip(&self) -> String {
        let label = self.label.replace('_', "");
        match self.binding.accelerator().map(display_accel) {
            Some(keys) => format!("{label} ({keys})"),
            None => label,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryError {
    DuplicateAction(&'static str),
    UnknownAction(String),
    InvalidAccelerator(&'static str),
    ShortcutConflict(Conflict),
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegistryError::DuplicateAction(action) => write!(f, "duplicate action {action}"),
            RegistryError::UnknownAction(action) => write!(f, "unknown action {action}"),
            RegistryError::InvalidAccelerator(accel) => write!(f, "invalid accelerator {accel}"),
            RegistryError::ShortcutConflict(c) => write!(
                f,
                "{} is already used by {}; {} has no shortcut",
                c.accelerator, c.owner, c.rejected
            ),
        }
    }
}

impl std::error::Error for RegistryError {}

/// A shortcut that two commands wanted. The first owner keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub accelerator: String,
    pub owner: &'static str,
    pub rejected: &'static str,
}

pub type Handler = Rc<dyn Fn()>;

/// Gate consulted before a handler runs; receives the action name and
/// returns false to refuse it.
pub type DispatchGate = Rc<dyn Fn(&str) -> bool>;

#[derive(Default)]
pub struct CommandRegistry {
    specs: Vec<CommandSpec>,
    handlers: RefCell<HashMap<&'static str, Handler>>,
    conflicts: Vec<Conflict>,
    /// Optional gate consulted before a handler runs. Returning false refuses
    /// the action without running its handler; `dispatch` still reports the
    /// action as known because its handler exists.
    gate: RefCell<Option<DispatchGate>>,
}

impl fmt::Debug for CommandRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandRegistry")
            .field("specs", &self.specs)
            .field("handlers", &self.handlers.borrow().len())
            .field("conflicts", &self.conflicts)
            .finish()
    }
}

const fn spec(
    action: &'static str,
    label: &'static str,
    menu: MenuSlot,
    group: u8,
    binding: Binding,
    toolbar_icon: Option<&'static str>,
) -> CommandSpec {
    CommandSpec {
        action,
        label,
        menu,
        group,
        binding,
        toolbar_icon,
    }
}

fn shell_accel(action: &str) -> &'static str {
    SHELL_ACTIONS
        .iter()
        .find(|a| a.action == action)
        .map(|a| a.accelerator)
        .unwrap_or_else(|| panic!("{action} missing from ports::SHELL_ACTIONS"))
}

/// The classic command set. Ports' `SHELL_ACTIONS` and `Command` descriptors
/// stay the source of their names and accelerators.
#[rustfmt::skip]
pub fn builtin_specs() -> Vec<CommandSpec> {
    use Binding::{Native, Shell};
    use MenuSlot::*;
    let mut specs = vec![
        spec("new-tab", "_New", File, 0, Shell(shell_accel("new-tab")), Some("document-new-symbolic")),
        spec("open", "_Open…", File, 0, Shell(shell_accel("open")), Some("document-open-symbolic")),
        spec("save", "_Save", File, 1, Shell(shell_accel("save")), Some("document-save-symbolic")),
        spec("save-as", "Save _As…", File, 1, Shell(shell_accel("save-as")), None),
        spec("save-all", "Save A_ll", File, 1, Binding::None, None),
        spec("close-tab", "_Close Tab", File, 2, Shell("<Control>w"), None),
        spec("quit", "_Quit", File, 3, Shell("<Control>q"), None),
        spec("undo", "_Undo", Edit, 0, Native("<Control>z"), Some("edit-undo-symbolic")),
        spec("redo", "_Redo", Edit, 0, Native("<Control><Shift>z"), Some("edit-redo-symbolic")),
        spec("cut", "Cu_t", Edit, 1, Native("<Control>x"), None),
        spec("copy", "_Copy", Edit, 1, Native("<Control>c"), None),
        spec("paste", "_Paste", Edit, 1, Native("<Control>v"), None),
        spec("select-all", "Select _All", Edit, 2, Native("<Control>a"), None),
        // -- Indentation and commenting --
        spec("indent", "_Indent", Edit, 3, Shell("<Control>bracketright"), None),
        spec("outdent", "O_utdent", Edit, 3, Shell("<Control>bracketleft"), None),
        spec("toggle-comment", "_Toggle Comment", Edit, 3, Shell("<Control>slash"), None),
        // -- Line operations --
        spec("duplicate-line", "_Duplicate Line", Edit, 4, Shell("<Control><Shift>d"), None),
        spec("move-line-up", "Move Line _Up", Edit, 4, Shell("<Control><Shift>up"), None),
        spec("move-line-down", "Move Line _Down", Edit, 4, Shell("<Control><Shift>down"), None),
        // -- Live selections (rectangular and multiple carets) --
        spec("add-caret-above", "Add Caret _Above", Edit, 5, Shell("<Control><Alt>up"), None),
        spec("add-caret-below", "Add Caret _Below", Edit, 5, Shell("<Control><Alt>down"), None),
        spec("remove-caret", "Remove _Caret", Edit, 5, Shell("<Control><Alt>r"), None),
        spec("clear-carets", "Clear Extra _Carets", Edit, 5, Binding::None, None),
        spec("rect-select-up", "Rectangle Select _Up", Edit, 6, Shell("<Control><Alt><Shift>up"), None),
        spec("rect-select-down", "Rectangle Select _Down", Edit, 6, Shell("<Control><Alt><Shift>down"), None),
        spec("rect-select-left", "Rectangle Select _Left", Edit, 6, Shell("<Control><Alt><Shift>left"), None),
        spec("rect-select-right", "Rectangle Select _Right", Edit, 6, Shell("<Control><Alt><Shift>right"), None),
        // -- Search (T049). F3/Shift+F3 are free: bookmarks use Ctrl+F3. --
        spec("find", "_Find…", Edit, 7, Shell("<Control>f"), None),
        spec("find-next", "Find _Next", Edit, 7, Shell("F3"), None),
        spec("find-previous", "Find Pre_vious", Edit, 7, Shell("<Shift>F3"), None),
        spec("replace", "_Replace…", Edit, 7, Shell("<Control>h"), None),
        spec("find-in-files", "Find in F_iles…", Edit, 7, Shell("<Control><Shift>f"), None),
        // T091: Go to Line works for ordinary documents and for the bounded
        // large-file viewer (which never scans the whole file per event).
        spec("goto-line", "_Go to Line…", Edit, 7, Shell("<Control>g"), None),
        // -- Search marks (T046) --
        spec("search-mark-all", "Mark All", Edit, 8, Binding::None, None),
        spec("search-bookmark-lines", "Bookmark Matching Lines", Edit, 8, Binding::None, None),
        spec("search-clear-marks", "Clear Search Marks", Edit, 8, Binding::None, None),
        // -- View preferences --
        spec("syntax-highlighting", "_Syntax Highlighting", View, 0, Shell("<Control><Alt>h"), None),
        // -- Folding --
        spec("fold-toggle", "Toggle _Fold", View, 1, Shell("<Control>period"), None),
        spec("fold-all", "Fold _All", View, 1, Binding::None, None),
        spec("unfold-all", "_Unfold All", View, 1, Binding::None, None),
        // -- View markers --
        spec("toggle-bracket-matching", "Toggle Bracket _Matching", View, 2, Shell("<Control><Alt>b"), None),
        spec("toggle-whitespace", "Toggle _Whitespace", View, 2, Shell("<Control><Alt>w"), None),
        // -- Bookmarks --
        spec("toggle-bookmark", "Toggle _Bookmark", View, 3, Shell("<Control>f2"), None),
        spec("next-bookmark", "Next _Bookmark", View, 3, Shell("<Control>f3"), None),
        spec("previous-bookmark", "Previous _Bookmark", View, 3, Shell("<Control><Shift>f3"), None),
        spec("clear-bookmarks", "Clear _Bookmarks", View, 3, Binding::None, None),
        // -- Smart newline --
        spec("smart-newline", "Smart Ne_wline", Edit, 3, Binding::Native("Return"), None),
        // -- Wrap and zoom --
        spec("wrap", "_Word Wrap", View, 4, Binding::None, None),
        spec("zoom-in", "Zoom _In", View, 5, Shell("<Control>plus"), None),
        spec("zoom-out", "Zoom _Out", View, 5, Shell("<Control>minus"), None),
        spec("zoom-reset", "_Reset Zoom", View, 5, Shell("<Control>0"), None),
        // -- Preferences --
        spec("preferences", "_Preferences…", Edit, 9, Shell("<Control>comma"), None),
    ];
    // T057: Reopen Closed and recent-file history live in the File menu and
    // share the same registry/action path as every other shell command.
    for command in crate::recents::RECENT_COMMANDS {
        let binding = if command.accelerator.is_empty() {
            Binding::None
        } else {
            Shell(command.accelerator)
        };
        specs.push(spec(command.action, command.label, File, 2, binding, None));
    }
    for command in Command::ALL {
        let d = command.descriptor();
        let icon = match command {
            Command::PrettyPrint => Some("format-justify-left-symbolic"),
            Command::Minify => None,
            Command::Validate => Some("emblem-ok-symbolic"),
        };
        specs.push(spec(d.action, d.label, Tools, 0, Shell(d.accelerator), icon));
    }
    // T078 developer tools. The v0.1 format/minify/validate actions above
    // keep their names, labels, menu slots and accelerators. Every new shell
    // shortcut is unique and deliberately avoids native text keys and the
    // existing editing/search bindings.
    for (action, label, group, accel) in [
        ("sql-format", "Format _SQL", 1, "<Control><Alt>s"),
        ("sql-minify", "Minify S_QL", 1, "<Control><Alt><Shift>s"),
        ("sql-validate", "Validate SQ_L", 1, "<Control><Alt><Shift>v"),
        ("base64-encode", "Base64 _Encode", 3, "<Control><Alt>e"),
        ("base64-decode", "Base64 _Decode", 3, "<Control><Alt><Shift>e"),
        ("url-encode-component", "URL Encode (URI Component)", 3, "<Control><Alt>u"),
        ("url-encode-form", "URL Encode (Form)", 3, "<Control><Alt>y"),
        ("url-decode-component", "URL Decode (URI Component)", 3, "<Control><Alt><Shift>u"),
        ("url-decode-form", "URL Decode (Form)", 3, "<Control><Alt><Shift>y"),
        ("timestamp-epoch-to-timestamp", "Epoch to _Timestamp", 4, "<Control><Shift><Alt>c"),
        ("timestamp-timestamp-to-epoch", "Timestamp to _Epoch", 4, "<Control><Alt><Shift>t"),
        ("uuid-insert", "Insert _UUID", 4, "<Control><Alt>g"),
        ("uuid-copy", "_Copy UUID", 4, "<Control><Alt><Shift>g"),
        ("checksum-editor-sha256", "SHA-256 of Editor _Text", 5, "<Control><Alt>k"),
        ("checksum-editor-crc32", "CRC-32 of Editor Te_xt", 5, "<Control><Alt><Shift>k"),
        ("checksum-file-sha256", "SHA-256 of Raw File _Bytes", 5, "<Control><Alt>j"),
        ("checksum-file-crc32", "CRC-32 of Raw File B_ytes", 5, "<Control><Alt><Shift>j"),
        ("jwt-inspect", "Inspect _JWT (Unverified)", 5, "<Control><Alt>i"),
        ("json-tree", "JSON _Tree", 6, "<Control><Alt>p"),
        ("diff-tabs", "Compare _Tabs", 6, "<Control><Shift><Alt>n"),
        ("compare-external", "Compare with _External Change", 6, "<Control><Alt><Shift>d"),
        ("filter-log", "_Filter Log…", 6, "<Control><Shift><Alt>l"),
    ] {
        specs.push(spec(action, label, Tools, group, Shell(accel), None));
    }
    // Visible timestamp controls for explicit units and fixed UTC offsets.
    specs.push(spec(
        "timestamp-options",
        "_Timestamp Options…",
        Tools,
        4,
        Binding::None,
        None,
    ));
    for operation in rustpad_tools::lines::LineOperation::ALL {
        let binding = match operation {
            rustpad_tools::lines::LineOperation::SortAscending => {
                Shell("<Control><Alt>a")
            }
            rustpad_tools::lines::LineOperation::SortDescending => {
                Shell("<Control><Alt><Shift>a")
            }
            rustpad_tools::lines::LineOperation::RemoveDuplicates
            | rustpad_tools::lines::LineOperation::RemoveBlank => Binding::None,
        };
        specs.push(spec(
            operation.action_name(),
            operation.label(),
            Tools,
            2,
            binding,
            None,
        ));
    }
    specs.push(spec("about", "_About RustPad", Help, 0, Binding::None, None));
    specs
}

impl CommandRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The built-in command set. Panics only if the built-in table is
    /// inconsistent, which the tests rule out.
    pub fn with_builtin() -> Self {
        let mut registry = Self::new();
        for spec in builtin_specs() {
            registry
                .register(spec)
                .unwrap_or_else(|e| panic!("built-in command table: {e}"));
        }
        registry
    }

    /// Strict registration: rejects duplicate actions and shortcut conflicts.
    pub fn register(&mut self, spec: CommandSpec) -> Result<(), RegistryError> {
        self.check_action(&spec)?;
        if let Some(conflict) = self.conflict_for(&spec)? {
            return Err(RegistryError::ShortcutConflict(conflict));
        }
        self.specs.push(spec);
        Ok(())
    }

    /// Registration for later slots (language, formatter, panels): on a
    /// shortcut conflict the existing owner keeps the key and the newcomer is
    /// registered without one. The conflict is returned and remembered.
    pub fn register_resolving(
        &mut self,
        mut spec: CommandSpec,
    ) -> Result<Option<Conflict>, RegistryError> {
        self.check_action(&spec)?;
        let conflict = self.conflict_for(&spec)?;
        if let Some(conflict) = &conflict {
            spec.binding = Binding::None;
            self.conflicts.push(conflict.clone());
        }
        self.specs.push(spec);
        Ok(conflict)
    }

    fn check_action(&self, spec: &CommandSpec) -> Result<(), RegistryError> {
        if spec.action.is_empty() || self.spec(spec.action).is_some() {
            return Err(RegistryError::DuplicateAction(spec.action));
        }
        Ok(())
    }

    fn conflict_for(&self, spec: &CommandSpec) -> Result<Option<Conflict>, RegistryError> {
        let Some(accel) = spec.binding.accelerator() else {
            return Ok(None);
        };
        let wanted = normalize_accel(accel).ok_or(RegistryError::InvalidAccelerator(accel))?;
        Ok(self
            .specs
            .iter()
            .find(|existing| {
                existing
                    .binding
                    .accelerator()
                    .and_then(normalize_accel)
                    .is_some_and(|have| have == wanted)
            })
            .map(|owner| Conflict {
                accelerator: wanted,
                owner: owner.action,
                rejected: spec.action,
            }))
    }

    pub fn conflicts(&self) -> &[Conflict] {
        &self.conflicts
    }

    pub fn specs(&self) -> &[CommandSpec] {
        &self.specs
    }

    pub fn spec(&self, action: &str) -> Option<&CommandSpec> {
        self.specs.iter().find(|s| s.action == action)
    }

    pub fn in_menu(&self, slot: MenuSlot) -> impl Iterator<Item = &CommandSpec> {
        self.specs.iter().filter(move |s| s.menu == slot)
    }

    pub fn toolbar(&self) -> impl Iterator<Item = &CommandSpec> {
        self.specs.iter().filter(|s| s.toolbar_icon.is_some())
    }

    /// Accelerators the shell must register itself, never native ones.
    pub fn shell_accelerators(&self) -> Vec<(&'static str, &'static str)> {
        self.specs
            .iter()
            .filter_map(|s| match s.binding {
                Binding::Shell(accel) => Some((s.action, accel)),
                _ => None,
            })
            .collect()
    }

    /// Which command a key combination belongs to, in any accepted spelling.
    pub fn resolve(&self, accel: &str) -> Option<&CommandSpec> {
        let wanted = normalize_accel(accel)?;
        self.specs.iter().find(|s| {
            s.binding
                .accelerator()
                .and_then(normalize_accel)
                .is_some_and(|have| have == wanted)
        })
    }

    /// Install or replace the single handler for a command.
    pub fn set_handler(&self, action: &str, handler: Handler) -> Result<(), RegistryError> {
        let spec = self
            .spec(action)
            .ok_or_else(|| RegistryError::UnknownAction(action.to_owned()))?;
        self.handlers.borrow_mut().insert(spec.action, handler);
        Ok(())
    }

    pub fn has_handler(&self, action: &str) -> bool {
        self.handlers.borrow().contains_key(action)
    }

    /// Install a gate checked before every installed handler. A gate that
    /// returns false refuses the action (for example an editor command on the
    /// read-only large-file viewer tab); the handler is never invoked.
    pub fn set_dispatch_gate(&self, gate: DispatchGate) {
        *self.gate.borrow_mut() = Some(gate);
    }

    /// Run the handler once. Returns false when the command has no handler.
    /// The handler and gate are cloned out first so they may themselves use
    /// the registry.
    pub fn dispatch(&self, action: &str) -> bool {
        let handler = self.handlers.borrow().get(action).cloned();
        let Some(handler) = handler else {
            return false;
        };
        let gate = self.gate.borrow().clone();
        if gate.is_some_and(|gate| !gate(action)) {
            return true;
        }
        handler();
        true
    }
}

/// Canonical form `<Control><Shift><Alt><Super>key` with a lowercase key.
/// Accepts GTK spellings such as `<Primary>`, `<Ctrl>` and `<Control>N`.
pub fn normalize_accel(accel: &str) -> Option<String> {
    let mut rest = accel.trim();
    let (mut control, mut shift, mut alt, mut sup) = (false, false, false, false);
    while let Some(stripped) = rest.strip_prefix('<') {
        let end = stripped.find('>')?;
        match stripped[..end].to_ascii_lowercase().as_str() {
            "control" | "ctrl" | "ctl" | "primary" => control = true,
            "shift" | "shft" => shift = true,
            "alt" | "mod1" => alt = true,
            "super" | "meta" => sup = true,
            _ => return None,
        }
        rest = &stripped[end + 1..];
    }
    if rest.is_empty() || rest.contains(['<', '>']) {
        return None;
    }
    let mut out = String::new();
    for (on, name) in [
        (control, "<Control>"),
        (shift, "<Shift>"),
        (alt, "<Alt>"),
        (sup, "<Super>"),
    ] {
        if on {
            out.push_str(name);
        }
    }
    let key = rest.to_lowercase();
    out.push_str(if key == "enter" { "return" } else { &key });
    Some(out)
}

/// "Ctrl+Shift+S" / "Ctrl+]" / "Ctrl+Page Up" style text for tooltips,
/// the Shortcuts panel, status messages and documentation. Accepts both GTK
/// and human-readable accelerator spellings.
pub fn display_accel(accel: &str) -> String {
    let Some(normal) =
        crate::keymap::model::parse_accelerator(accel).or_else(|| normalize_accel(accel))
    else {
        return accel.to_owned();
    };
    let mut parts = Vec::new();
    let mut rest = normal.as_str();
    while let Some(stripped) = rest.strip_prefix('<') {
        let end = stripped.find('>').unwrap_or(stripped.len());
        parts.push(match &stripped[..end] {
            "Control" => "Ctrl".to_owned(),
            other => other.to_owned(),
        });
        rest = stripped.get(end + 1..).unwrap_or("");
    }
    parts.push(if rest.chars().count() == 1 {
        rest.to_uppercase()
    } else {
        crate::keymap::model::human_key_name(rest)
            .map_or_else(|| rest.to_owned(), |key| key.into_owned())
    });
    parts.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn counting(registry: &CommandRegistry, actions: &[&str]) -> Rc<RefCell<Vec<String>>> {
        let log = Rc::new(RefCell::new(Vec::new()));
        for action in actions {
            let log = log.clone();
            let name = (*action).to_owned();
            registry
                .set_handler(action, Rc::new(move || log.borrow_mut().push(name.clone())))
                .unwrap();
        }
        log
    }

    #[test]
    fn t013_shortcuts_route_to_one_mock_action_each() {
        let registry = CommandRegistry::with_builtin();
        let log = counting(&registry, &["new-tab", "open", "save", "undo", "redo"]);
        for (keys, action) in [
            ("<Control>n", "new-tab"),
            ("<Primary>o", "open"),
            ("<Ctrl>s", "save"),
            ("<Control>z", "undo"),
            ("<Shift><Control>Z", "redo"),
        ] {
            let spec = registry.resolve(keys).unwrap_or_else(|| panic!("{keys}"));
            assert_eq!(spec.action, action);
            assert!(registry.dispatch(spec.action));
        }
        assert_eq!(
            *log.borrow(),
            ["new-tab", "open", "save", "undo", "redo"].map(String::from)
        );
        // Unhandled commands report it instead of silently succeeding.
        assert!(!registry.dispatch("save-as"));
        assert!(!registry.dispatch("no-such-action"));
        assert_eq!(log.borrow().len(), 5);
    }

    #[test]
    fn t013_native_text_keys_are_never_registered_by_the_shell() {
        let registry = CommandRegistry::with_builtin();
        let registered = registry.shell_accelerators();
        for native in ["undo", "redo", "cut", "copy", "paste", "select-all"] {
            let spec = registry.spec(native).unwrap();
            assert!(matches!(spec.binding, Binding::Native(_)), "{native}");
            assert!(!registered.iter().any(|(a, _)| *a == native), "{native}");
        }
        // The shell set is a superset of the ports contract, with identical keys.
        for (action, accel) in crate::ports::accelerators() {
            assert!(registered.contains(&(action, accel)), "{action}");
        }
        // No two commands share a key, however it is spelled.
        let mut seen = std::collections::HashSet::new();
        for spec in registry.specs() {
            if let Some(accel) = spec.binding.accelerator() {
                assert!(seen.insert(normalize_accel(accel).unwrap()), "{accel}");
            }
        }
        assert!(registry.conflicts().is_empty());
    }

    #[test]
    fn t013_duplicate_shortcuts_are_resolved_first_owner_wins() {
        let mut registry = CommandRegistry::with_builtin();
        let late = CommandSpec {
            action: "language-json",
            label: "JSON",
            menu: MenuSlot::View,
            group: 0,
            binding: Binding::Shell("<Primary>N"),
            toolbar_icon: None,
        };
        assert!(matches!(
            registry.register(late),
            Err(RegistryError::ShortcutConflict(Conflict {
                owner: "new-tab",
                ..
            }))
        ));
        let conflict = registry.register_resolving(late).unwrap().unwrap();
        assert_eq!(conflict.accelerator, "<Control>n");
        assert_eq!(conflict.rejected, "language-json");
        assert_eq!(
            registry.spec("language-json").unwrap().binding,
            Binding::None
        );
        assert_eq!(registry.resolve("<Control>n").unwrap().action, "new-tab");
        assert_eq!(registry.conflicts(), &[conflict]);
        // A conflicting native key is protected too: Ctrl+Z stays Undo.
        let shadow = CommandSpec {
            action: "panel-toggle",
            binding: Binding::Shell("<Control>z"),
            ..late
        };
        assert!(registry.register_resolving(shadow).unwrap().is_some());
        assert_eq!(registry.resolve("<Control>z").unwrap().action, "undo");
        assert_eq!(
            registry.register(late),
            Err(RegistryError::DuplicateAction("language-json"))
        );
        let broken = CommandSpec {
            action: "broken",
            binding: Binding::Shell("<Hyper"),
            ..late
        };
        assert_eq!(
            registry.register(broken),
            Err(RegistryError::InvalidAccelerator("<Hyper"))
        );
    }

    #[test]
    fn t013_handler_replacement_keeps_single_dispatch() {
        let registry = CommandRegistry::with_builtin();
        let first = Rc::new(Cell::new(0));
        let second = Rc::new(Cell::new(0));
        let f = first.clone();
        registry
            .set_handler("save", Rc::new(move || f.set(f.get() + 1)))
            .unwrap();
        let s = second.clone();
        registry
            .set_handler("save", Rc::new(move || s.set(s.get() + 1)))
            .unwrap();
        assert!(registry.dispatch("save"));
        assert_eq!((first.get(), second.get()), (0, 1));
        assert!(matches!(
            registry.set_handler("missing", Rc::new(|| {})),
            Err(RegistryError::UnknownAction(_))
        ));
    }

    #[test]
    fn t091_dispatch_gate_refuses_without_running_handler() {
        let registry = Rc::new(CommandRegistry::with_builtin());
        let log = counting(&registry, &["save", "copy", "find"]);
        // Without a gate every handled command runs exactly once.
        assert!(registry.dispatch("save"));
        assert_eq!(*log.borrow(), ["save"]);

        // A gate that refuses document commands but allows viewer-safe ones,
        // and that consults the registry itself (as the shell's gate does).
        let seen = Rc::new(RefCell::new(Vec::new()));
        let weak = Rc::downgrade(&registry);
        let gate_seen = seen.clone();
        let gate: DispatchGate = Rc::new(move |action: &str| {
            gate_seen.borrow_mut().push(action.to_owned());
            let registry = weak.upgrade().expect("registry alive");
            registry.spec(action).is_some() && action != "save"
        });
        registry.set_dispatch_gate(gate);

        // Refused: still reported as a known, handled action, handler not run.
        assert!(registry.dispatch("save"));
        assert_eq!(*log.borrow(), ["save"]);
        // Allowed actions run once each through the same path.
        assert!(registry.dispatch("copy"));
        assert!(registry.dispatch("find"));
        assert_eq!(*log.borrow(), ["save", "copy", "find"]);
        // Unhandled actions never consult the gate and report false.
        assert!(!registry.dispatch("save-as"));
        assert!(!registry.dispatch("no-such-action"));
        assert_eq!(*seen.borrow(), ["save", "copy", "find"]);

        // Replacing the gate takes effect for the next dispatch.
        registry.set_dispatch_gate(Rc::new(|_: &str| true));
        assert!(registry.dispatch("save"));
        assert_eq!(*log.borrow(), ["save", "copy", "find", "save"]);
    }

    #[test]
    fn t049_search_commands_own_distinct_shortcuts() {
        let registry = CommandRegistry::with_builtin();
        for (keys, action) in [
            ("<Primary>f", "find"),
            ("F3", "find-next"),
            ("<Shift>F3", "find-previous"),
            ("<Control>h", "replace"),
            ("<Control><Shift>F", "find-in-files"),
            ("<Control>F3", "next-bookmark"),
            ("<Control><Shift>F3", "previous-bookmark"),
        ] {
            assert_eq!(registry.resolve(keys).unwrap().action, action, "{keys}");
        }
        let shell_keys = registry.shell_accelerators();
        for action in [
            "find",
            "find-next",
            "find-previous",
            "replace",
            "find-in-files",
        ] {
            assert!(shell_keys.iter().any(|(a, _)| *a == action), "{action}");
            assert_eq!(registry.spec(action).unwrap().menu, MenuSlot::Edit);
            assert!(registry.spec(action).unwrap().toolbar_icon.is_none());
        }
    }

    #[test]
    fn t013_accelerator_text_and_menu_layout() {
        assert_eq!(
            normalize_accel("<Shift><Primary>s").unwrap(),
            "<Control><Shift>s"
        );
        assert_eq!(
            normalize_accel("<Control><Alt>F").unwrap(),
            "<Control><Alt>f"
        );
        assert_eq!(normalize_accel("<Control>"), None);
        assert_eq!(normalize_accel("<Bogus>x"), None);
        assert_eq!(display_accel("<Control><Shift>s"), "Ctrl+Shift+S");
        assert_eq!(display_accel("<Control><Alt>v"), "Ctrl+Alt+V");
        let registry = CommandRegistry::with_builtin();
        assert_eq!(registry.spec("save").unwrap().tooltip(), "Save (Ctrl+S)");
        assert_eq!(registry.spec("about").unwrap().tooltip(), "About RustPad");
        let toolbar: Vec<_> = registry.toolbar().map(|s| s.action).collect();
        assert_eq!(
            toolbar,
            [
                "new-tab",
                "open",
                "save",
                "undo",
                "redo",
                "pretty-print",
                "validate"
            ]
        );
        let tools: Vec<_> = registry
            .in_menu(MenuSlot::Tools)
            .map(|s| s.action)
            .collect();
        // The v0.1 formatter actions remain first in the Tools menu; T078 tools
        // follow in their own sections.
        assert_eq!(&tools[..3], ["pretty-print", "minify", "validate"]);
        for action in [
            "sql-format",
            "sql-minify",
            "sql-validate",
            "sort-lines-ascending",
            "sort-lines-descending",
            "remove-duplicate-lines",
            "remove-blank-lines",
            "base64-encode",
            "base64-decode",
            "url-encode-component",
            "url-encode-form",
            "url-decode-component",
            "url-decode-form",
            "timestamp-epoch-to-timestamp",
            "timestamp-timestamp-to-epoch",
            "uuid-insert",
            "uuid-copy",
            "checksum-editor-sha256",
            "checksum-editor-crc32",
            "checksum-file-sha256",
            "checksum-file-crc32",
            "jwt-inspect",
            "json-tree",
            "diff-tabs",
            "compare-external",
            "filter-log",
        ] {
            assert!(tools.contains(&action), "missing Tools action {action}");
        }
        for slot in MenuSlot::ALL {
            assert!(slot.label().starts_with('_'));
        }
    }
}
