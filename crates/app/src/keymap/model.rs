//! Keyboard shortcut model: inspectable actions, rebinding, clearing, conflict
//! detection and desktop-reserved chord warnings.
//!
//! The model is toolkit-independent. It starts from a [`CommandRegistry`]
//! (including the three formatter actions `pretty-print`, `minify` and
//! `validate`) and keeps an explicit override per action: absent (default),
//! cleared (no shortcut) or a custom canonical accelerator. Native text-view
//! bindings are visible and participate in conflict checks too, so a custom
//! shell shortcut can never silently steal Ctrl+Z, Ctrl+C or Return.

use std::collections::BTreeMap;
use std::fmt;

use crate::shell::{display_accel, normalize_accel, Binding, CommandRegistry, MenuSlot};

use super::store::{KeymapStore, StoreError};

/// A key combination commonly owned by the Ubuntu/GNOME desktop. Binding one
/// of these in RustPad would usually be intercepted before the application
/// sees it, so the editor rejects it with an explicit, visible explanation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopReservation {
    SuperKey,
    AltF4,
    AltTab,
    AltF2,
    CtrlAltDelete,
    Terminal,
    LockScreen,
    ShowDesktop,
    WorkspaceSwitch,
    TtySwitch,
    PrintScreen,
}

impl DesktopReservation {
    pub fn label(self) -> &'static str {
        match self {
            DesktopReservation::SuperKey => "Super key",
            DesktopReservation::AltF4 => "Alt+F4 closes windows",
            DesktopReservation::AltTab => "Alt+Tab switches windows",
            DesktopReservation::AltF2 => "Alt+F2 opens the desktop run dialog",
            DesktopReservation::CtrlAltDelete => "Ctrl+Alt+Delete opens the logout dialog",
            DesktopReservation::Terminal => "Ctrl+Alt+T opens the terminal on Ubuntu",
            DesktopReservation::LockScreen => "Ctrl+Alt+L locks the screen on Ubuntu",
            DesktopReservation::ShowDesktop => "Ctrl+Alt+D shows the desktop on Ubuntu",
            DesktopReservation::WorkspaceSwitch => {
                "Ctrl+Alt+Left/Right/Page Up/Page Down switches desktop workspaces"
            }
            DesktopReservation::TtySwitch => "Ctrl+Alt+F1–F12 switches virtual terminals",
            DesktopReservation::PrintScreen => "Print is the desktop screenshot key",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            DesktopReservation::SuperKey => {
                "the GNOME shell reserves the Super key for overview and system shortcuts"
            }
            DesktopReservation::AltF4 => "the desktop uses Alt+F4 to close the active window",
            DesktopReservation::AltTab => "the desktop uses Alt+Tab for its window switcher",
            DesktopReservation::AltF2 => "GNOME uses Alt+F2 for its command prompt",
            DesktopReservation::CtrlAltDelete => {
                "the desktop reserves Ctrl+Alt+Delete for the session logout dialog"
            }
            DesktopReservation::Terminal => "Ubuntu reserves Ctrl+Alt+T for launching a terminal",
            DesktopReservation::LockScreen => "Ubuntu reserves Ctrl+Alt+L for locking the screen",
            DesktopReservation::ShowDesktop => "Ubuntu reserves Ctrl+Alt+D for showing the desktop",
            DesktopReservation::WorkspaceSwitch => {
                "the desktop intercepts this combination for workspace navigation"
            }
            DesktopReservation::TtySwitch => {
                "the kernel/desktop intercepts Ctrl+Alt+F-keys for virtual terminals"
            }
            DesktopReservation::PrintScreen => {
                "the desktop screenshot service intercepts the Print key"
            }
        }
    }
}

/// Error returned by a rejected inspect/rebind/clear/reset operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeymapError {
    UnknownAction(String),
    NoActionSelected,
    InvalidAccelerator(String),
    Conflict {
        accelerator: String,
        owner_action: String,
        owner_label: String,
    },
    DesktopReserved {
        accelerator: String,
        reservation: DesktopReservation,
    },
    Storage(String),
}

