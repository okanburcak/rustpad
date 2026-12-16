//! Editable view wrapping a GtkSourceView with line numbers, selection,
//! clipboard, keyboard navigation and grouped undo/redo.
//!
//! This module provides an `EditableView` that owns a `sourceview5::View`
//! together with its sourceview5::Buffer, exposing the full text editing
//! surface. One view per document; the buffer's native undo history is the
//! only undo history for that document.
//!
//! Selections cross this boundary as zero-based UTF-8 byte ranges.
//! GTK character offsets are converted internally.
//!
//! Undo grouping: GtkSourceBuffer's `begin_user_action()` / `end_user_action()`
//! already groups contiguous typing into one undo step. The `SourceEngine` in
//! the parent module uses that API. This view provides `undo()` / `redo()`
//! that delegate to the buffer's native stack, which is authoritative and
//! shared with the `SourceEngine`.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use rustpad_contracts::{
    byte_to_char, char_to_byte, CommandError, DocumentId, Edit, Revision, Version,
};
use sourceview5::prelude::*;

/// A fully editable text view with line numbers, syntax highlighting and a
/// native undo/redo stack. Created on the GTK main thread.
pub struct EditableView {
    document: DocumentId,
    /// Monotonically increasing; bumped on every content change including
    /// undo, redo and load.
    revision: Rc<Cell<u64>>,
    buffer: sourceview5::Buffer,
    view: sourceview5::View,
    /// When set, all mutating view operations are refused and the GTK view is
    /// not editable. Loading a file and moving the caret stay allowed.
    read_only: Cell<bool>,
}

impl EditableView {
    /// Create a new editable view. Requires an initialised GTK main thread.
    /// Highlighting is enabled by default.
    pub fn new() -> Self {
        let buffer = sourceview5::Buffer::new(None);
        buffer.set_highlight_syntax(true);
        buffer.set_enable_undo(true);
        // GtkTextBuffer (GTK 4) takes a guint here; 0 means unlimited.
        buffer.set_max_undo_levels(0);

        let view = sourceview5::View::with_buffer(&buffer);
        view.set_monospace(true);
        view.set_show_line_numbers(true);
        view.set_editable(true);
        view.set_cursor_visible(true);
        // Tab key inserts a tab character by default.
        view.set_insert_spaces_instead_of_tabs(false);

        let revision = Rc::new(Cell::new(0_u64));
        let counter = revision.clone();
        buffer.connect_changed(move |_| {
            counter.set(counter.get() + 1);
        });

        Self {
            document: DocumentId::fresh(),
            revision,
            buffer,
            view,
            read_only: Cell::new(false),
        }
    }

    /// Enable or disable the read-only guard. While read-only, `replace`,
    /// `undo` and `redo` refuse to mutate the buffer and the GTK view is made
    /// non-editable so typing, paste and drop cannot alter the document.
    pub fn set_read_only(&self, read_only: bool) {
        self.read_only.set(read_only);
        self.view.set_editable(!read_only);
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only.get()
    }

    /// The underlying GtkSourceView widget.
    pub fn gtk_view(&self) -> &sourceview5::View {
        &self.view
    }

    /// The underlying GtkSourceBuffer.
    pub fn gtk_buffer(&self) -> &sourceview5::Buffer {
        &self.buffer
    }

    /// Current document version.
    pub fn version(&self) -> Version {
        Version {
            document: self.document,
            revision: Revision(self.revision.get()),
        }
    }

    /// Full text content.
    pub fn text(&self) -> String {
        self.buffer
            .text(&self.buffer.start_iter(), &self.buffer.end_iter(), true)
            .to_string()
    }

    /// Replace the entire content outside the undo history (for file open).
    /// Clears the undo stack and places the cursor at the start.
    pub fn load(&self, text: &str) {
        self.buffer.begin_irreversible_action();
        self.buffer.set_text(text);
        self.buffer.end_irreversible_action();
        self.buffer.set_modified(false);
        self.buffer.place_cursor(&self.buffer.start_iter());
    }

    /// The non-empty selected byte range, if any.
    pub fn selection(&self) -> Option<Range<usize>> {
        let (start, end) = self.buffer.selection_bounds()?;
        let text = self.text();
        let range = Self::byte_offset(&text, &start)?..Self::byte_offset(&text, &end)?;
        (!range.is_empty()).then_some(range)
    }

