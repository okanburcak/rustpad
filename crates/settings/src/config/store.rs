//! Filesystem loading and deliberate, atomic saving.
//!
//! Loading is read-only.  In particular, a malformed or invalid settings file
//! is never rewritten (or deleted) while starting up: the effective defaults
//! live in memory and the file on disk stays exactly as the user left it until
//! an explicit save repairs it.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use toml_edit::DocumentMut;

use super::model::*;
use super::parse::parse_text;
use super::render::{apply_settings, documented_default_toml, parse_document};

/// Resolve the settings path from XDG/HOME values without touching the
/// environment.  `XDG_CONFIG_HOME` wins when it is non-empty and absolute;
/// otherwise `$HOME/.config/rustpad/settings.toml` is used. Relative or empty
/// XDG values are ignored, matching the session and state-path rules.
pub fn config_path_for(
    xdg_config_home: Option<OsString>,
    home: Option<OsString>,
) -> Option<PathBuf> {
    if let Some(base) = xdg_config_home.filter(|value| !value.is_empty()) {
        let base = PathBuf::from(base);
        if base.is_absolute() {
            return Some(base.join(CONFIG_DIR_NAME).join(CONFIG_FILE_NAME));
        }
    }
    home.map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .map(|home| {
            home.join(".config")
                .join(CONFIG_DIR_NAME)
                .join(CONFIG_FILE_NAME)
        })
}

/// Default per-user settings path from the process environment.
pub fn default_config_path() -> Option<PathBuf> {
    config_path_for(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

/// Load settings from `path`.  This function never returns a startup error:
/// missing, unreadable and malformed files all produce documented defaults
/// plus diagnostics, and none of them modify the file.
pub fn load_from_path(path: &Path) -> LoadedSettings {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return LoadedSettings::from_parts(
                Settings::default(),
                Vec::new(),
                LoadStatus::Fresh,
                None,
                Some(path.to_path_buf()),
            );
        }
        Err(error) => {
            return LoadedSettings::from_parts(
                Settings::default(),
                vec![Diagnostic::new(
                    DiagnosticKind::Io,
                    None::<String>,
                    format!(
                        "could not read settings file {}: {error}; using documented defaults without changing the file",
                        path.display()
                    ),
                )],
                LoadStatus::IoError,
                None,
                Some(path.to_path_buf()),
            );
        }
    };

    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            return LoadedSettings::from_parts(
                Settings::default(),
                vec![Diagnostic::syntax(format!(
                    "settings file {} is not valid UTF-8 ({error}); using documented defaults without changing the file",
                    path.display()
                ))],
                LoadStatus::InvalidSyntax,
                None,
                Some(path.to_path_buf()),
            );
        }
    };

    let loaded = parse_text(&text);
    let (settings, diagnostics, status, document, _) = loaded.into_parts();
    LoadedSettings::from_parts(
        settings,
        diagnostics,
        status,
        document,
        Some(path.to_path_buf()),
    )
}

/// Load the default per-user settings file.  If no home/config directory can
/// be resolved the result is an in-memory fresh profile.  When the canonical
/// `settings.toml` is absent, a legacy `config.toml` beside it is read (still
/// without changing either file).
pub fn load_default() -> LoadedSettings {
    match default_config_path() {
        Some(path) => {
            if !path.exists() {
                let legacy = path.with_file_name(LEGACY_CONFIG_FILE_NAME);
                if legacy.exists() {
                    return load_from_path(&legacy);
                }
            }
            load_from_path(&path)
        }
        None => LoadedSettings::fresh(),
    }
}

/// Parse settings from a TOML string (no filesystem access).
pub fn load_from_str(source: &str) -> LoadedSettings {
    parse_text(source)
}

/// Alias for [`load_from_str`].
pub fn parse_str(source: &str) -> LoadedSettings {
    load_from_str(source)
}

fn fresh_document() -> DocumentMut {
    parse_document(documented_default_toml())
        .expect("the built-in documented defaults are valid TOML")
}

/// Build the repaired/migrated document for `loaded`.
fn rebuild_document(loaded: &LoadedSettings) -> Result<(DocumentMut, Settings), SettingsError> {
    let base_text = match &loaded.document {
        Some(document) => document.to_string(),
        None => documented_default_toml().to_owned(),
    };
    let base =
        parse_document(&base_text).map_err(|error| SettingsError::Encode(error.to_string()))?;
    Ok(prepare_document_for_save(base, &loaded.settings))
}

fn prepare_document_for_save(base: DocumentMut, settings: &Settings) -> (DocumentMut, Settings) {
    let proposed = apply_settings(base, settings);
    // The same parser repairs settings read from disk and drafts saved through
    // the public API. Continue from the decorated TOML representation.
    let repaired = parse_text(&proposed.to_string()).settings;
    let document = if &repaired == settings {
        proposed
    } else {
        apply_settings(proposed, &repaired)
    };
    (document, repaired)
}