impl fmt::Display for KeymapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeymapError::UnknownAction(action) => write!(formatter, "unknown action {action}"),
            KeymapError::NoActionSelected => formatter.write_str("select an action first"),
            KeymapError::InvalidAccelerator(accel) => {
                if accel.trim().is_empty() {
                    formatter.write_str("enter a shortcut such as Ctrl+Shift+S")
                } else {
                    write!(formatter, "“{accel}” is not a valid keyboard shortcut")
                }
            }
            KeymapError::Conflict {
                accelerator,
                owner_action,
                owner_label,
            } => write!(
                formatter,
                "{} is already assigned to {owner_label} ({owner_action}); rebind or clear that action first",
                display_accel(accelerator)
            ),
            KeymapError::DesktopReserved {
                accelerator,
                reservation,
            } => write!(
                formatter,
                "{} is reserved by the desktop: {}. Choose another shortcut",
                display_accel(accelerator),
                reservation.description()
            ),
            KeymapError::Storage(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for KeymapError {}

impl From<StoreError> for KeymapError {
    fn from(error: StoreError) -> Self {
        KeymapError::Storage(error.to_string())
    }
}

/// A saved entry that could not be applied, kept so the UI can report it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeymapNotice {
    pub action: String,
    pub message: String,
}

impl fmt::Display for KeymapNotice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.action.is_empty() {
            formatter.write_str(&self.message)
        } else {
            write!(formatter, "{}: {}", self.action, self.message)
        }
    }
}

/// The owner of an accelerator when a proposed binding conflicts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictInfo {
    pub action: String,
    pub label: String,
    pub accelerator: String,
}

/// Result of an accepted edit. `changed` is false for an idempotent request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeymapChange {
    pub action: String,
    pub label: String,
    pub previous: Option<String>,
    pub current: Option<String>,
    pub previous_modified: bool,
    pub modified: bool,
    pub changed: bool,
}

/// One inspectable action, as shown by the shortcuts editor and used to build
/// menu labels and toolbar tooltips.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionEntry {
    pub action: String,
    pub label: String,
    pub menu: MenuSlot,
    pub default_accelerator: Option<String>,
    pub accelerator: Option<String>,
    pub default_native: bool,
    pub modified: bool,
    pub cleared: bool,
}

impl ActionEntry {
    /// Human-readable key, e.g. `Ctrl+Alt+F`, or `None` when unbound.
    pub fn display_accelerator(&self) -> Option<String> {
        self.accelerator.as_deref().map(display_accel)
    }

    pub fn default_display_accelerator(&self) -> Option<String> {
        self.default_accelerator.as_deref().map(display_accel)
    }

    /// Toolbar tooltip with a human-readable shortcut.
    pub fn tooltip(&self) -> String {
        let label = self.label.trim_end_matches('…');
        match self.display_accelerator() {
            Some(keys) => format!("{label} ({keys})"),
            None => label.to_owned(),
        }
    }
}

#[derive(Clone, Debug)]
struct ActionState {
    action: String,
    label: String,
    menu: MenuSlot,
    default_accelerator: Option<String>,
    default_native: bool,
    accelerator: Option<String>,
    modified: bool,
    cleared: bool,
}

/// Mutable shortcut customization model.
#[derive(Clone, Debug, Default)]
pub struct Keymap {
    actions: Vec<ActionState>,
    /// Compatible action keys from a newer version's shortcut table. They are
    /// kept untouched when this version saves the table back.
    unknown_stored: BTreeMap<String, String>,
    notices: Vec<KeymapNotice>,
}

impl Keymap {
    /// Build the default shortcut table from the built-in command registry.
    pub fn from_registry(registry: &CommandRegistry) -> Self {
        let actions = registry
            .specs()
            .iter()
            .map(|spec| {
                let default_accelerator = spec
                    .binding
                    .accelerator()
                    .map(|accel| normalize_accel(accel).unwrap_or_else(|| accel.to_owned()));
                ActionState {
                    action: spec.action.to_owned(),
                    label: spec.label.replace('_', ""),
                    menu: spec.menu,
                    default_accelerator: default_accelerator.clone(),
                    default_native: matches!(spec.binding, Binding::Native(_)),
                    accelerator: default_accelerator,
                    modified: false,
                    cleared: false,
                }
            })
            .collect();
        Self {
            actions,
            unknown_stored: BTreeMap::new(),
            notices: Vec::new(),
        }
    }

