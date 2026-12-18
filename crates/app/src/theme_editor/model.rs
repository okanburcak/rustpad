//! T094 theme schema: built-in palettes, parsing, validation and export.

use std::collections::BTreeMap;
use std::fmt;

/// Supported custom-theme schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// The built-in palette a custom theme starts from and resets to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeBase {
    Light,
    Dark,
}

impl ThemeBase {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

/// Editor surface, selection, gutter, search and diagnostic colours.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorColors {
    pub background: String,
    pub foreground: String,
    pub caret: String,
    pub selection_background: String,
    pub selection_foreground: String,
    pub current_line: String,
    pub gutter_background: String,
    pub gutter_foreground: String,
    pub search_background: String,
    pub search_foreground: String,
    pub current_search_background: String,
    pub current_search_foreground: String,
    pub error: String,
    pub warning: String,
    pub info: String,
}

impl EditorColors {
    pub fn entries(&self) -> [(&'static str, &str); 15] {
        [
            ("background", &self.background),
            ("foreground", &self.foreground),
            ("caret", &self.caret),
            ("selection_background", &self.selection_background),
            ("selection_foreground", &self.selection_foreground),
            ("current_line", &self.current_line),
            ("gutter_background", &self.gutter_background),
            ("gutter_foreground", &self.gutter_foreground),
            ("search_background", &self.search_background),
            ("search_foreground", &self.search_foreground),
            ("current_search_background", &self.current_search_background),
            ("current_search_foreground", &self.current_search_foreground),
            ("error", &self.error),
            ("warning", &self.warning),
            ("info", &self.info),
        ]
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut String> {
        match key {
            "background" => Some(&mut self.background),
            "foreground" => Some(&mut self.foreground),
            "caret" => Some(&mut self.caret),
            "selection_background" => Some(&mut self.selection_background),
            "selection_foreground" => Some(&mut self.selection_foreground),
            "current_line" => Some(&mut self.current_line),
            "gutter_background" => Some(&mut self.gutter_background),
            "gutter_foreground" => Some(&mut self.gutter_foreground),
            "search_background" => Some(&mut self.search_background),
            "search_foreground" => Some(&mut self.search_foreground),
            "current_search_background" => Some(&mut self.current_search_background),
            "current_search_foreground" => Some(&mut self.current_search_foreground),
            "error" => Some(&mut self.error),
            "warning" => Some(&mut self.warning),
            "info" => Some(&mut self.info),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries()
            .iter()
            .find_map(|(name, value)| (*name == key).then_some(*value))
    }
}

/// Syntax token colours mapped onto GtkSourceView's `def:` style names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxColors {
    pub comment: String,
    pub string: String,
    pub keyword: String,
    /// Serialized as `type` in TOML and mapped to `def:type`.
    pub type_name: String,
    pub function: String,
    pub builtin: String,
    pub number: String,
    pub constant: String,
    pub operator: String,
    pub preprocessor: String,
    pub tag: String,
    pub attribute: String,
    pub variable: String,
}

impl SyntaxColors {
    pub fn entries(&self) -> [(&'static str, &str); 13] {
        [
            ("comment", &self.comment),
            ("string", &self.string),
            ("keyword", &self.keyword),
            ("type", &self.type_name),
            ("function", &self.function),
            ("builtin", &self.builtin),
            ("number", &self.number),
            ("constant", &self.constant),
            ("operator", &self.operator),
            ("preprocessor", &self.preprocessor),
            ("tag", &self.tag),
            ("attribute", &self.attribute),
            ("variable", &self.variable),
        ]
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut String> {
        match key {
            "comment" => Some(&mut self.comment),
            "string" => Some(&mut self.string),
            "keyword" => Some(&mut self.keyword),
            "type" => Some(&mut self.type_name),
            "function" => Some(&mut self.function),
            "builtin" => Some(&mut self.builtin),
            "number" => Some(&mut self.number),
            "constant" => Some(&mut self.constant),
            "operator" => Some(&mut self.operator),
            "preprocessor" => Some(&mut self.preprocessor),
            "tag" => Some(&mut self.tag),
            "attribute" => Some(&mut self.attribute),
            "variable" => Some(&mut self.variable),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries()
            .iter()
            .find_map(|(name, value)| (*name == key).then_some(*value))
    }
}

/// A complete, validated custom theme definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeDefinition {
    pub version: u32,
    pub id: String,
    pub name: String,
    pub base: ThemeBase,
    pub editor: EditorColors,
    pub syntax: SyntaxColors,
}

/// A theme validation or I/O failure. `field` names the offending schema field
/// (for example `editor.background`) whenever the failure is tied to input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeError {
    pub field: String,
    pub message: String,
}

impl ThemeError {
    pub fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }

    pub fn field(&self) -> &str {
        &self.field
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ThemeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "theme field `{}`: {}", self.field, self.message)
    }
}

impl std::error::Error for ThemeError {}

impl ThemeDefinition {
    /// The built-in palette matching the bundled light or dark CSS.
    pub fn builtin(base: ThemeBase) -> Self {
        let (id, name, editor, syntax) = match base {
            ThemeBase::Light => (
                "builtin-light",
                "RustPad Light",
                EditorColors {
                    background: "#ffffff".into(),
                    foreground: "#1a1a2e".into(),
                    caret: "#1a1a2e".into(),
                    selection_background: "#007aff".into(),
                    selection_foreground: "#ffffff".into(),
                    current_line: "#e8e8ed".into(),
                    gutter_background: "#f5f5f7".into(),
                    gutter_foreground: "#8e8e93".into(),
                    search_background: "#ffeb3b".into(),
                    search_foreground: "#1a1a2e".into(),
                    current_search_background: "#ff9800".into(),
                    current_search_foreground: "#ffffff".into(),
                    error: "#e53935".into(),
                    warning: "#fb8c00".into(),
                    info: "#43a047".into(),
                },
                SyntaxColors {
                    comment: "#6c7986".into(),
                    string: "#c41a16".into(),
                    keyword: "#9b2393".into(),
                    type_name: "#267f99".into(),
                    function: "#59873a".into(),
                    builtin: "#59873a".into(),
                    number: "#1c00cf".into(),
                    constant: "#990000".into(),
                    operator: "#1a1a2e".into(),
                    preprocessor: "#643820".into(),
                    tag: "#881280".into(),
                    attribute: "#994500".into(),
                    variable: "#1a1a2e".into(),
                },
            ),
            ThemeBase::Dark => (
                "builtin-dark",
                "RustPad Dark",
                EditorColors {
                    background: "#1e1e2e".into(),
                    foreground: "#cdd6f4".into(),
                    caret: "#f5c2e7".into(),
                    selection_background: "#585b70".into(),
                    selection_foreground: "#cdd6f4".into(),
                    current_line: "#313244".into(),
                    gutter_background: "#181825".into(),
                    gutter_foreground: "#585b70".into(),
                    search_background: "#f9e2af".into(),
                    search_foreground: "#1e1e2e".into(),
                    current_search_background: "#fab387".into(),
                    current_search_foreground: "#1e1e2e".into(),
                    error: "#f38ba8".into(),
                    warning: "#f9e2af".into(),
                    info: "#a6e3a1".into(),
                },
                SyntaxColors {
                    comment: "#6c7086".into(),
                    string: "#a6e3a1".into(),
                    keyword: "#cba6f7".into(),
                    type_name: "#89b4fa".into(),
                    function: "#fab387".into(),
                    builtin: "#fab387".into(),
                    number: "#fab387".into(),
                    constant: "#f38ba8".into(),
                    operator: "#89dceb".into(),
                    preprocessor: "#f5c2e7".into(),
                    tag: "#f38ba8".into(),
                    attribute: "#89b4fa".into(),
                    variable: "#cdd6f4".into(),
                },
            ),
        };
        Self {
            version: SCHEMA_VERSION,
            id: id.into(),
            name: name.into(),
            base,
            editor,
            syntax,
        }
    }

