//! Bounded, most-recent-first history for Find queries and replacements.
//!
//! Rules:
//! * empty entries are never stored;
//! * entries longer than [`MAX_ENTRY_BYTES`] are not stored (a truncated
//!   pattern would be a different search);
//! * re-using an entry moves it to the front instead of duplicating it;
//! * at most `limit` entries are kept (the oldest are dropped);
//! * Up/Down navigation remembers the text that was being typed (the draft)
//!   and restores it when the user walks back past the newest entry.

use std::collections::VecDeque;

/// Default number of remembered queries and replacements.
pub const DEFAULT_HISTORY_LIMIT: usize = 20;
/// Largest single entry that is remembered.
pub const MAX_ENTRY_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct History {
    entries: VecDeque<String>,
    limit: usize,
    /// Index into `entries` of the entry currently shown while navigating.
    cursor: Option<usize>,
    /// Text that was in the field before navigation started.
    draft: Option<String>,
}

impl Default for History {
    fn default() -> Self {
        Self::new(DEFAULT_HISTORY_LIMIT)
    }
}

impl History {
    /// A history keeping at most `limit` entries (at least one).
    pub fn new(limit: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            limit: limit.max(1),
            cursor: None,
            draft: None,
        }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Entries, most recent first.
    pub fn entries(&self) -> Vec<String> {
        self.entries.iter().cloned().collect()
    }

    /// Remember `entry` as the most recent one. Returns whether it was stored.
    pub fn record(&mut self, entry: &str) -> bool {
        self.reset_navigation();
        if entry.is_empty() || entry.len() > MAX_ENTRY_BYTES {
            return false;
        }
        self.entries.retain(|existing| existing != entry);
        self.entries.push_front(entry.to_owned());
        self.entries.truncate(self.limit);
        true
    }

    /// Forget every entry.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.reset_navigation();
    }

    /// Stop navigating; the next Up starts from the newest entry again.
    pub fn reset_navigation(&mut self) {
        self.cursor = None;
        self.draft = None;
    }

    pub fn is_navigating(&self) -> bool {
        self.cursor.is_some()
    }

    /// Step to an older entry (Up key). `current` is the field text, kept as
    /// the draft when navigation starts. Returns the text to show, or `None`
    /// when there is nothing older.
    pub fn older(&mut self, current: &str) -> Option<String> {
        let next = match self.cursor {
            None => 0,
            Some(index) => index + 1,
        };
        if next >= self.entries.len() {
            return None;
        }
        if self.cursor.is_none() {
            self.draft = Some(current.to_owned());
        }
        self.cursor = Some(next);
        Some(self.entries[next].clone())
    }

    /// Step to a newer entry (Down key). Walking past the newest entry
    /// restores the draft. Returns `None` when not navigating.
    pub fn newer(&mut self) -> Option<String> {
        match self.cursor? {
            0 => {
                let draft = self.draft.take().unwrap_or_default();
                self.cursor = None;
                Some(draft)
            }
            index => {
                self.cursor = Some(index - 1);
                Some(self.entries[index - 1].clone())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t040_history_is_bounded_deduplicated_and_most_recent_first() {
        let mut history = History::new(3);
        for entry in ["a", "b", "c", "b", "d"] {
            history.record(entry);
        }
        assert_eq!(history.entries(), vec!["d", "b", "c"]);
        assert_eq!(history.len(), 3);
        assert!(!history.record(""));
        assert!(!history.record(&"x".repeat(MAX_ENTRY_BYTES + 1)));
        assert!(history.record(&"x".repeat(MAX_ENTRY_BYTES)));
        assert_eq!(history.len(), 3);
        assert_eq!(History::new(0).limit(), 1);
    }

    #[test]
    fn t040_history_navigation_restores_draft() {
        let mut history = History::new(5);
        history.record("old");
        history.record("new");
        assert_eq!(history.newer(), None);
        assert_eq!(history.older("typing").as_deref(), Some("new"));
        assert_eq!(history.older("ignored").as_deref(), Some("old"));
        assert_eq!(history.older("ignored"), None);
        assert_eq!(history.newer().as_deref(), Some("new"));
        assert_eq!(history.newer().as_deref(), Some("typing"));
        assert!(!history.is_navigating());
        assert_eq!(history.newer(), None);
    }

    #[test]
    fn t040_history_clear_forgets_everything() {
        let mut history = History::default();
        history.record("one");
        history.older("");
        history.clear();
        assert!(history.is_empty());
        assert!(!history.is_navigating());
        assert_eq!(history.older("x"), None);
    }
}
