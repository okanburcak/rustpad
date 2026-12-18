//! Each tab keeps one Document alongside its GtkSourceBuffer, even while inactive.
//! The buffer alone owns text and undo data. Switching tabs attaches the view
//! to that tab's buffer. Storage retains encoding, BOM and line-ending metadata.
//!
//! Capture a revision with the input to a tool. On the UI thread, check it
//! before touching the buffer, then group a replacement into one user action.
//! Record one transition per actual undo unit (including grouped typing), never
//! per low-level change signal. Mirror successful native undo/redo with the
//! corresponding transition instead of recording a new edit. The index below
//! stores only state numbers, never text, deltas or executable undo commands.
//! Validation, failed actions and no-ops require no transition.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DocumentId(u64);

impl DocumentId {
    fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        // Explicit compare-exchange loop: `fetch_update` is deprecated on new
        // toolchains and its replacement is missing on older ones.
        let mut current = NEXT.load(Ordering::Relaxed);
        loop {
            let next = current.checked_add(1).expect("document IDs exhausted");
            match NEXT.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(previous) => return Self(previous),
                Err(actual) => current = actual,
            }
        }
    }

    /// Use the identity of a document allocated by another editor component.
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

/// A snapshot token scoped to one tab. Undo and redo also advance it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Revision {
    pub document: DocumentId,
    pub number: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentError {
    StaleRevision,
    InvalidSelection,
    NoUndo,
    NoRedo,
}

/// Half-open UTF-8 byte offsets, valid for the text used to construct them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    start: usize,
    end: usize,
}

impl Selection {
    pub fn from_bytes(text: &str, range: Range<usize>) -> Result<Self, DocumentError> {
        text.get(range.clone())
            .ok_or(DocumentError::InvalidSelection)?;
        Ok(Self {
            start: range.start,
            end: range.end,
        })
    }

    /// GTK offsets count Unicode scalars. Accept either direction of selection.
    pub fn from_chars(text: &str, anchor: i32, cursor: i32) -> Result<Self, DocumentError> {
        let offset = |n: i32| {
            let index = usize::try_from(n).map_err(|_| DocumentError::InvalidSelection)?;
            text.char_indices()
                .map(|(byte, _)| byte)
                .chain(std::iter::once(text.len()))
                .nth(index)
                .ok_or(DocumentError::InvalidSelection)
        };
        let a = offset(anchor)?;
        let b = offset(cursor)?;
        Ok(Self {
            start: a.min(b),
            end: a.max(b),
        })
    }

    pub fn range(self) -> Range<usize> {
        self.start..self.end
    }

    pub fn to_chars(self, text: &str) -> Result<Range<i32>, DocumentError> {
        let selected = text
            .get(self.range())
            .ok_or(DocumentError::InvalidSelection)?;
        let start = text[..self.start].chars().count();
        let end = i32::try_from(start + selected.chars().count())
            .map_err(|_| DocumentError::InvalidSelection)?;
        Ok(start as i32..end)
    }