    pub fn contains(&self, action: &str) -> bool {
        self.index_of(action).is_some()
    }

    fn index_of(&self, action: &str) -> Option<usize> {
        self.actions.iter().position(|entry| entry.action == action)
    }

    pub fn entries(&self) -> Vec<ActionEntry> {
        self.actions
            .iter()
            .map(|entry| ActionEntry {
                action: entry.action.clone(),
                label: entry.label.clone(),
                menu: entry.menu,
                default_accelerator: entry.default_accelerator.clone(),
                accelerator: entry.accelerator.clone(),
                default_native: entry.default_native,
                modified: entry.modified,
                cleared: entry.cleared,
            })
            .collect()
    }

    pub fn entry(&self, action: &str) -> Option<ActionEntry> {
        let index = self.index_of(action)?;
        Some(ActionEntry {
            action: self.actions[index].action.clone(),
            label: self.actions[index].label.clone(),
            menu: self.actions[index].menu,
            default_accelerator: self.actions[index].default_accelerator.clone(),
            accelerator: self.actions[index].accelerator.clone(),
            default_native: self.actions[index].default_native,
            modified: self.actions[index].modified,
            cleared: self.actions[index].cleared,
        })
    }

    pub fn binding(&self, action: &str) -> Option<String> {
        self.index_of(action)
            .and_then(|index| self.actions[index].accelerator.clone())
    }

    /// Human-readable accelerator (`Ctrl+Shift+S`) for menus and tooltips.
    pub fn display_binding(&self, action: &str) -> Option<String> {
        self.binding(action).as_deref().map(display_accel)
    }

    pub fn is_modified(&self, action: &str) -> bool {
        self.index_of(action)
            .is_some_and(|index| self.actions[index].modified)
    }

    pub fn notices(&self) -> &[KeymapNotice] {
        &self.notices
    }

    pub fn clear_notices(&mut self) {
        self.notices.clear();
    }

    /// The action currently owning `accel`, ignoring `ignore_action` (used when
    /// validating an action's own existing binding).
    pub fn conflict_for(&self, ignore_action: Option<&str>, accel: &str) -> Option<ConflictInfo> {
        let wanted = parse_accelerator(accel)?;
        self.actions
            .iter()
            .find(|entry| {
                Some(entry.action.as_str()) != ignore_action
                    && entry.accelerator.as_deref() == Some(wanted.as_str())
            })
            .map(|entry| ConflictInfo {
                action: entry.action.clone(),
                label: entry.label.clone(),
                accelerator: wanted,
            })
    }

    /// Normalize and validate an accelerator's spelling and desktop
    /// reservation, ignoring conflicts with the current shortcut table.
    fn validate_accelerator(accel: &str) -> Result<String, KeymapError> {
        let normalized = parse_accelerator(accel)
            .ok_or_else(|| KeymapError::InvalidAccelerator(accel.trim().to_owned()))?;
        if let Some(reservation) = desktop_reservation(&normalized) {
            return Err(KeymapError::DesktopReserved {
                accelerator: normalized,
                reservation,
            });
        }
        Ok(normalized)
    }

    /// Validate a proposed accelerator without changing the model. Used both
    /// for live previews and before committing an edit or loading a profile.
    pub fn check_binding(&self, action: Option<&str>, accel: &str) -> Result<String, KeymapError> {
        let normalized = Self::validate_accelerator(accel)?;
        if let Some(conflict) = self.conflict_for(action, &normalized) {
            return Err(KeymapError::Conflict {
                accelerator: normalized,
                owner_action: conflict.action,
                owner_label: conflict.label,
            });
        }
        Ok(normalized)
    }