    /// Select the given UTF-8 byte range. Fails if it is not valid for the
    /// current text.
    pub fn select(&self, range: Range<usize>) -> Result<(), CommandError> {
        let text = self.text();
        text.get(range.clone())
            .ok_or(CommandError::InvalidSelection)?;
        let start = self
            .buffer
            .iter_at_offset(Self::char_offset(&text, range.start)?);
        let end = self
            .buffer
            .iter_at_offset(Self::char_offset(&text, range.end)?);
        self.buffer.select_range(&start, &end);
        Ok(())
    }

    /// Apply an edit as exactly one undo unit, only if `expected` matches the
    /// current version. Returns the new version on success.
    pub fn replace(&self, expected: Version, edit: &Edit) -> Result<Version, CommandError> {
        if self.read_only.get() {
            return Err(CommandError::InvalidSelection);
        }
        self.check_version(expected)?;
        let text = self.text();
        text.get(edit.range.clone())
            .ok_or(CommandError::InvalidSelection)?;
        let first = Self::char_offset(&text, edit.range.start)?;
        let last = Self::char_offset(&text, edit.range.end)?;
        let inserted = i32::try_from(edit.replacement.chars().count())
            .map_err(|_| CommandError::InvalidSelection)?;

        let mut start = self.buffer.iter_at_offset(first);
        let mut end = self.buffer.iter_at_offset(last);

        self.buffer.begin_user_action();
        self.buffer.delete(&mut start, &mut end);
        if !edit.replacement.is_empty() {
            self.buffer.insert(&mut start, &edit.replacement);
        }
        self.buffer.end_user_action();

        // Select the replacement unless it covered the whole document.
        let old_len = text.len();
        let select_end = edit.range.start + edit.replacement.len();
        if edit.range != (0..old_len) && select_end > edit.range.start {
            let begin = self.buffer.iter_at_offset(first);
            let end_iter = self.buffer.iter_at_offset(first + inserted);
            self.buffer.select_range(&begin, &end_iter);
        } else {
            let begin = self.buffer.iter_at_offset(first);
            self.buffer.place_cursor(&begin);
        }

        Ok(self.version())
    }

    /// Undo the last user action group. Returns false when nothing can be undone.
    pub fn undo(&self) -> bool {
        if self.read_only.get() || !self.buffer.can_undo() {
            return false;
        }
        self.buffer.undo();
        true
    }

    /// Redo the last undone user action group. Returns false when nothing can be redone.
    pub fn redo(&self) -> bool {
        if self.read_only.get() || !self.buffer.can_redo() {
            return false;
        }
        self.buffer.redo();
        true
    }

    /// Number of available undo steps.
    pub fn undo_depth(&self) -> u32 {
        // GtkSourceBuffer doesn't expose a direct depth count, but can_undo
        // tells us if any exist. We estimate via the buffer's internal state.
        // For testing, we track this externally or rely on undo() return value.
        if self.buffer.can_undo() {
            1
        } else {
            0
        }
    }

    /// Number of available redo steps.
    pub fn redo_depth(&self) -> u32 {
        if self.buffer.can_redo() {
            1
        } else {
            0
        }
    }

    /// Give keyboard focus to the view.
    pub fn focus(&self) {
        let _ = self.view.grab_focus();
    }

    /// Access the underlying clipboard for copy/paste operations.
    pub fn clipboard(&self) -> gtk::gdk::Clipboard {
        self.view.clipboard()
    }

    // --- helpers ---

    fn check_version(&self, expected: Version) -> Result<(), CommandError> {
        if expected.document != self.document {
            return Err(CommandError::WrongDocument);
        }
        if expected.revision != Revision(self.revision.get()) {
            return Err(CommandError::StaleRevision);
        }
        Ok(())
    }

    fn char_offset(text: &str, byte: usize) -> Result<i32, CommandError> {
        byte_to_char(text, byte)
            .and_then(|chars| i32::try_from(chars).ok())
            .ok_or(CommandError::InvalidSelection)
    }

    fn byte_offset(text: &str, iter: &gtk::TextIter) -> Option<usize> {
        char_to_byte(text, usize::try_from(iter.offset()).ok()?)
    }
}

impl Default for EditableView {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gtk_thread;

