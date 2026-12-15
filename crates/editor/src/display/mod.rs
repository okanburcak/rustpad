//! Display settings for zoom, word wrap and status indicators.
//!
//! Provides functions to manipulate zoom and wrap on a GtkSourceView, plus
//! helpers to build status-bar labels that track the cursor position,
//! selection length, language, encoding and line ending. Multibyte text and
//! multiline selections are handled correctly. Zoom and wrap changes never
//! mark the text dirty (they are visual changes only).
//!
//! ## Status indicators
//!
//! The status bar displays (left to right):
//!   - `Ln {n}, Col {n}`       – one-based line and character column
//!   - `Sel {n}`               – selection byte-length (hidden when collapsed)
//!   - `{Language}`            – detected or manually selected language
//!   - `{Encoding}`            – file encoding (UTF-8, UTF-8 BOM, UTF-16 LE/BE)
//!   - `{LineEnding}`          – LF, CRLF, CR or Mixed
//!
//! Zoom is controlled by the user independent of any document state. Word wrap
//! is a per-view setting.

use sourceview5::prelude::*;

// ---------------------------------------------------------------------------
// Zoom
// ---------------------------------------------------------------------------

// GTK 4 has no per-widget font override. Zoom levels are CSS classes on the
// view (`rustpad-zoom-<percent>`), styled by one display-wide provider that is
// installed on first use. Only the view's font size changes, never the text.

/// Supported zoom levels in percent of the theme font size.
pub const ZOOM_LEVELS: [u32; 11] = [50, 67, 80, 90, 100, 110, 125, 150, 175, 200, 300];

/// The default zoom level (theme font size).
pub const ZOOM_DEFAULT: u32 = 100;

const ZOOM_CLASS_PREFIX: &str = "rustpad-zoom-";

fn zoom_css() -> String {
    ZOOM_LEVELS
        .iter()
        .filter(|level| **level != ZOOM_DEFAULT)
        .map(|level| {
            let scale = f64::from(*level) / 100.0;
            format!("textview.{ZOOM_CLASS_PREFIX}{level} {{ font-size: {scale}em; }}\n")
        })
        .collect()
}