    /// Rebind `action` to `accel`. Rebinding back to the built-in default
    /// removes the override instead of storing a redundant copy.
    pub fn rebind(&mut self, action: &str, accel: &str) -> Result<KeymapChange, KeymapError> {
        let index = self
            .index_of(action)
            .ok_or_else(|| KeymapError::UnknownAction(action.to_owned()))?;
        let normalized = self.check_binding(Some(action), accel)?;
        let previous = self.actions[index].accelerator.clone();
        let previous_modified = self.actions[index].modified;
        if self.actions[index].default_accelerator.as_deref() == Some(normalized.as_str()) {
            self.actions[index].accelerator = self.actions[index].default_accelerator.clone();
            self.actions[index].modified = false;
            self.actions[index].cleared = false;
        } else {
            self.actions[index].accelerator = Some(normalized);
            self.actions[index].modified = true;
            self.actions[index].cleared = false;
        }
        let current = self.actions[index].accelerator.clone();
        let modified = self.actions[index].modified;
        let changed = previous != current || previous_modified != modified;
        Ok(KeymapChange {
            action: action.to_owned(),
            label: self.actions[index].label.clone(),
            previous,
            current,
            previous_modified,
            modified,
            changed,
        })
    }

    /// Remove the shortcut for `action`.
    pub fn clear(&mut self, action: &str) -> Result<KeymapChange, KeymapError> {
        let index = self
            .index_of(action)
            .ok_or_else(|| KeymapError::UnknownAction(action.to_owned()))?;
        let previous = self.actions[index].accelerator.clone();
        let previous_modified = self.actions[index].modified;
        if self.actions[index].default_accelerator.is_some() {
            self.actions[index].accelerator = None;
            self.actions[index].modified = true;
            self.actions[index].cleared = true;
        } else {
            self.actions[index].accelerator = None;
            self.actions[index].modified = false;
            self.actions[index].cleared = false;
        }
        let modified = self.actions[index].modified;
        Ok(KeymapChange {
            action: action.to_owned(),
            label: self.actions[index].label.clone(),
            previous: previous.clone(),
            current: self.actions[index].accelerator.clone(),
            previous_modified,
            modified,
            changed: previous != self.actions[index].accelerator || previous_modified != modified,
        })
    }

    /// Restore the built-in shortcut for one action.
    pub fn reset(&mut self, action: &str) -> Result<KeymapChange, KeymapError> {
        let index = self
            .index_of(action)
            .ok_or_else(|| KeymapError::UnknownAction(action.to_owned()))?;
        let default = self.actions[index].default_accelerator.clone();
        if let Some(accel) = &default {
            if let Some(conflict) = self.conflict_for(Some(action), accel) {
                return Err(KeymapError::Conflict {
                    accelerator: conflict.accelerator,
                    owner_action: conflict.action,
                    owner_label: conflict.label,
                });
            }
        }
        let previous = self.actions[index].accelerator.clone();
        let previous_modified = self.actions[index].modified;
        self.actions[index].accelerator = default;
        self.actions[index].modified = false;
        self.actions[index].cleared = false;
        let modified = self.actions[index].modified;
        Ok(KeymapChange {
            action: action.to_owned(),
            label: self.actions[index].label.clone(),
            previous: previous.clone(),
            current: self.actions[index].accelerator.clone(),
            previous_modified,
            modified,
            changed: previous != self.actions[index].accelerator || previous_modified != modified,
        })
    }

    /// Restore every action to its built-in shortcut in one conflict-free step.
    pub fn reset_all(&mut self) -> Vec<KeymapChange> {
        let mut changes = Vec::new();
        for entry in &mut self.actions {
            let previous = entry.accelerator.clone();
            let previous_modified = entry.modified;
            entry.accelerator = entry.default_accelerator.clone();
            entry.modified = false;
            entry.cleared = false;
            let changed = previous != entry.accelerator || previous_modified != entry.modified;
            if changed {
                changes.push(KeymapChange {
                    action: entry.action.clone(),
                    label: entry.label.clone(),
                    previous,
                    current: entry.accelerator.clone(),
                    previous_modified,
                    modified: entry.modified,
                    changed,
                });
            }
        }
        changes
    }

