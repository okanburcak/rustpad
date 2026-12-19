//! Toolbar visibility/order model for the preferences editor (T098).
//!
//! The model is GTK-free so visibility, ordering, reset and fallback behavior
//! can be tested without a display.  Applying it to a live shell rebuilds the
//! compact toolbar widget only; menus, shortcuts and the command registry stay
//! untouched, so core commands remain reachable even when the toolbar is
//! hidden or rearranged.

use std::collections::HashSet;

use rustpad_settings::config::{Settings, DEFAULT_TOOLBAR_ACTIONS};

use crate::shell::CommandRegistry;

/// One row in the toolbar editor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolbarEntry {
    /// Command action name without `win.`.
    pub action: String,
    /// Human-readable label.
    pub label: String,
    /// Symbolic icon name when this is a known toolbar command.
    pub icon: Option<String>,
    /// Whether the button is currently shown.
    pub visible: bool,
    /// False for compatible future action names preserved from a newer
    /// profile; they stay in settings but are not rendered by this release.
    pub known: bool,
}

/// Ordered toolbar customization for one profile draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolbarModel {
    pub show_toolbar: bool,
    entries: Vec<ToolbarEntry>,
}

/// Alias for callers naming this component the toolbar editor.
pub type ToolbarEditor = ToolbarModel;

impl ToolbarModel {
    /// Build the editor model from the saved toolbar list.  Visible entries
    /// keep the saved order; hidden known commands follow in registry order so
    /// the user can enable them again.  Unknown compatible action names are
    /// preserved at the end of the list.
    pub fn from_settings(settings: &Settings, registry: &CommandRegistry) -> Self {
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        for action in &settings.appearance.toolbar_actions {
            let action = action.trim();
            if action.is_empty() || !seen.insert(action.to_owned()) {
                continue;
            }
            if let Some(spec) = registry
                .spec(action)
                .filter(|spec| spec.toolbar_icon.is_some())
            {
                entries.push(ToolbarEntry {
                    action: spec.action.to_owned(),
                    label: spec.label.replace('_', ""),
                    icon: spec.toolbar_icon.map(str::to_owned),
                    visible: true,
                    known: true,
                });
            } else {
                entries.push(ToolbarEntry {
                    action: action.to_owned(),
                    label: action.to_owned(),
                    icon: None,
                    visible: true,
                    known: false,
                });
            }
        }
        for spec in registry.toolbar() {
            if seen.insert(spec.action.to_owned()) {
                entries.push(ToolbarEntry {
                    action: spec.action.to_owned(),
                    label: spec.label.replace('_', ""),
                    icon: spec.toolbar_icon.map(str::to_owned),
                    visible: false,
                    known: true,
                });
            }
        }
        Self {
            show_toolbar: settings.appearance.show_toolbar,
            entries,
        }
    }

    /// All rows in current order.
    pub fn entries(&self) -> &[ToolbarEntry] {
        &self.entries
    }

