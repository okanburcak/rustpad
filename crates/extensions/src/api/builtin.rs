//! Intrinsic RustPad features that extensions may never replace or shadow.

/// One default RustPad function that remains built into the application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinFeature {
    /// Stable identifier used in reserved-name checks and documentation.
    pub id: &'static str,
    /// User-facing feature name.
    pub label: &'static str,
    /// Menu or area that owns the intrinsic implementation.
    pub group: &'static str,
}

/// All default functions shipped intrinsically by RustPad.
///
/// The optional extension host is additive: disabling or removing every
/// extension must leave every entry in this table available.
pub const BUILTIN_FEATURES: &[BuiltinFeature] = &[
    BuiltinFeature {
        id: "file.open",
        label: "Open file",
        group: "File",
    },
    BuiltinFeature {
        id: "file.save",
        label: "Save",
        group: "File",
    },
    BuiltinFeature {
        id: "file.save-as",
        label: "Save As",
        group: "File",
    },
    BuiltinFeature {
        id: "file.save-all",
        label: "Save All",
        group: "File",
    },
    BuiltinFeature {
        id: "file.close",
        label: "Close file",
        group: "File",
    },
    BuiltinFeature {
        id: "file.reopen-closed",
        label: "Reopen Closed File",
        group: "File",
    },
    BuiltinFeature {
        id: "file.open-recent",
        label: "Open Recent",
        group: "File",
    },
    BuiltinFeature {
        id: "edit.undo",
        label: "Undo",
        group: "Edit",
    },
    BuiltinFeature {
        id: "edit.redo",
        label: "Redo",
        group: "Edit",
    },
    BuiltinFeature {
        id: "edit.find",
        label: "Find",
        group: "Edit",
    },
    BuiltinFeature {
        id: "edit.replace",
        label: "Replace",
        group: "Edit",
    },
    BuiltinFeature {
        id: "edit.selection",
        label: "Selection and multi-caret",
        group: "Edit",
    },
    BuiltinFeature {
        id: "view.theme",
        label: "Light/Dark/System theme",
        group: "View",
    },
    BuiltinFeature {
        id: "view.zoom",
        label: "Zoom",
        group: "View",
    },
    BuiltinFeature {
        id: "view.word-wrap",
        label: "Word wrap",
        group: "View",
    },
    BuiltinFeature {
        id: "view.split",
        label: "Split view",
        group: "View",
    },
    BuiltinFeature {
        id: "format.json",
        label: "JSON format, minify and validate",
        group: "Format",
    },
    BuiltinFeature {
        id: "format.xml",
        label: "XML format, minify and validate",
        group: "Format",
    },
    BuiltinFeature {
        id: "tools.sql",
        label: "SQL tools",
        group: "Tools",
    },
    BuiltinFeature {
        id: "tools.lines",
        label: "Sort and clean lines",
        group: "Tools",
    },
    BuiltinFeature {
        id: "tools.base64",
        label: "Base64 tools",
        group: "Tools",
    },
    BuiltinFeature {
        id: "tools.url",
        label: "URL encoding tools",
        group: "Tools",
    },
    BuiltinFeature {
        id: "tools.timestamp",
        label: "Timestamp conversion",
        group: "Tools",
    },
    BuiltinFeature {
        id: "tools.uuid",
        label: "UUID generation",
        group: "Tools",
    },
    BuiltinFeature {
        id: "tools.json-tree",
        label: "JSON tree",
        group: "Tools",
    },
    BuiltinFeature {
        id: "tools.diff",
        label: "Diff viewer",
        group: "Tools",
    },
    BuiltinFeature {
        id: "tools.log-filter",
        label: "Follow Log",
        group: "Tools",
    },
    BuiltinFeature {
        id: "tools.jwt",
        label: "JWT inspection",
        group: "Tools",
    },
    BuiltinFeature {
        id: "tools.checksum",
        label: "Checksums",
        group: "Tools",
    },
    BuiltinFeature {
        id: "workspace.folder-panel",
        label: "Folder panel",
        group: "Workspace",
    },
    BuiltinFeature {
        id: "session.recovery",
        label: "Session recovery and draft journal",
        group: "Session",
    },
    BuiltinFeature {
        id: "encoding.select",
        label: "Encoding and line endings",
        group: "File",
    },
    BuiltinFeature {
        id: "preferences.settings",
        label: "Preferences",
        group: "Preferences",
    },
    BuiltinFeature {
        id: "preferences.shortcuts",
        label: "Keyboard shortcuts",
        group: "Preferences",
    },
    BuiltinFeature {
        id: "preferences.toolbar",
        label: "Toolbar customization",
        group: "Preferences",
    },
    BuiltinFeature {
        id: "macros.replay",
        label: "Macro record and replay",
        group: "Edit",
    },
    BuiltinFeature {
        id: "commands.user",
        label: "Configured user commands",
        group: "Tools",
    },
    BuiltinFeature {
        id: "extensions.opt-in",
        label: "Opt-in extension host",
        group: "Extensions",
    },
];

/// Legacy or bare command names that also belong to built-in actions.
pub const RESERVED_COMMAND_NAMES: &[&str] = &[
    "open",
    "save",
    "save-as",
    "save-all",
    "close",
    "reopen",
    "recent",
    "undo",
    "redo",
    "find",
    "find-next",
    "find-previous",
    "replace",
    "replace-all",
    "pretty-print",
    "format",
    "minify",
    "validate",
    "preferences",
    "preferences-save",
    "shortcuts",
    "toolbar",
    "macro",
    "macro-record",
    "macro-replay",
    "user-command",
    "run-command",
];

pub fn builtin_features() -> &'static [BuiltinFeature] {
    BUILTIN_FEATURES
}

pub fn builtin_feature(id: &str) -> Option<&'static BuiltinFeature> {
    BUILTIN_FEATURES.iter().find(|feature| feature.id == id)
}

pub fn is_builtin_feature(id: &str) -> bool {
    builtin_feature(id).is_some()
}

/// True for built-in feature ids, reserved bare commands and the `rustpad.`
/// namespace. Extensions may only add names in their own namespace.
pub fn is_reserved_command_name(name: &str) -> bool {
    name.starts_with("rustpad.")
        || is_builtin_feature(name)
        || RESERVED_COMMAND_NAMES.contains(&name)
}

/// Wire-safe command name: lowercase ASCII letters/digits plus `.`, `_`, `-`.
pub fn is_valid_command_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 128 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-'))
}

/// Wire-safe extension id: lowercase ASCII letters/digits plus `.`, `_`, `-`.
pub fn is_valid_extension_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 128 {
        return false;
    }
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-'))
}