    /// Clone + edit helpers for reversible previews in the preferences UI.
    pub fn preview_rebind(&self, action: &str, accel: &str) -> Result<Self, KeymapError> {
        let mut preview = self.clone();
        preview.rebind(action, accel)?;
        Ok(preview)
    }

    pub fn preview_clear(&self, action: &str) -> Result<Self, KeymapError> {
        let mut preview = self.clone();
        preview.clear(action)?;
        Ok(preview)
    }

    pub fn preview_reset(&self, action: &str) -> Result<Self, KeymapError> {
        let mut preview = self.clone();
        preview.reset(action)?;
        Ok(preview)
    }

    /// Map written back to a settings store: only customised actions plus any
    /// preserved compatible entries from newer versions.
    pub fn stored_overrides(&self) -> BTreeMap<String, String> {
        let mut stored = self.unknown_stored.clone();
        for entry in &self.actions {
            if !entry.modified {
                continue;
            }
            if entry.cleared {
                stored.insert(entry.action.clone(), String::new());
            } else if let Some(accel) = &entry.accelerator {
                stored.insert(entry.action.clone(), accel.clone());
            }
        }
        stored
    }

    /// Compatible unknown shortcut entries preserved for round-tripping.
    pub fn preserved_entries(&self) -> &BTreeMap<String, String> {
        &self.unknown_stored
    }

    /// Load customisations from `store`, resetting first so a failed or partial
    /// profile never loses the built-in shortcuts. Invalid, conflicting,
    /// desktop-reserved or unknown entries are skipped with notices while the
    /// remaining valid overrides still apply.
    pub fn load_from(&mut self, store: &dyn KeymapStore) -> Result<(), KeymapError> {
        for entry in &mut self.actions {
            entry.accelerator = entry.default_accelerator.clone();
            entry.modified = false;
            entry.cleared = false;
        }
        self.unknown_stored.clear();
        self.notices.clear();

        let stored = match store.load_shortcuts() {
            Ok(stored) => stored,
            Err(error) => {
                let error = KeymapError::from(error);
                self.notices.push(KeymapNotice {
                    action: String::new(),
                    message: error.to_string(),
                });
                return Err(error);
            }
        };

        for entry in &mut self.actions {
            let Some(value) = stored.get(&entry.action) else {
                continue;
            };
            if value.is_empty() {
                entry.accelerator = None;
                entry.modified = entry.default_accelerator.is_some();
                entry.cleared = entry.modified;
                continue;
            }
            match Self::validate_accelerator(value) {
                Ok(accel) => {
                    entry.modified = entry.default_accelerator.as_ref() != Some(&accel);
                    entry.accelerator = Some(accel);
                }
                Err(error) => self.notices.push(KeymapNotice {
                    action: entry.action.clone(),
                    message: format!("saved shortcut ignored: {error}"),
                }),
            }
        }

        // Resolve conflicts in the final layout. Built-in bindings take
        // precedence, then registry order breaks ties between custom claims.
        // Restoring a rejected shortcut can expose another conflict.
        while let Some((index, error)) = self.loaded_conflict() {
            let entry = &mut self.actions[index];
            entry.accelerator.clone_from(&entry.default_accelerator);
            entry.modified = false;
            self.notices.push(KeymapNotice {
                action: entry.action.clone(),
                message: format!("saved shortcut ignored: {error}"),
            });
        }

        for (action, value) in stored {
            if !self.contains(&action) {
                self.unknown_stored.insert(action, value);
            }
        }
        Ok(())
    }

    fn loaded_conflict(&self) -> Option<(usize, KeymapError)> {
        self.actions.iter().enumerate().find_map(|(index, entry)| {
            let accel = entry.accelerator.as_ref().filter(|_| entry.modified)?;
            let owner = self
                .actions
                .iter()
                .enumerate()
                .find(|(other, candidate)| {
                    *other != index
                        && candidate.accelerator.as_ref() == Some(accel)
                        && (!candidate.modified || *other < index)
                })?
                .1;
            Some((
                index,
                KeymapError::Conflict {
                    accelerator: accel.clone(),
                    owner_action: owner.action.clone(),
                    owner_label: owner.label.clone(),
                },
            ))
        })
    }