fn install_zoom_css(view: &sourceview5::View) {
    thread_local! {
        static INSTALLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if INSTALLED.with(|done| done.replace(true)) {
        return;
    }
    let provider = gtk::CssProvider::new();
    provider.load_from_data(&zoom_css());
    gtk::style_context_add_provider_for_display(
        &WidgetExt::display(view),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

/// The current zoom level of `view` in percent.
pub fn zoom_level(view: &sourceview5::View) -> u32 {
    ZOOM_LEVELS
        .iter()
        .copied()
        .find(|level| view.has_css_class(&format!("{ZOOM_CLASS_PREFIX}{level}")))
        .unwrap_or(ZOOM_DEFAULT)
}

/// Set the zoom level, snapped to the nearest supported level. Returns the
/// level that was applied.
pub fn set_zoom_level(view: &sourceview5::View, percent: u32) -> u32 {
    let level = ZOOM_LEVELS
        .iter()
        .copied()
        .min_by_key(|level| level.abs_diff(percent))
        .unwrap_or(ZOOM_DEFAULT);
    install_zoom_css(view);
    for old in ZOOM_LEVELS {
        view.remove_css_class(&format!("{ZOOM_CLASS_PREFIX}{old}"));
    }
    if level != ZOOM_DEFAULT {
        view.add_css_class(&format!("{ZOOM_CLASS_PREFIX}{level}"));
    }
    level
}

/// Zoom in by one step. Stays at the largest level.
pub fn zoom_in(view: &sourceview5::View) -> u32 {
    let current = zoom_level(view);
    let next = ZOOM_LEVELS.iter().copied().find(|level| *level > current);
    set_zoom_level(view, next.unwrap_or(current))
}

/// Zoom out by one step. Stays at the smallest level.
pub fn zoom_out(view: &sourceview5::View) -> u32 {
    let current = zoom_level(view);
    let next = ZOOM_LEVELS.iter().rev().copied().find(|l| *l < current);
    set_zoom_level(view, next.unwrap_or(current))
}

/// Reset zoom back to the theme default.
pub fn zoom_reset(view: &sourceview5::View) -> u32 {
    set_zoom_level(view, ZOOM_DEFAULT)
}

// ---------------------------------------------------------------------------
// Word wrap
// ---------------------------------------------------------------------------

/// Return the current word-wrap state.
pub fn wrap_enabled(view: &sourceview5::View) -> bool {
    view.wrap_mode() != gtk::WrapMode::None
}

/// Toggle word wrap on / off.  The buffer's modified state is saved before
/// and restored after, because changing the wrap mode is a visual change that
/// must never dirty the document.
pub fn toggle_wrap(view: &sourceview5::View) -> bool {
    let new_state = !wrap_enabled(view);
    set_wrap(view, new_state);
    new_state
}

/// Enable or disable word wrap, preserving the dirty flag.
pub fn set_wrap(view: &sourceview5::View, enabled: bool) {
    // Saving / restoring the modified flag ensures visual-only changes.
    let buffer: Option<sourceview5::Buffer> = view.buffer().downcast().ok();
    let was_modified = buffer.as_ref().is_some_and(|b| b.is_modified());
    view.set_wrap_mode(if enabled {
        gtk::WrapMode::WordChar
    } else {
        gtk::WrapMode::None
    });
    if let Some(buf) = buffer {
        buf.set_modified(was_modified);
    }
}

// ---------------------------------------------------------------------------
// Status indicators
// ---------------------------------------------------------------------------

/// Data describing the current editor status for one tab.
#[derive(Clone, Debug, PartialEq)]
pub struct EditorStatus {
    /// One-based line number (1 = first line).
    pub line: usize,
    /// One-based column (character offset within the line, 1 = first column).
    pub column: usize,
    /// Length of the selection in bytes, or 0 if the cursor is collapsed.
    pub selection_len: usize,
    /// Whether the selection spans multiple lines.
    pub multiline: bool,
    /// The language label (e.g. "JSON", "Rust", "Plain Text").
    pub language: String,
    /// Encoding label for display (e.g. "UTF-8", "UTF-8 BOM").
    pub encoding: String,
    /// Line-ending label for display (e.g. "LF", "CRLF", "Mixed").
    pub line_ending: String,
}

impl EditorStatus {
    /// Format as a human-readable status string suitable for a GTK label.
    /// Example:
    ///   "Ln 3, Col 12  Sel 45  JSON  UTF-8  LF"
    pub fn format(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(6);
        parts.push(format!("Ln {}, Col {}", self.line, self.column));
        if self.selection_len > 0 {
            let sel = if self.multiline {
                format!("Sel {} (multi)", self.selection_len)
            } else {
                format!("Sel {}", self.selection_len)
            };
            parts.push(sel);
        }
        parts.push(self.language.clone());
        parts.push(self.encoding.clone());
        parts.push(self.line_ending.clone());
        parts.join("  ")
    }
}

// ---------------------------------------------------------------------------
// Compute status from a text buffer
// ---------------------------------------------------------------------------

/// Build an `EditorStatus` by inspecting the current text, cursor / selection
/// bounds, language, encoding and line ending.
///
/// `encoding_label` and `line_ending_label` are provided externally (the
/// display module does not own the file-metadata store) because those values
/// come from the storage layer when a file is opened or created.
pub fn status_from_buffer(
    buffer: &sourceview5::Buffer,
    text: &str,
    encoding_label: &str,
    line_ending_label: &str,
) -> EditorStatus {
    let (line, column) = cursor_position(buffer, text);
    let (selection_len, multiline) = selection_info(buffer, text);
    let language_label = language_label_from_buffer(buffer);

    EditorStatus {
        line,
        column,
        selection_len,
        multiline,
        language: language_label,
        encoding: encoding_label.to_owned(),
        line_ending: line_ending_label.to_owned(),
    }
}

/// Determine the one-based line and character column of the cursor.
fn cursor_position(buffer: &sourceview5::Buffer, text: &str) -> (usize, usize) {
    let offset = usize::try_from(buffer.cursor_position()).unwrap_or(0);
    let byte_offset = char_to_byte_offset(text, offset).unwrap_or(text.len());

    // Count lines and columns up to the cursor.
    let mut line = 1usize;
    let mut column = 1usize;
    let mut after_cr = false;
    for ch in text.get(..byte_offset).unwrap_or("").chars() {
        match ch {
            '\n' if after_cr => {} // skip LF after CR
            '\r' | '\n' => {
                line += 1;
                column = 1;
            }
            _ => column += 1,
        }
        after_cr = ch == '\r';
    }
    (line, column)
}

/// Return the selection byte-length and whether it spans multiple lines.
fn selection_info(buffer: &sourceview5::Buffer, text: &str) -> (usize, bool) {
    if let Some((start, end)) = buffer.selection_bounds() {
        let start_byte = char_to_byte_offset(text, start.offset().max(0) as usize).unwrap_or(0);
        let end_byte =
            char_to_byte_offset(text, end.offset().max(0) as usize).unwrap_or(text.len());
        let len = end_byte.saturating_sub(start_byte);
        if len == 0 {
            return (0, false);
        }
        // Check for newlines in the selected byte range.
        let multiline =
            text[start_byte..end_byte].contains('\n') || text[start_byte..end_byte].contains('\r');
        (len, multiline)
    } else {
        (0, false)
    }
}

/// Get the display label for the current language, or "Plain Text".
fn language_label_from_buffer(buffer: &sourceview5::Buffer) -> String {
    buffer
        .language()
        .map(|lang| {
            let id = lang.id();
            match id.as_str() {
                "json" => "JSON".to_owned(),
                "xml" => "XML".to_owned(),
                "rust" => "Rust".to_owned(),
                other => other.to_owned(),
            }
        })
        .unwrap_or_else(|| "Plain Text".to_owned())
}

/// Convert a GTK character offset to a byte offset.
fn char_to_byte_offset(text: &str, char_offset: usize) -> Option<usize> {
    text.char_indices()
        .map(|(byte, _)| byte)
        .chain(std::iter::once(text.len()))
        .nth(char_offset)
}

// ---------------------------------------------------------------------------
// Convenience functions for status labels
// ---------------------------------------------------------------------------

/// Update a status bar label with the current editor status.  Call this from a
/// `notify::cursor-position` or `changed` signal handler.
pub fn update_status_label(
    label: &gtk::Label,
    buffer: &sourceview5::Buffer,
    text: &str,
    encoding_label: &str,
    line_ending_label: &str,
) {
    let status = status_from_buffer(buffer, text, encoding_label, line_ending_label);
    label.set_text(&status.format());
}

/// Mapping from encoding string labels (as stored by the storage layer) to
/// display labels.  The storage types live in `rustpad-storage` which the
/// editor crate does not depend on, so this helper works on string slices.
/// Unknown labels are returned unchanged.
pub fn encoding_display_label(label: &str) -> &str {
    match label {
        "UTF-8" | "utf8" | "Utf8" => "UTF-8",
        "UTF-8 BOM" | "UTF8Bom" | "utf8_bom" | "Utf8Bom" => "UTF-8 BOM",
        "UTF-16 LE" | "utf16_le" | "Utf16LeBom" => "UTF-16 LE",
        "UTF-16 BE" | "utf16_be" | "Utf16BeBom" => "UTF-16 BE",
        _ => label,
    }
}

/// Mapping from line-ending labels to compact display strings.
/// Unknown labels are returned unchanged.
pub fn line_ending_display_label(label: &str) -> &str {
    match label {
        "LF" | "Lf" | "lf" => "LF",
        "CRLF" | "CrLf" | "crlf" | "cr_lf" => "CRLF",
        "CR" | "Cr" | "cr" => "CR",
        "Mixed" | "mixed" => "Mixed",
        _ => label,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gtk_thread;

    /// Conversion helpers.
    #[test]
    fn t018_char_to_byte_offset_works() {
        // Simple ASCII
        assert_eq!(char_to_byte_offset("hello", 0), Some(0));
        assert_eq!(char_to_byte_offset("hello", 4), Some(4));
        assert_eq!(char_to_byte_offset("hello", 5), Some(5));
        assert_eq!(char_to_byte_offset("hello", 6), None);
        // Multibyte: "İ" = 2 bytes, "😀" = 4 bytes
        let text = "İ😀ab";
        // Char offsets: İ=0, 😀=1, a=2, b=3, end=4; byte length is 8.
        assert_eq!(text.len(), 8);
        assert_eq!(char_to_byte_offset(text, 0), Some(0)); // 'İ' starts at 0
        assert_eq!(char_to_byte_offset(text, 1), Some(2)); // '😀' after 2-byte İ
        assert_eq!(char_to_byte_offset(text, 2), Some(6)); // 'a' after 4-byte 😀
        assert_eq!(char_to_byte_offset(text, 3), Some(7)); // 'b'
        assert_eq!(char_to_byte_offset(text, 4), Some(8)); // end offset = byte len
        assert_eq!(char_to_byte_offset(text, 5), None); // past end
        assert_eq!(char_to_byte_offset(text, 6), None);
        // Every returned offset must be a valid char boundary.
        for i in 0..=4 {
            let b = char_to_byte_offset(text, i).unwrap();
            assert!(text.is_char_boundary(b));
        }
    }

    /// Cursor position with multibyte text.
    #[test]
    fn t018_cursor_position_handles_multibyte() {
        gtk_thread::run(|| {
            let buffer = sourceview5::Buffer::new(None);
            let text = "abc\nİ😀\nxyz";
            buffer.set_text(text);

            // Cursor at start = line 1, col 1
            buffer.place_cursor(&buffer.start_iter());
            let (line, col) = cursor_position(&buffer, text);
            assert_eq!((line, col), (1, 1));

            // Cursor after "abc" = char offset 3 = byte offset 3 = line 1, col 4
            let iter = buffer.iter_at_offset(3);
            buffer.place_cursor(&iter);
            let (line, col) = cursor_position(&buffer, text);
            assert_eq!((line, col), (1, 4));

            // "İ" is 2 UTF-8 bytes and "😀" is 4, but each is one character
            // and one column. Char offsets: 0='a', 1='b', 2='c', 3='\n',
            // 4='İ', 5='😀', 6='\n', 7='x'.
            // After "İ" (char offset 5, byte offset 6): line 2, col 2.
            let iter = buffer.iter_at_offset(5);
            buffer.place_cursor(&iter);
            let (line, col) = cursor_position(&buffer, text);
            assert_eq!((line, col), (2, 2));

            // After "İ😀" (char offset 6, byte offset 10): line 2, col 3.
            buffer.place_cursor(&buffer.iter_at_offset(6));
            let (line, col) = cursor_position(&buffer, text);
            assert_eq!((line, col), (2, 3));

            // Start of line 3 after the multibyte line.
            buffer.place_cursor(&buffer.iter_at_offset(7));
            assert_eq!(cursor_position(&buffer, text), (3, 1));
        });
    }

    /// Selection info with multibyte text and multiline selections.
    #[test]
    fn t018_selection_info_tracks_multibyte_and_multiline() {
        gtk_thread::run(|| {
            let buffer = sourceview5::Buffer::new(None);
            let text = "İstanbul\nAnkara\nİzmir";
            buffer.set_text(text);

            // No selection
            buffer.select_range(&buffer.iter_at_offset(0), &buffer.iter_at_offset(0));
            let (len, multi) = selection_info(&buffer, text);
            assert_eq!(len, 0);
            assert!(!multi);

            // Single-line selection: "İstanbul" (chars 0..8, bytes 0..9)
            buffer.select_range(
                &buffer.iter_at_offset(0),
                &buffer.iter_at_offset(8), // end of "İstanbul", before \n
            );
            let (len, multi) = selection_info(&buffer, text);
            // "İstanbul" = İ(2) + s(1) + t(1) + a(1) + n(1) + b(1) + u(1) + l(1) = 9 bytes
            assert_eq!(len, 9);
            assert!(!multi);

            // Multiline selection: first two lines (chars 0..15 = "İstanbul\nAnkara\n")
            buffer.select_range(
                &buffer.iter_at_offset(0),
                &buffer.iter_at_offset(15), // past second \n
            );
            let (len, multi) = selection_info(&buffer, text);
            assert!(len > 0);
            assert!(multi);

            // Collapsed cursor
            buffer.place_cursor(&buffer.iter_at_offset(0));
            let (len, multi) = selection_info(&buffer, text);
            assert_eq!(len, 0);
            assert!(!multi);
        });
    }

    /// Zoom never dirties the buffer.
    #[test]
    fn t018_zoom_does_not_mark_text_dirty() {
        gtk_thread::run(|| {
            let buffer = sourceview5::Buffer::new(None);
            buffer.set_text("hello");
            let view = sourceview5::View::with_buffer(&buffer);
            buffer.set_modified(false);

            assert_eq!(zoom_level(&view), ZOOM_DEFAULT);

            assert_eq!(zoom_in(&view), 110);
            assert_eq!(zoom_level(&view), 110);
            assert!(view.has_css_class("rustpad-zoom-110"));
            assert!(!buffer.is_modified(), "zoom in dirtied the buffer");

            assert_eq!(zoom_out(&view), 100);
            assert_eq!(zoom_out(&view), 90);
            assert!(!view.has_css_class("rustpad-zoom-110"));
            assert!(!buffer.is_modified(), "zoom out dirtied the buffer");

            assert_eq!(zoom_reset(&view), ZOOM_DEFAULT);
            assert!(!view.has_css_class("rustpad-zoom-90"));
            assert!(!buffer.is_modified(), "zoom reset dirtied the buffer");

            // Limits hold and snapping picks the nearest level.
            for _ in 0..20 {
                zoom_in(&view);
            }
            assert_eq!(zoom_level(&view), 300);
            assert_eq!(set_zoom_level(&view, 1), 50);
            assert_eq!(zoom_out(&view), 50);
            assert_eq!(set_zoom_level(&view, 120), 125);
            assert_eq!(
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
                "hello"
            );
            assert!(!buffer.is_modified());
            assert!(zoom_css().contains("textview.rustpad-zoom-125 { font-size: 1.25em; }"));
        });
    }

    /// Word wrap toggle does not dirty the buffer.
    #[test]
    fn t018_wrap_toggle_does_not_mark_text_dirty() {
        gtk_thread::run(|| {
            let buffer = sourceview5::Buffer::new(None);
            buffer.set_text("hello world");
            let view = sourceview5::View::with_buffer(&buffer);
            buffer.set_modified(false);

            let initially = wrap_enabled(&view);
            let new_state = toggle_wrap(&view);
            assert_ne!(initially, new_state);
            assert!(!buffer.is_modified(), "wrap toggle dirtied the buffer");

            // Toggle back.
            let restored = toggle_wrap(&view);
            assert_eq!(initially, restored);
            assert!(!buffer.is_modified(), "wrap re-toggle dirtied the buffer");
        });
    }

    /// Status formatting with various states.
    #[test]
    fn t018_status_format() {
        // No selection, plain text.
        let status = EditorStatus {
            line: 3,
            column: 12,
            selection_len: 0,
            multiline: false,
            language: "JSON".into(),
            encoding: "UTF-8".into(),
            line_ending: "LF".into(),
        };
        assert_eq!(status.format(), "Ln 3, Col 12  JSON  UTF-8  LF");

        // With single-line selection.
        let status = EditorStatus {
            line: 1,
            column: 5,
            selection_len: 10,
            multiline: false,
            language: "Rust".into(),
            encoding: "UTF-8 BOM".into(),
            line_ending: "CRLF".into(),
        };
        assert_eq!(
            status.format(),
            "Ln 1, Col 5  Sel 10  Rust  UTF-8 BOM  CRLF"
        );

        // With multiline selection.
        let status = EditorStatus {
            line: 2,
            column: 1,
            selection_len: 45,
            multiline: true,
            language: "XML".into(),
            encoding: "UTF-16 LE".into(),
            line_ending: "Mixed".into(),
        };
        assert_eq!(
            status.format(),
            "Ln 2, Col 1  Sel 45 (multi)  XML  UTF-16 LE  Mixed"
        );
    }

    /// Encoding and line-ending display labels.
    #[test]
    fn t018_display_labels() {
        assert_eq!(encoding_display_label("UTF-8"), "UTF-8");
        assert_eq!(encoding_display_label("Utf8Bom"), "UTF-8 BOM");
        assert_eq!(encoding_display_label("Utf16LeBom"), "UTF-16 LE");
        assert_eq!(encoding_display_label("Utf16BeBom"), "UTF-16 BE");
        assert_eq!(line_ending_display_label("LF"), "LF");
        assert_eq!(line_ending_display_label("CrLf"), "CRLF");
        assert_eq!(line_ending_display_label("cr"), "CR");
        assert_eq!(line_ending_display_label("Mixed"), "Mixed");
    }

    /// Full integration: status_from_buffer produces correct data.
    #[test]
    fn t018_status_from_buffer_integration() {
        gtk_thread::run(|| {
            let buffer = sourceview5::Buffer::new(None);
            let text = "abc\nİstanbul\nxyz";
            buffer.set_text(text);
            // Select "İstanbul" on line 2 without the trailing \n.
            // chars: a(0) b(1) c(2) \n(3) İ(4) s(5) t(6) a(7) n(8) b(9) u(10) l(11) \n(12)
            let start = buffer.iter_at_offset(4);
            let end = buffer.iter_at_offset(12); // after 'l', before the \n
                                                 // The insert mark (cursor) goes to `end`, the selection bound to
                                                 // `start`, so the cursor sits at the end of the selection.
            buffer.select_range(&end, &start);

            let status = status_from_buffer(&buffer, text, "UTF-8", "LF");
            assert_eq!(status.line, 2);
            // Column after 'l' on line 2: "İstanbul" = chars at cols 1-8,
            // so after 'l' = col 9.
            assert_eq!(status.column, 9);
            assert!(status.selection_len > 0);
            assert_eq!(status.selection_len, "İstanbul".len());
            assert!(!status.multiline); // "İstanbul" is one line
            assert_eq!(status.encoding, "UTF-8");
            assert_eq!(status.line_ending, "LF");
        });
    }

    /// The status label updates correctly when cursor moves after multibyte.
    #[test]
    fn t018_status_label_update_works() {
        gtk_thread::run(|| {
            let buffer = sourceview5::Buffer::new(None);
            let text = "a\nİ\nc";
            buffer.set_text(text);
            let label = gtk::Label::new(None);

            // Cursor at start
            buffer.place_cursor(&buffer.start_iter());
            update_status_label(&label, &buffer, text, "UTF-8", "LF");
            let status_str = label.text();
            assert!(status_str.contains("Ln 1, Col 1"), "got: {status_str}");
            assert!(status_str.contains("UTF-8"), "got: {status_str}");
            assert!(status_str.contains("LF"), "got: {status_str}");

            // Cursor after 'İ' on line 2.
            // "a\n" = 2 chars, "İ" at char offset 2, after it = char offset 3
            let iter = buffer.iter_at_offset(3);
            buffer.place_cursor(&iter);
            update_status_label(&label, &buffer, text, "UTF-8", "LF");
            let status_str = label.text();
            // "İ" is column 1 of line 2, so the cursor after it is column 2
            // (one column per character, not per UTF-8 byte).
            assert!(status_str.contains("Ln 2, Col 2"), "got: {status_str}");
        });
    }
}