    /// Alias for [`ThemeDefinition::parse`], mirroring [`ThemeDefinition::to_toml`].
    pub fn from_toml(text: &str) -> Result<Self, ThemeError> {
        Self::parse(text)
    }

    /// Parse and validate TOML theme text. Unknown sections and keys are
    /// rejected, and the first invalid field is reported by name.
    pub fn parse(text: &str) -> Result<Self, ThemeError> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Section {
            Top,
            Editor,
            Syntax,
        }

        let mut section = Section::Top;
        let mut version: Option<u32> = None;
        let mut id: Option<String> = None;
        let mut name: Option<String> = None;
        let mut base: Option<ThemeBase> = None;
        let mut editor_values: BTreeMap<String, String> = BTreeMap::new();
        let mut syntax_values: BTreeMap<String, String> = BTreeMap::new();

        for (index, raw_line) in text.lines().enumerate() {
            let line_number = index + 1;
            let without_comment = strip_comment(raw_line);
            let line = without_comment.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(inner) = line.strip_prefix('[') {
                let Some(section_name) = inner.strip_suffix(']') else {
                    return Err(ThemeError::new(
                        "section",
                        format!("line {line_number}: unterminated section header"),
                    ));
                };
                section = match section_name.trim() {
                    "editor" => Section::Editor,
                    "syntax" => Section::Syntax,
                    other => {
                        return Err(ThemeError::new(
                            "section",
                            format!("line {line_number}: unknown section `{other}`"),
                        ))
                    }
                };
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                return Err(ThemeError::new(
                    "schema",
                    format!("line {line_number}: expected `key = value`"),
                ));
            };
            let key = key.trim();
            let value = value.trim();
            if key.is_empty() || value.is_empty() {
                return Err(ThemeError::new(
                    "schema",
                    format!("line {line_number}: expected `key = value`"),
                ));
            }
            match section {
                Section::Top => match key {
                    "version" => {
                        if version.is_some() {
                            return Err(ThemeError::new("version", "duplicate field"));
                        }
                        if !value.bytes().all(|b| b.is_ascii_digit()) {
                            return Err(ThemeError::new(
                                "version",
                                format!("expected an integer, got `{value}`"),
                            ));
                        }
                        let parsed = value.parse::<u32>().map_err(|_| {
                            ThemeError::new("version", format!("invalid version `{value}`"))
                        })?;
                        version = Some(parsed);
                    }
                    "id" => {
                        if id.is_some() {
                            return Err(ThemeError::new("id", "duplicate field"));
                        }
                        id = Some(parse_string(value, "id")?);
                    }
                    "name" => {
                        if name.is_some() {
                            return Err(ThemeError::new("name", "duplicate field"));
                        }
                        name = Some(parse_string(value, "name")?);
                    }
                    "base" => {
                        if base.is_some() {
                            return Err(ThemeError::new("base", "duplicate field"));
                        }
                        let raw = parse_string(value, "base")?;
                        let parsed = ThemeBase::parse(&raw).ok_or_else(|| {
                            ThemeError::new(
                                "base",
                                format!("expected `light` or `dark`, got `{raw}`"),
                            )
                        })?;
                        base = Some(parsed);
                    }
                    other => {
                        return Err(ThemeError::new(
                            other,
                            format!("line {line_number}: unknown top-level field"),
                        ))
                    }
                },
                Section::Editor => {
                    let fields = builtin_editor_fields();
                    if !fields.contains(&key) {
                        return Err(ThemeError::new(
                            format!("editor.{key}"),
                            format!("line {line_number}: unknown editor field"),
                        ));
                    }
                    let parsed = parse_string(value, &format!("editor.{key}"))?;
                    if editor_values.insert(key.to_string(), parsed).is_some() {
                        return Err(ThemeError::new(format!("editor.{key}"), "duplicate field"));
                    }
                }
                Section::Syntax => {
                    let fields = builtin_syntax_fields();
                    if !fields.contains(&key) {
                        return Err(ThemeError::new(
                            format!("syntax.{key}"),
                            format!("line {line_number}: unknown syntax field"),
                        ));
                    }
                    let parsed = parse_string(value, &format!("syntax.{key}"))?;
                    if syntax_values.insert(key.to_string(), parsed).is_some() {
                        return Err(ThemeError::new(format!("syntax.{key}"), "duplicate field"));
                    }
                }
            }
        }