    /// Visible action names in toolbar order (written back to settings).
    pub fn visible_actions(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|entry| entry.visible)
            .map(|entry| entry.action.clone())
            .collect()
    }

    /// Visible known actions in toolbar order (used to render buttons).
    pub fn renderable_actions(&self) -> Vec<&ToolbarEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.visible && entry.known && entry.icon.is_some())
            .collect()
    }

    pub fn entry(&self, action: &str) -> Option<&ToolbarEntry> {
        self.entries.iter().find(|entry| entry.action == action)
    }

    /// Enable/disable one toolbar button. Returns true when the model changed.
    /// Compatible future actions are preserved but cannot be toggled by this
    /// release's toolbar editor.
    pub fn set_visible(&mut self, action: &str, visible: bool) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.action == action) else {
            return false;
        };
        if !entry.known || entry.visible == visible {
            return false;
        }
        entry.visible = visible;
        true
    }

    fn index_of(&self, action: &str) -> Option<usize> {
        self.entries.iter().position(|entry| entry.action == action)
    }

    /// Move one action earlier in the toolbar order.
    pub fn move_up(&mut self, action: &str) -> bool {
        self.move_by(action, -1)
    }

    /// Move one action later in the toolbar order.
    pub fn move_down(&mut self, action: &str) -> bool {
        self.move_by(action, 1)
    }

    fn move_by(&mut self, action: &str, delta: isize) -> bool {
        let Some(index) = self.index_of(action) else {
            return false;
        };
        if !self.entries[index].known || delta == 0 {
            return false;
        }
        let len = self.entries.len() as isize;
        let step = delta.signum();
        let mut target = index as isize + step;
        // The editor hides preserved future actions, so step over them when
        // moving visible rows and leave their serialized positions untouched.
        while target >= 0 && target < len && !self.entries[target as usize].known {
            target += step;
        }
        if target < 0 || target >= len || target == index as isize {
            return false;
        }
        self.entries.swap(index, target as usize);
        true
    }

    /// Move an action to an explicit index in the full list.
    pub fn move_to(&mut self, action: &str, target: usize) -> bool {
        let Some(index) = self.index_of(action) else {
            return false;
        };
        if !self.entries[index].known {
            return false;
        }
        let target = target.min(self.entries.len().saturating_sub(1));
        if index == target {
            return false;
        }
        let entry = self.entries.remove(index);
        self.entries.insert(target, entry);
        true
    }

    /// Restore the built-in toolbar visibility, order and companion buttons.
    /// Compatible future actions stay preserved and visible to serialization
    /// even though this release never renders or toggles them.
    pub fn reset(&mut self) {
        let default: Vec<&str> = DEFAULT_TOOLBAR_ACTIONS.to_vec();
        let is_default = |action: &str| default.contains(&action);
        self.entries.sort_by_key(|entry| {
            default
                .iter()
                .position(|candidate| *candidate == entry.action.as_str())
                .unwrap_or(default.len())
        });
        for entry in &mut self.entries {
            entry.visible = !entry.known || is_default(&entry.action);
        }
        self.show_toolbar = true;
    }

    /// Write the model back into a draft settings value.
    pub fn apply_to_settings(&self, settings: &mut Settings) {
        settings.appearance.show_toolbar = self.show_toolbar;
        settings.appearance.toolbar_actions = self.visible_actions();
    }
}

/// Copy the current toolbar draft into `settings`.
pub fn apply_toolbar_model(settings: &mut Settings, model: &ToolbarModel) {
    model.apply_to_settings(settings);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_toolbar_actions_are_preserved_but_not_editable() {
        let registry = CommandRegistry::with_builtin();
        let mut settings = Settings::default();
        settings.appearance.toolbar_actions = vec![
            "save".to_owned(),
            "future-action".to_owned(),
            "open".to_owned(),
        ];
        let mut model = ToolbarModel::from_settings(&settings, &registry);
        assert!(model
            .visible_actions()
            .contains(&"future-action".to_owned()));
        assert!(model
            .renderable_actions()
            .iter()
            .all(|entry| entry.action.as_str() != "future-action"));

        // Future actions cannot be toggled or moved by this release's editor.
        assert!(!model.set_visible("future-action", false));
        assert!(!model.move_up("future-action"));
        assert!(model
            .visible_actions()
            .contains(&"future-action".to_owned()));

        // Reset restores built-in known actions and keeps the future action.
        model.reset();
        let mut expected = Settings::default().appearance.toolbar_actions;
        expected.push("future-action".to_owned());
        assert_eq!(model.visible_actions(), expected);
        model.apply_to_settings(&mut settings);
        assert_eq!(settings.appearance.toolbar_actions, expected);
    }

    #[test]
    fn explicit_empty_known_toolbar_remains_empty_until_reset() {
        let registry = CommandRegistry::with_builtin();
        let mut settings = Settings::default();
        settings.appearance.toolbar_actions = vec!["future-action".to_owned()];
        let mut model = ToolbarModel::from_settings(&settings, &registry);
        assert_eq!(model.visible_actions(), vec!["future-action".to_owned()]);
        for entry in model.entries().iter().filter(|entry| entry.known) {
            assert!(!entry.visible);
        }
        model.reset();
        assert_eq!(
            model
                .visible_actions()
                .iter()
                .filter(|action| action.as_str() != "future-action")
                .cloned()
                .collect::<Vec<_>>(),
            Settings::default().appearance.toolbar_actions
        );
        assert!(model
            .visible_actions()
            .contains(&"future-action".to_owned()));
    }
}