/// Write `bytes` atomically by creating a temporary file beside `path` and
/// renaming it into place.  Parent directories are created on demand.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), SettingsError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let pid = std::process::id();
    let mut last_error = None;
    for _ in 0..16 {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let name = format!(".rustpad-settings-{pid}-{sequence}.tmp");
        let temp = match parent {
            Some(parent) => parent.join(&name),
            None => PathBuf::from(&name),
        };
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(mut file) => {
                let written = file
                    .write_all(bytes)
                    .and_then(|_| file.flush())
                    .and_then(|_| file.sync_all());
                drop(file);
                let result = written.and_then(|_| fs::rename(&temp, path));
                if let Err(error) = result {
                    let _ = fs::remove_file(&temp);
                    return Err(error.into());
                }
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
                continue;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(last_error.map(SettingsError::Io).unwrap_or_else(|| {
        SettingsError::Io(io::Error::other("could not allocate settings temp file"))
    }))
}

impl Settings {
    /// Load from `path` without modifying it.  Alias for [`load_from_path`].
    pub fn load(path: &Path) -> LoadedSettings {
        load_from_path(path)
    }

    /// Load from `path` without modifying it.
    pub fn load_from_path(path: &Path) -> LoadedSettings {
        load_from_path(path)
    }

    /// Parse a TOML settings string.
    pub fn parse(source: &str) -> LoadedSettings {
        load_from_str(source)
    }

    /// Load the default per-user settings file without modifying it.
    pub fn load_default() -> LoadedSettings {
        load_default()
    }

    /// Alias for [`Settings::load_from_path`].
    pub fn load_from_file(path: &Path) -> LoadedSettings {
        load_from_path(path)
    }

    /// Render this configuration as documented TOML.
    pub fn to_toml(&self) -> String {
        super::render::settings_to_toml(self)
    }

    /// Deliberately save this configuration to `path`.  If `path` currently
    /// contains valid TOML, unknown fields and comments are preserved; if it
    /// is malformed, this explicit save replaces it with a valid repaired file.
    pub fn save_to(&self, path: &Path) -> Result<(), SettingsError> {
        let base = match fs::read(path) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(text) => match parse_document(&text) {
                    Ok(document) => document,
                    Err(_) => fresh_document(),
                },
                Err(_) => fresh_document(),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => fresh_document(),
            Err(error) => return Err(error.into()),
        };
        let (document, _) = prepare_document_for_save(base, self);
        let text = document.to_string();
        write_atomic(path, text.as_bytes())
    }
}

impl LoadedSettings {
    /// Save the current in-memory configuration back to the path it was
    /// loaded from.  This is the deliberate repair/migration action; loading
    /// alone never calls it.
    pub fn save(&mut self) -> Result<(), SettingsError> {
        let path = self.path.clone().ok_or(SettingsError::NoPath)?;
        self.save_to(&path)
    }

    /// Deliberately save the current in-memory configuration to `path`,
    /// preserving unknown fields from the parsed original document.
    pub fn save_to(&mut self, path: &Path) -> Result<(), SettingsError> {
        let (rebuilt, settings) = rebuild_document(self)?;
        let text = rebuilt.to_string();
        write_atomic(path, text.as_bytes())?;
        self.document = Some(rebuilt);
        self.settings = settings;
        self.path = Some(path.to_path_buf());
        self.status = LoadStatus::Loaded;
        self.diagnostics.clear();
        Ok(())
    }

    /// Alias for [`LoadedSettings::save_to`].
    pub fn save_to_path(&mut self, path: &Path) -> Result<(), SettingsError> {
        self.save_to(path)
    }
}

/// A path-bound settings store, convenient for the application shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The default per-user store, if a config directory can be resolved.
    pub fn default_location() -> Option<Self> {
        default_config_path().map(Self::new)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load without modifying disk.
    pub fn load(&self) -> LoadedSettings {
        load_from_path(&self.path)
    }

    /// Deliberately save a loaded/edited configuration back to this store.
    pub fn save(&self, loaded: &mut LoadedSettings) -> Result<(), SettingsError> {
        loaded.save_to(&self.path)
    }

    /// Deliberately save a standalone configuration.  Unknown fields already
    /// present in a valid file are preserved.
    pub fn save_settings(&self, settings: &Settings) -> Result<(), SettingsError> {
        settings.save_to(&self.path)
    }
}

/// Convenience wrapper matching the config terminology.
pub fn load_config(path: &Path) -> LoadedSettings {
    load_from_path(path)
}

/// Convenience wrapper matching the config terminology.
pub fn save_config(settings: &Settings, path: &Path) -> Result<(), SettingsError> {
    settings.save_to(path)
}