        let version =
            version.ok_or_else(|| ThemeError::new("version", "missing required field"))?;
        let id = id.ok_or_else(|| ThemeError::new("id", "missing required field"))?;
        let name = name.ok_or_else(|| ThemeError::new("name", "missing required field"))?;
        let base = base.ok_or_else(|| ThemeError::new("base", "missing required field"))?;

        let mut theme = ThemeDefinition::builtin(base);
        theme.version = version;
        theme.id = id;
        theme.name = name;
        for (key, value) in editor_values {
            if let Some(slot) = theme.editor.get_mut(&key) {
                *slot = value;
            }
        }
        for (key, value) in syntax_values {
            if let Some(slot) = theme.syntax.get_mut(&key) {
                *slot = value;
            }
        }
        theme.validate()?;
        Ok(theme)
    }

    /// Validate schema version, identity and every colour field.
    pub fn validate(&self) -> Result<(), ThemeError> {
        if self.version != SCHEMA_VERSION {
            return Err(ThemeError::new(
                "version",
                format!(
                    "unsupported theme schema version {} (expected {SCHEMA_VERSION})",
                    self.version
                ),
            ));
        }
        validate_id(&self.id)?;
        validate_name(&self.name)?;
        for (key, value) in self.editor.entries() {
            validate_color(&format!("editor.{key}"), value)?;
        }
        for (key, value) in self.syntax.entries() {
            validate_color(&format!("syntax.{key}"), value)?;
        }
        Ok(())
    }