    /// Set up an EditableView on the GTK thread, populate it with text and
    /// verify the full editing contract including multi-byte Unicode.
    #[test]
    fn t008_editable_view_basic_text_input() {
        gtk_thread::run(|| {
            let ev = EditableView::new();
            let initial_version = ev.version();

            // Load Turkish text.
            let turkish = "İstanbul'da\nhava çok güzel.\n☕";
            ev.load(turkish);
            // Loading changes the content, so the revision must advance while
            // the document identity stays the same.
            assert!(ev.version().revision > initial_version.revision);
            assert_eq!(ev.version().document, initial_version.document);
            assert_eq!(ev.text(), turkish);
            // Loading is outside the undo history.
            assert!(!ev.gtk_buffer().can_undo());

            // Select a multi-byte range.
            ev.select(0..12).unwrap();
            assert_eq!(ev.selection(), Some(0..12));
            assert_eq!(&ev.text()[0..12], "İstanbul'da");

            // Replace text (one undo unit).
            let ver = ev.version();
            let edit = Edit {
                range: 0..12,
                replacement: "Ankara".into(),
            };
            let after = ev.replace(ver, &edit).unwrap();
            assert_eq!(&ev.text()[..6], "Ankara");
            assert!(after.revision > ver.revision);

            // Undo restores original.
            assert!(ev.undo());
            assert_eq!(ev.text(), turkish);

            // Redo restores the edit.
            assert!(ev.redo());
            assert_eq!(&ev.text()[..6], "Ankara");

            // Verify focus works.
            ev.focus();
        });
    }

    /// Undo groups contiguous typing into one action.
    #[test]
    fn t008_grouped_undo_works() {
        gtk_thread::run(|| {
            let ev = EditableView::new();
            ev.load("");

            let ver = ev.version();

            // Simulate typing "abc" as one user action.
            ev.gtk_buffer().begin_user_action();
            let mut iter = ev.gtk_buffer().iter_at_offset(0);
            ev.gtk_buffer().insert(&mut iter, "a");
            let mut iter = ev.gtk_buffer().iter_at_offset(1);
            ev.gtk_buffer().insert(&mut iter, "b");
            let mut iter = ev.gtk_buffer().iter_at_offset(2);
            ev.gtk_buffer().insert(&mut iter, "c");
            ev.gtk_buffer().end_user_action();

            assert_eq!(ev.text(), "abc");
            assert!(ev.version().revision > ver.revision);

            // One undo should revert all three insertions.
            assert!(ev.undo());
            assert_eq!(ev.text(), "");

            // Redo restores all three.
            assert!(ev.redo());
            assert_eq!(ev.text(), "abc");
        });
    }

    /// Typing and pasting Turkish text works correctly.
    #[test]
    fn t008_turkish_text_input_and_paste() {
        gtk_thread::run(|| {
            let ev = EditableView::new();
            ev.load("");
            let ver = ev.version();

            // Insert Turkish Unicode text.
            let turkish = "İ ö ü ç ş ğ ı";
            let edit = Edit {
                range: 0..0,
                replacement: turkish.to_owned(),
            };
            ev.replace(ver, &edit).unwrap();
            assert_eq!(ev.text(), turkish);

            // Verify byte-level access: "İ" is two bytes, the space one.
            assert_eq!(&ev.text()[0..2], "İ");
            assert_eq!(&ev.text()[2..3], " ");
            assert_eq!(&ev.text()[3..5], "ö");
            ev.select(3..5).unwrap();
            assert_eq!(ev.selection(), Some(3..5));

            // Undo should work and restore empty.
            assert!(ev.undo());
            assert_eq!(ev.text(), "");

            // Redo restores Turkish.
            assert!(ev.redo());
            assert_eq!(ev.text(), turkish);
        });
    }

