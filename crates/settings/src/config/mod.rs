//! Versioned TOML preferences for RustPad (T092).
//!
//! The settings file lives at `$XDG_CONFIG_HOME/rustpad/settings.toml` (or
//! `$HOME/.config/rustpad/settings.toml`) and carries a top-level `version`.
//! It covers five sections:
//!
//! * `[editor]` — editing behavior, with syntax highlighting on by default;
//! * `[appearance]` — theme, font, toolbar visibility/actions;
//! * `[tools]` — built-in JSON/XML formatter toggles (both on by default) and
//!   optional `[[tools.commands]]` user commands;
//! * `[keyboard.shortcuts]` — per-action shortcut overrides, falling back to
//!   the base registry shortcuts when a profile is fresh or partially migrated;
//! * `[performance]` — large-file/search/window/worker/command limits.
//!
//! Loading is always non-fatal and read-only:
//!
//! * a missing file yields [`Settings::default`] with [`LoadStatus::Fresh`];
//! * malformed TOML yields defaults with [`LoadStatus::InvalidSyntax`] and the
//!   original file remains byte-for-byte untouched on disk;
//! * valid TOML with invalid known values keeps valid fields, substitutes the
//!   documented default for each invalid field and reports a [`Diagnostic`];
//! * a missing/legacy schema version is migrated in memory.
//!
//! Only an explicit save (`LoadedSettings::save`, `LoadedSettings::save_to`,
//! `Settings::save_to` or a [`SettingsStore`] save) writes the file.  Saving
//! starts from the parsed original document and updates only known fields, so
//! unknown future keys/tables and comments survive a compatible save.
//!
//! The documented defaults are available as [`DEFAULT_SETTINGS_TOML`], which
//! is also the template used for a fresh profile's first save.

mod model;
mod parse;
mod render;
mod store;
#[cfg(test)]
mod tests;

pub use model::*;
pub use parse::parse_text as parse_toml;
pub use render::{
    apply_settings, documented_default_toml, settings_to_toml, DEFAULT_SETTINGS_TOML,
};
pub use store::*;

/// Alias used by callers that prefer "config" terminology.
pub type Config = Settings;
/// Alias used by callers that prefer "preferences" terminology.
pub type Preferences = Settings;
/// Alias for the path-bound store.
pub type ConfigStore = SettingsStore;