    pub fn save_to(&self, store: &dyn KeymapStore) -> Result<(), KeymapError> {
        store
            .save_shortcuts(&self.stored_overrides())
            .map_err(KeymapError::from)
    }
}

/// Classify desktop-reserved combinations. The accelerator must already be
/// normalised (`<Control><Alt>t`); callers may pass raw text because this
/// function normalises first.
pub fn desktop_reservation(accel: &str) -> Option<DesktopReservation> {
    let normalized = parse_accelerator(accel)?;
    let key = normalized_key(&normalized);
    let control = normalized.contains("<Control>");
    let alt = normalized.contains("<Alt>");
    let shift = normalized.contains("<Shift>");
    let sup = normalized.contains("<Super>");

    if sup {
        return Some(DesktopReservation::SuperKey);
    }
    if alt && key == "f4" {
        return Some(DesktopReservation::AltF4);
    }
    if alt && !control && key == "tab" {
        return Some(DesktopReservation::AltTab);
    }
    if alt && !control && !shift && key == "f2" {
        return Some(DesktopReservation::AltF2);
    }
    if control && alt && key == "delete" {
        return Some(DesktopReservation::CtrlAltDelete);
    }
    if control && alt && !shift && key == "t" {
        return Some(DesktopReservation::Terminal);
    }
    if control && alt && !shift && key == "l" {
        return Some(DesktopReservation::LockScreen);
    }
    if control && alt && !shift && key == "d" {
        return Some(DesktopReservation::ShowDesktop);
    }
    if control && alt && !shift && matches!(key, "left" | "right" | "page_up" | "page_down") {
        return Some(DesktopReservation::WorkspaceSwitch);
    }
    if control && alt && function_key_number(key).is_some_and(|n| (1..=12).contains(&n)) {
        return Some(DesktopReservation::TtySwitch);
    }
    if key == "print" {
        return Some(DesktopReservation::PrintScreen);
    }
    None
}

fn normalized_key(normalized: &str) -> &str {
    normalized
        .rfind('>')
        .map_or(normalized, |index| &normalized[index + 1..])
}

fn function_key_number(key: &str) -> Option<u32> {
    let digits = key.strip_prefix('f')?;
    if digits.starts_with('0') || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

// Display labels that differ from GDK's key names. Share the spellings with
// the shortcut parser so a displayed binding can be entered again.
const HUMAN_KEY_NAMES: &[(&str, &str)] = &[
    ("[", "bracketleft"),
    ("]", "bracketright"),
    ("/", "slash"),
    ("\\", "backslash"),
    (".", "period"),
    (",", "comma"),
    ("-", "minus"),
    ("+", "plus"),
    ("=", "equal"),
    (";", "semicolon"),
    ("'", "apostrophe"),
    ("`", "grave"),
    ("Space", "space"),
    ("Page Up", "page_up"),
    ("Page Down", "page_down"),
    ("KP Page Up", "kp_page_up"),
    ("KP Page Down", "kp_page_down"),
];

/// Parse either GTK accelerator syntax (`<Control><Shift>s`) or the
/// human-readable form shown in menus (`Ctrl+Shift+S`). Returns the canonical
/// GTK spelling, or `None` when invalid.
pub fn parse_accelerator(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('<') {
        let normalized = normalize_accel(trimmed)?;
        let key = normalized_key(&normalized);
        return valid_key_name(key).then_some(normalized);
    }

    // Human-readable form: Ctrl+Alt+F, Shift+F3, F3, Return, ...
    let mut tokens: Vec<&str> = trimmed.split('+').collect();
    // "Ctrl++" splits into ["Ctrl", "", ""]; treat the final two as the plus
    // key so plus itself can still be bound.
    let mut key = if tokens.len() >= 2 && tokens[tokens.len() - 1].is_empty() {
        tokens.pop();
        let last = tokens.pop().unwrap_or("");
        if last.is_empty() {
            "+"
        } else {
            tokens.push(last);
            ""
        }
    } else {
        tokens.pop().unwrap_or("")
    };
    // A trailing '+' in "Ctrl+Shift+" is not a key, and "Ctrl++" is handled
    // above. If the final token is empty after trimming, reject below.
    if key.is_empty() && !tokens.is_empty() {
        return None;
    }
    if key.is_empty() {
        key = tokens.pop().unwrap_or("");
    }
    if key.is_empty() {
        return None;
    }
    let canonical_key = key.to_ascii_lowercase();
    let mapped_key = HUMAN_KEY_NAMES
        .iter()
        .find(|(label, _)| label.eq_ignore_ascii_case(key))
        .map_or(canonical_key.as_str(), |&(_, name)| name);
    if !valid_key_name(mapped_key) {
        return None;
    }

    let (mut control, mut shift, mut alt, mut sup) = (false, false, false, false);
    for token in tokens {
        match token.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "ctl" | "primary" => control = true,
            "shift" | "shft" => shift = true,
            "alt" | "option" | "mod1" => alt = true,
            "super" | "meta" | "win" => sup = true,
            "" => {}
            _ => return None,
        }
    }
    let mut raw = String::new();
    if control {
        raw.push_str("<Control>");
    }
    if shift {
        raw.push_str("<Shift>");
    }
    if alt {
        raw.push_str("<Alt>");
    }
    if sup {
        raw.push_str("<Super>");
    }
    raw.push_str(mapped_key);
    normalize_accel(&raw)
}

