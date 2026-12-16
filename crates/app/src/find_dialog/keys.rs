//! Toolkit-independent keyboard bindings for the Find and Replace dialog.
//!
//! | Keys                        | Command                                  |
//! |-----------------------------|------------------------------------------|
//! | Enter / F3                  | Find Next (Replace in the replace field) |
//! | Shift+Enter / Shift+F3      | Find Previous                            |
//! | Alt+Enter                   | Find All                                 |
//! | Ctrl+Alt+Enter              | Replace All                              |
//! | Ctrl+Enter (replace field)  | Replace All                              |
//! | Escape                      | Close                                    |
//! | Alt+C / Alt+W / Alt+R       | Toggle case / whole word / regex         |
//! | Alt+M                       | Toggle multiline                         |
//! | Alt+S                       | Cycle scope                              |
//! | Up / Down (text fields)     | Older / newer history entry              |
//! | Ctrl+Shift+Delete           | Clear history                            |

use super::model::FindAction;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Enter,
    Escape,
    Up,
    Down,
    F3,
    Delete,
    Char(char),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl Mods {
    pub const NONE: Mods = Mods {
        shift: false,
        ctrl: false,
        alt: false,
    };
    pub const SHIFT: Mods = Mods {
        shift: true,
        ctrl: false,
        alt: false,
    };
    pub const CTRL: Mods = Mods {
        shift: false,
        ctrl: true,
        alt: false,
    };
    pub const ALT: Mods = Mods {
        shift: false,
        ctrl: false,
        alt: true,
    };
    pub const CTRL_ALT: Mods = Mods {
        shift: false,
        ctrl: true,
        alt: true,
    };
    pub const CTRL_SHIFT: Mods = Mods {
        shift: true,
        ctrl: true,
        alt: false,
    };
}

/// Which part of the dialog has keyboard focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Query,
    Replacement,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCommand {
    Action(FindAction),
    Close,
    ToggleCase,
    ToggleWord,
    ToggleRegex,
    ToggleMultiline,
    CycleScope,
    HistoryOlder,
    HistoryNewer,
    ClearHistory,
}

/// Map a key chord in `field` to a dialog command. Unbound chords return
/// `None` so the toolkit keeps its default handling (typing, Tab, ...).
pub fn command_for(key: Key, mods: Mods, field: Field) -> Option<KeyCommand> {
    use KeyCommand::*;
    let Mods { shift, ctrl, alt } = mods;
    match key {
        Key::Escape if mods == Mods::NONE => Some(Close),
        Key::Enter | Key::F3 => match (shift, ctrl, alt) {
            (false, true, true) if key == Key::Enter => Some(Action(FindAction::ReplaceAll)),
            (false, true, false) if key == Key::Enter && field == Field::Replacement => {
                Some(Action(FindAction::ReplaceAll))
            }
            (false, false, true) if key == Key::Enter => Some(Action(FindAction::FindAll)),
            (true, false, false) => Some(Action(FindAction::FindPrevious)),
            (false, false, false) if key == Key::Enter && field == Field::Replacement => {
                Some(Action(FindAction::Replace))
            }
            (false, false, false) => Some(Action(FindAction::FindNext)),
            _ => None,
        },
        Key::Up if mods == Mods::NONE && field != Field::Other => Some(HistoryOlder),
        Key::Down if mods == Mods::NONE && field != Field::Other => Some(HistoryNewer),
        Key::Delete if mods == Mods::CTRL_SHIFT => Some(ClearHistory),
        Key::Char(c) if mods == Mods::ALT => match c.to_ascii_lowercase() {
            'c' => Some(ToggleCase),
            'w' => Some(ToggleWord),
            'r' => Some(ToggleRegex),
            'm' => Some(ToggleMultiline),
            's' => Some(CycleScope),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t040_key_bindings() {
        use KeyCommand::*;
        let q = Field::Query;
        let r = Field::Replacement;
        assert_eq!(
            command_for(Key::Enter, Mods::NONE, q),
            Some(Action(FindAction::FindNext))
        );
        assert_eq!(
            command_for(Key::F3, Mods::NONE, r),
            Some(Action(FindAction::FindNext))
        );
        assert_eq!(
            command_for(Key::Enter, Mods::SHIFT, q),
            Some(Action(FindAction::FindPrevious))
        );
        assert_eq!(
            command_for(Key::F3, Mods::SHIFT, q),
            Some(Action(FindAction::FindPrevious))
        );
        assert_eq!(
            command_for(Key::Enter, Mods::ALT, q),
            Some(Action(FindAction::FindAll))
        );
        assert_eq!(
            command_for(Key::Enter, Mods::NONE, r),
            Some(Action(FindAction::Replace))
        );
        assert_eq!(
            command_for(Key::Enter, Mods::CTRL, r),
            Some(Action(FindAction::ReplaceAll))
        );
        assert_eq!(command_for(Key::Enter, Mods::CTRL, q), None);
        assert_eq!(
            command_for(Key::Enter, Mods::CTRL_ALT, q),
            Some(Action(FindAction::ReplaceAll))
        );
        assert_eq!(
            command_for(Key::Escape, Mods::NONE, Field::Other),
            Some(Close)
        );
        assert_eq!(command_for(Key::Char('c'), Mods::ALT, q), Some(ToggleCase));
        assert_eq!(command_for(Key::Char('W'), Mods::ALT, q), Some(ToggleWord));
        assert_eq!(command_for(Key::Char('r'), Mods::ALT, r), Some(ToggleRegex));
        assert_eq!(
            command_for(Key::Char('m'), Mods::ALT, r),
            Some(ToggleMultiline)
        );
        assert_eq!(command_for(Key::Char('s'), Mods::ALT, r), Some(CycleScope));
        assert_eq!(command_for(Key::Char('c'), Mods::NONE, q), None);
        assert_eq!(command_for(Key::Up, Mods::NONE, q), Some(HistoryOlder));
        assert_eq!(command_for(Key::Down, Mods::NONE, r), Some(HistoryNewer));
        assert_eq!(command_for(Key::Up, Mods::NONE, Field::Other), None);
        assert_eq!(
            command_for(Key::Delete, Mods::CTRL_SHIFT, q),
            Some(ClearHistory)
        );
        assert_eq!(command_for(Key::Delete, Mods::NONE, q), None);
    }
}