    /// A collapsed selection targets the whole document for formatting.
    pub fn target(self, text: &str) -> Result<Range<usize>, DocumentError> {
        Self::from_bytes(text, self.range())?;
        Ok(if self.start == self.end {
            0..text.len()
        } else {
            self.range()
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Edit,
    Undo,
    Redo,
}

#[derive(Debug)]
pub struct Document {
    revision: Revision,
    path: Option<PathBuf>,
    states: Vec<u64>,
    current: usize,
    clean_state: u64,
}

impl Document {
    /// An empty untitled tab starts clean but has no save destination.
    pub fn untitled() -> Self {
        Self {
            revision: Revision {
                document: DocumentId::fresh(),
                number: 0,
            },
            path: None,
            states: vec![0],
            current: 0,
            clean_state: 0,
        }
    }

    pub fn opened(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
            ..Self::untitled()
        }
    }

    pub fn id(&self) -> DocumentId {
        self.revision.document
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }

    pub fn is_modified(&self) -> bool {
        self.states[self.current] != self.clean_state
    }

    pub fn check_revision(&self, expected: Revision) -> Result<(), DocumentError> {
        if self.revision != expected {
            return Err(DocumentError::StaleRevision);
        }
        Ok(())
    }

    /// Commit metadata only after the write succeeds. Save As keeps the tab ID.
    pub fn mark_saved(
        &mut self,
        expected: Revision,
        path: impl Into<PathBuf>,
    ) -> Result<(), DocumentError> {
        self.check_revision(expected)?;
        self.path = Some(path.into());
        self.clean_state = self.states[self.current];
        Ok(())
    }

    pub fn record(
        &mut self,
        expected: Revision,
        change: Change,
    ) -> Result<Revision, DocumentError> {
        self.check_revision(expected)?;
        let next = self
            .revision
            .number
            .checked_add(1)
            .expect("revision exhausted");
        match change {
            Change::Edit => {
                self.states.truncate(self.current + 1);
                self.states.push(next);
                self.current += 1;
            }
            Change::Undo if self.current == 0 => return Err(DocumentError::NoUndo),
            Change::Undo => self.current -= 1,
            Change::Redo if self.current + 1 == self.states.len() => {
                return Err(DocumentError::NoRedo)
            }
            Change::Redo => self.current += 1,
        }
        self.revision.number = next;
        Ok(self.revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Change::*;
    use DocumentError::*;

    #[test]
    fn t003_same_basename_and_untitled_tabs_have_independent_identity() {
        let a = Document::opened("a/data.json");
        let b = Document::opened("b/data.json");
        assert_ne!(a.id(), b.id());
        assert_ne!(a.path(), b.path());
        let mut tab = Document::untitled();
        let other = Document::untitled();
        assert_ne!(tab.id(), other.id());
        assert_eq!(tab.path(), None);
        let id = tab.id();
        tab.record(tab.revision(), Edit).unwrap();
        assert!(tab.is_modified());
        assert!(!other.is_modified());
        tab.mark_saved(tab.revision(), "new.xml").unwrap();
        assert_eq!(tab.id(), id);
        assert_eq!(tab.path(), Some(Path::new("new.xml")));
        assert!(!tab.is_modified());
    }

    #[test]
    fn t003_selection_respects_utf8_boundaries_and_gtk_offsets() {
        let text = "aé🦀文";
        let s = Selection::from_chars(text, 3, 1).unwrap();
        assert_eq!(s.range(), 1..7);
        assert_eq!(&text[s.target(text).unwrap()], "é🦀");
        assert_eq!(s.to_chars(text), Ok(1..3));
        for (start, end) in [(2, 3), (1, 5), (7, 3), (0, 11)] {
            assert_eq!(
                Selection::from_bytes(text, start..end),
                Err(InvalidSelection)
            );
        }
        assert_eq!(Selection::from_chars(text, -1, 0), Err(InvalidSelection));
        assert_eq!(Selection::from_chars(text, 0, 5), Err(InvalidSelection));
        let caret = Selection::from_chars(text, 4, 4).unwrap();
        assert_eq!(caret.range(), 10..10);
        assert_eq!(caret.target(text), Ok(0..10));
    }

    #[test]
    fn t003_revision_rejects_stale_edit_and_save() {
        let mut d = Document::untitled();
        let initial = d.revision();
        assert_eq!(
            d.record(Document::untitled().revision(), Edit),
            Err(StaleRevision)
        );
        let edited = d.record(initial, Edit).unwrap();
        assert_eq!(d.record(initial, Edit), Err(StaleRevision));
        assert_eq!(d.mark_saved(initial, "old"), Err(StaleRevision));
        assert_eq!(d.path(), None);
        assert!(d.is_modified());
        d.record(edited, Undo).unwrap();
        assert!(!d.is_modified());
        assert_eq!(d.check_revision(initial), Err(StaleRevision));
        assert_eq!(d.record(d.revision(), Undo), Err(NoUndo));
    }

    #[test]
    fn t003_save_undo_redo_and_branch() {
        let mut d = Document::opened("data");
        let saved = d.record(d.revision(), Edit).unwrap();
        d.mark_saved(saved, "data").unwrap();
        let later = d.record(saved, Edit).unwrap();
        assert!(d.is_modified());
        let back = d.record(later, Undo).unwrap();
        assert!(!d.is_modified());
        let forward = d.record(back, Redo).unwrap();
        assert!(d.is_modified());
        d.record(forward, Undo).unwrap();
        d.record(d.revision(), Undo).unwrap();
        assert!(d.is_modified());
        let branch = d.record(d.revision(), Edit).unwrap();
        assert!(d.is_modified());
        assert_eq!(d.record(branch, Redo), Err(NoRedo));
        assert_eq!(d.revision(), branch);
    }
}
pub mod cache;
pub mod readonly;