    /// Set one editor colour by its schema key. Returns false for unknown keys;
    /// call [`ThemeDefinition::validate`] before applying the edited theme.
    pub fn set_editor_color(&mut self, key: &str, value: impl Into<String>) -> bool {
        match self.editor.get_mut(key) {
            Some(slot) => {
                *slot = value.into();
                true
            }
            None => false,
        }
    }

    /// Set one syntax colour by its schema key. Returns false for unknown keys.
    pub fn set_syntax_color(&mut self, key: &str, value: impl Into<String>) -> bool {
        match self.syntax.get_mut(key) {
            Some(slot) => {
                *slot = value.into();
                true
            }
            None => false,
        }
    }

    /// Serialize to deterministic, versioned TOML accepted by
    /// [`ThemeDefinition::parse`].
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("version = {}\n", self.version));
        out.push_str(&format!("id = {}\n", quote(&self.id)));
        out.push_str(&format!("name = {}\n", quote(&self.name)));
        out.push_str(&format!("base = {}\n", quote(self.base.as_str())));
        out.push_str("\n[editor]\n");
        for (key, value) in self.editor.entries() {
            out.push_str(&format!("{key} = {}\n", quote(value)));
        }
        out.push_str("\n[syntax]\n");
        for (key, value) in self.syntax.entries() {
            out.push_str(&format!("{key} = {}\n", quote(value)));
        }
        out
    }
}

fn builtin_editor_fields() -> [&'static str; 15] {
    [
        "background",
        "foreground",
        "caret",
        "selection_background",
        "selection_foreground",
        "current_line",
        "gutter_background",
        "gutter_foreground",
        "search_background",
        "search_foreground",
        "current_search_background",
        "current_search_foreground",
        "error",
        "warning",
        "info",
    ]
}

fn builtin_syntax_fields() -> [&'static str; 13] {
    [
        "comment",
        "string",
        "keyword",
        "type",
        "function",
        "builtin",
        "number",
        "constant",
        "operator",
        "preprocessor",
        "tag",
        "attribute",
        "variable",
    ]
}

fn validate_id(id: &str) -> Result<(), ThemeError> {
    if id.is_empty() {
        return Err(ThemeError::new("id", "theme id must not be empty"));
    }
    if id.len() > 64 {
        return Err(ThemeError::new(
            "id",
            "theme id must be at most 64 characters",
        ));
    }
    let mut bytes = id.bytes();
    let first = bytes.next().unwrap();
    if !first.is_ascii_alphanumeric() {
        return Err(ThemeError::new(
            "id",
            "theme id must start with an ASCII letter or digit",
        ));
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err(ThemeError::new(
            "id",
            "theme id may only contain ASCII letters, digits, `-` and `_`",
        ));
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<(), ThemeError> {
    if name.trim().is_empty() {
        return Err(ThemeError::new("name", "theme name must not be empty"));
    }
    if name.chars().count() > 120 {
        return Err(ThemeError::new(
            "name",
            "theme name must be at most 120 characters",
        ));
    }
    if name.chars().any(|c| c.is_control()) {
        return Err(ThemeError::new(
            "name",
            "theme name must not contain control characters",
        ));
    }
    Ok(())
}

fn validate_color(field: &str, value: &str) -> Result<(), ThemeError> {
    let Some(hex) = value.strip_prefix('#') else {
        return Err(ThemeError::new(
            field,
            format!("expected a `#`-prefixed hex colour, got `{value}`"),
        ));
    };
    if !matches!(hex.len(), 3 | 4 | 6 | 8) {
        return Err(ThemeError::new(
            field,
            format!("hex colour `{value}` must have 3, 4, 6 or 8 digits after `#`"),
        ));
    }
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ThemeError::new(
            field,
            format!("`{value}` contains non-hexadecimal digits"),
        ));
    }
    Ok(())
}

fn strip_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
        } else if ch == '#' {
            return &line[..index];
        }
    }
    line
}

fn parse_string(value: &str, field: &str) -> Result<String, ThemeError> {
    let mut chars = value.chars();
    if chars.next() != Some('"') {
        return Err(ThemeError::new(
            field,
            format!("expected a double-quoted string, got `{value}`"),
        ));
    }
    let mut out = String::new();
    let mut escaped = false;
    let mut closed = false;
    for ch in chars.by_ref() {
        if escaped {
            match ch {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                other => {
                    return Err(ThemeError::new(
                        field,
                        format!("unsupported escape sequence `\\{other}`"),
                    ))
                }
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            closed = true;
            break;
        } else {
            out.push(ch);
        }
    }
    if !closed {
        return Err(ThemeError::new(field, "unterminated string"));
    }
    if chars.next().is_some() {
        return Err(ThemeError::new(
            field,
            "unexpected characters after closing quote",
        ));
    }
    Ok(out)
}

fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}