fn valid_key_name(key: &str) -> bool {
    gdk_key_name(key).is_some()
}

pub(crate) fn gtk_accelerator(accel: &str) -> Option<String> {
    let normalized = normalize_accel(accel)?;
    let split = normalized.rfind('>').map_or(0, |index| index + 1);
    let (modifiers, key) = normalized.split_at(split);
    Some(format!("{modifiers}{}", gdk_key_name(key)?))
}

/// Human-readable key label for tooltips, the Shortcuts panel and status messages.
pub(crate) fn human_key_name(key: &str) -> Option<std::borrow::Cow<'_, str>> {
    use std::borrow::Cow;

    HUMAN_KEY_NAMES
        .iter()
        .find(|(_, name)| *name == key)
        .map(|&(label, _)| Cow::Borrowed(label))
        .or_else(|| gdk_key_name(key))
}

/// Spelling for GDK's case-sensitive key parser. Use the same names to
/// validate persisted and newly entered shortcuts.
pub(crate) fn gdk_key_name(key: &str) -> Option<std::borrow::Cow<'_, str>> {
    use std::borrow::Cow;

    const NAMED_KEYS: &[&str] = &[
        "Return",
        "Tab",
        "space",
        "Up",
        "Down",
        "Left",
        "Right",
        "Home",
        "End",
        "Page_Up",
        "Page_Down",
        "Delete",
        "BackSpace",
        "Escape",
        "Insert",
        "Print",
        "Menu",
        "bracketleft",
        "bracketright",
        "slash",
        "backslash",
        "period",
        "comma",
        "minus",
        "plus",
        "equal",
        "semicolon",
        "apostrophe",
        "grave",
        "KP_Enter",
        "KP_Delete",
        "KP_Home",
        "KP_End",
        "KP_Page_Up",
        "KP_Page_Down",
        "KP_Up",
        "KP_Down",
        "KP_Left",
        "KP_Right",
        "Pause",
        "Scroll_Lock",
        "Caps_Lock",
        "Num_Lock",
    ];

    if let Some(ch) = key.chars().next() {
        if key.len() == ch.len_utf8() && !ch.is_control() {
            return Some(Cow::Borrowed(key));
        }
    }
    if key == "enter" {
        return Some(Cow::Borrowed("Return"));
    }
    if let Some(number) = function_key_number(key).filter(|n| (1..=35).contains(n)) {
        return Some(Cow::Owned(format!("F{number}")));
    }
    NAMED_KEYS
        .iter()
        .copied()
        .find(|name| name.eq_ignore_ascii_case(key))
        .map(Cow::Borrowed)
}