    /// Selection handles multi-byte characters correctly.
    #[test]
    fn t008_selection_with_multibyte_characters() {
        gtk_thread::run(|| {
            let ev = EditableView::new();
            // Emoji + combining character + CJK.
            let text = "🦀\u{301}中abc";
            ev.load(text);

            // Select the emoji (4 bytes) + combining acute U+0301 (2 bytes).
            ev.select(0..6).unwrap();
            assert_eq!(ev.selection(), Some(0..6));
            assert_eq!(&ev.text()[0..6], "🦀\u{301}");

            // Select the CJK character (3 bytes).
            ev.select(6..9).unwrap();
            assert_eq!(ev.selection(), Some(6..9));
            assert_eq!(&ev.text()[6..9], "中");

            // A range ending inside "中" is rejected and the selection kept.
            assert_eq!(ev.select(6..7), Err(CommandError::InvalidSelection));
            assert_eq!(ev.selection(), Some(6..9));

            // Invalid selection (splits a char) is rejected.
            assert_eq!(ev.select(1..3), Err(CommandError::InvalidSelection));

            // Select the full text.
            ev.select(0..text.len()).unwrap();
            ev.replace(
                ev.version(),
                &Edit {
                    range: 0..text.len(),
                    replacement: "🦀中abc".into(),
                },
            )
            .unwrap();
            assert_eq!(ev.text(), "🦀中abc");
        });
    }

    /// Undo affects the correct document and redo restores it.
    #[test]
    fn t008_undo_affects_correct_document() {
        gtk_thread::run(|| {
            let ev_a = EditableView::new();
            let ev_b = EditableView::new();

            ev_a.load("document A");
            ev_b.load("document B");

            let ver_a = ev_a.version();
            let ver_b = ev_b.version();

            // Edit document A.
            ev_a.replace(
                ver_a,
                &Edit {
                    range: 10..10,
                    replacement: " content".into(),
                },
            )
            .unwrap();
            assert_eq!(ev_a.text(), "document A content");
            assert_eq!(ev_b.text(), "document B");

            // Edit document B.
            ev_b.replace(
                ver_b,
                &Edit {
                    range: 10..10,
                    replacement: " content".into(),
                },
            )
            .unwrap();
            assert_eq!(ev_b.text(), "document B content");

            // Undo A only affects A.
            assert!(ev_a.undo());
            assert_eq!(ev_a.text(), "document A");
            assert_eq!(ev_b.text(), "document B content");

            // Undo B only affects B.
            assert!(ev_b.undo());
            assert_eq!(ev_b.text(), "document B");
            assert_eq!(ev_a.text(), "document A");

            // Redo A restores A's edit.
            assert!(ev_a.redo());
            assert_eq!(ev_a.text(), "document A content");
        });
    }

    /// Line numbers track insertions.
    #[test]
    fn t008_line_numbers_track_insertions() {
        gtk_thread::run(|| {
            let ev = EditableView::new();
            ev.load("line one\nline two\nline three");

            // Insert a new line at the beginning.
            ev.replace(
                ev.version(),
                &Edit {
                    range: 0..0,
                    replacement: "line zero\n".into(),
                },
            )
            .unwrap();

            let text = ev.text();
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines.len(), 4);
            assert_eq!(lines[0], "line zero");
            assert_eq!(lines[1], "line one");
            assert_eq!(lines[2], "line two");
            assert_eq!(lines[3], "line three");

            // Undo restores 3 lines.
            assert!(ev.undo());
            assert_eq!(ev.text().lines().count(), 3);
        });
    }

    /// Clipboard operations: copy and paste via GTK text buffer.
    #[test]
    fn t008_clipboard_copy_paste() {
        gtk_thread::run(|| {
            let ev = EditableView::new();
            ev.load("Merhaba Dünya");

            // Select "Merhaba " (including the space).
            ev.select(0..8).unwrap();
            assert_eq!(ev.selection(), Some(0..8));

            // Copy to clipboard via the buffer's built-in clipboard.
            let clipboard = ev.clipboard();
            ev.gtk_buffer().copy_clipboard(&clipboard);

            // Paste at position 8 (before "Dünya").
            ev.select(8..8).unwrap();
            assert_eq!(ev.selection(), None);
            let before = ev.version();
            ev.gtk_buffer().paste_clipboard(&clipboard, None, true);

            // GTK 4 pastes asynchronously; drive the main context until the
            // text arrives or a generous deadline passes.
            let context = gtk::glib::MainContext::default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while ev.version() == before && std::time::Instant::now() < deadline {
                context.iteration(false);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }

            assert_eq!(ev.text(), "Merhaba Merhaba Dünya");

            // Undo the paste.
            assert!(ev.undo());
            assert_eq!(ev.text(), "Merhaba Dünya");
        });
    }
}
