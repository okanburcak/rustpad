//! T094 – Custom theme editor: load, preview, import, export and reset
//! user-defined editor colours and syntax styles.
//!
//! Custom themes use a small, versioned TOML schema:
//!
//! ```toml
//! version = 1
//! id = "midnight"
//! name = "Midnight"
//! base = "dark"
//!
//! [editor]
//! background = "#1e1e2e"
//! foreground = "#cdd6f4"
//! # ... optional overrides fall back to the "base" built-in palette
//!
//! [syntax]
//! keyword = "#cba6f7"
//! # ...
//! ```
//!
//! Omitted colours inherit from the built-in Light or Dark palette selected by
//! `base`. Every supplied colour is validated as a CSS hex colour. Failures
//! carry the exact offending field (for example `editor.background`), and an
//! invalid import or edit leaves the previously applied theme, its CSS provider
//! and its GtkSourceView style scheme untouched.
//!
//! [`ThemeEditor`] owns a display-level CSS provider for editor colours and a
//! generated GtkSourceView style scheme for syntax styles. Register each open
//! editor buffer with [`ThemeEditor::register_buffer`]; applying, editing,
//! re-applying and resetting then update every registered view, while CSS
//! changes also reach all editor views on the display. [`ThemeEditor::preview`]
//! renders an isolated preview without changing the active theme.

mod editor;
mod model;
mod render;

pub use editor::{ThemeEditor, ThemePreview};
pub use model::{
    EditorColors, SyntaxColors, ThemeBase, ThemeDefinition, ThemeError, SCHEMA_VERSION,
};
pub use render::{render_editor_css, render_preview_css, render_scheme_xml};

#[cfg(test)]
mod tests;
