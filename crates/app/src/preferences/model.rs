//! Transactional preferences session (T098).
//!
//! The session pairs an untouched [`LoadedSettings`] snapshot with an editable
//! draft [`Settings`] value.  Editing the draft never touches disk; only an
//! explicit [`PreferencesSession::apply`] writes the versioned TOML file
//! through the settings crate, which preserves compatible unknown fields from
//! the original document.  Cancelling restores the last applied snapshot and
//! defaults reset only the draft, so a deliberately applied value is the only
//! thing that can survive a restart.

use std::path::{Path, PathBuf};

use rustpad_settings::config::{
    load_from_path, Diagnostic, LoadStatus, LoadedSettings, Settings, SettingsError,
};

/// An editable draft layered on top of one loaded settings document.
pub struct PreferencesSession {
    loaded: LoadedSettings,
    draft: Settings,
    path: Option<PathBuf>,
}

impl PreferencesSession {
    /// Build a session from an already loaded settings snapshot.  Loading never
    /// writes to disk.
    pub fn from_loaded(loaded: LoadedSettings) -> Self {
        let path = loaded.path().map(Path::to_path_buf);
        let draft = loaded.settings.clone();
        Self {
            loaded,
            draft,
            path,
        }
    }

    /// Load the session from `path` without modifying the file.
    pub fn from_path(path: impl AsRef<Path>) -> Self {
        Self::from_loaded(load_from_path(path.as_ref()))
    }

    /// Path the session writes on Apply, if one could be resolved.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Replace the destination path (used by callers that provide a profile
    /// path after loading a fresh in-memory snapshot).
    pub fn set_path(&mut self, path: Option<PathBuf>) {
        self.path = path;
    }

    /// The last loaded/applied snapshot (status, diagnostics and document).
    pub fn loaded(&self) -> &LoadedSettings {
        &self.loaded
    }

    /// The committed settings (the values currently applied to the shell and
    /// the last values written on a successful Apply).
    pub fn committed(&self) -> &Settings {
        &self.loaded.settings
    }

    /// The mutable working draft shown by the preferences dialog.
    pub fn draft(&self) -> &Settings {
        &self.draft
    }

    pub fn draft_mut(&mut self) -> &mut Settings {
        &mut self.draft
    }

    pub fn set_draft(&mut self, draft: Settings) {
        self.draft = draft;
    }

    /// True when the draft differs from the committed snapshot.
    pub fn is_dirty(&self) -> bool {
        self.draft != self.loaded.settings
    }

    /// Diagnostics reported by the most recent load/apply...
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.loaded.diagnostics
    }

    pub fn status(&self) -> LoadStatus {
        self.loaded.status()
    }

    /// True when the loaded file was malformed/invalid and has not been
    /// repaired yet.  The file on disk is untouched until an explicit Apply.
    pub fn needs_repair(&self) -> bool {
        self.loaded.needs_repair()
    }

    pub fn recovered_from_invalid_file(&self) -> bool {
        self.loaded.recovered_from_invalid_file()
    }

    /// Reset the draft to the documented defaults without changing disk.
    /// Unknown future fields still survive the next compatible save because
    /// they live in the loaded TOML document, not in the draft model.
    pub fn reset_to_defaults(&mut self) {
        let version = self.loaded.settings.version;
        self.draft = Settings {
            version,
            ..Settings::default()
        };
    }

    /// Revert unapplied draft changes to the committed snapshot.
    pub fn cancel(&mut self) {
        self.draft = self.loaded.settings.clone();
    }

    /// Deliberately save the draft to disk.  On success the saved snapshot
    /// becomes the committed baseline; on failure the file and baseline are
    /// left unchanged so the user can retry or cancel.
    pub fn apply(&mut self) -> Result<(), SettingsError> {
        let path = self.path.clone().ok_or(SettingsError::NoPath)?;
        let mut loaded = self.loaded.clone();
        loaded.settings = self.draft.clone();
        loaded.save_to(&path)?;
        self.loaded = loaded;
        self.draft = self.loaded.settings.clone();
        Ok(())
    }

    /// Short human-readable summary of the load status and diagnostics.
    pub fn diagnostics_text(&self) -> String {
        let path = self
            .path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "(no settings path)".to_owned());
        let mut lines = vec![format!(
            "Settings file: {path} ({:?})",
            self.loaded.status()
        )];
        if self.loaded.recovered_from_invalid_file() {
            lines.push(
                "The file on disk is invalid and was left unchanged; Apply saves a repaired copy."
                    .to_owned(),
            );
        } else if self.loaded.needs_repair() {
            lines.push(
                "The profile was migrated or recovered in memory; Apply writes the repaired file."
                    .to_owned(),
            );
        }
        for diagnostic in &self.loaded.diagnostics {
            lines.push(diagnostic.to_string());
        }
        lines.join("\n")
    }
}

impl std::fmt::Debug for PreferencesSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreferencesSession")
            .field("status", &self.loaded.status())
            .field("dirty", &self.is_dirty())
            .field("path", &self.path)
            .finish()
    }
}
