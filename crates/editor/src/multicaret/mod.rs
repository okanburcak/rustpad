//! T032 multiple carets.
//!
//! The boundary for extra selections is `Vec<Range<usize>>`: zero-based,
//! half-open UTF-8 byte ranges at scalar boundaries. Any producer may supply
//! them, including a rectangular (column) selection that yields one range per
//! line, possibly empty on short lines, in any order.
//!
//! The pure core ([`normalize`], [`plan`], [`compose`]) validates, sorts and
//! merges carets and turns typing, paste and deletion into non-overlapping
//! edits. Two adapters apply a plan as exactly one undo step:
//!
//! * [`SourceCarets`] keeps the caret set as GTK marks on the live
//!   GtkSourceBuffer, so native typing, undo and redo move the carets with the
//!   text, and applies every edit inside one `begin_user_action` /
//!   `end_user_action` pair on the buffer's own undo stack.
//! * [`apply_engine`] works on any [`EditorEngine`] by composing the edits into
//!   one `replace` call (used for the headless double).
//!
//! Merge rules: overlapping ranges merge; an empty caret touching or inside
//! another range merges into it; two adjacent non-empty selections stay
//! separate. Deletion: when any range is non-empty, Backspace/Delete remove
//! only the selected text (collapsed carets of a rectangular block stay put);
//! otherwise each caret removes one scalar (CRLF counts as one), and a caret
//! at the document boundary does nothing.

use std::cell::RefCell;
use std::ops::Range;

use rustpad_contracts::{byte_to_char, char_to_byte, CommandError, Edit, Version};
use sourceview5::prelude::*;

use crate::{EditorEngine, SourceEngine};

/// One multicaret editing operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaretEdit {
    /// Text typed at every caret, replacing each selection.
    Type(String),
    /// Clipboard text. With more than one caret and exactly one clipboard line
    /// per caret, line `i` goes to caret `i`; otherwise every caret receives
    /// the whole text.
    Paste(String),
    /// Delete backwards (or the selections).
    Backspace,
    /// Delete forwards (or the selections).
    Delete,
}

/// Non-overlapping edits in original coordinates, sorted by position, and the
/// collapsed carets they leave behind in the edited text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub edits: Vec<Edit>,
    pub after: Vec<Range<usize>>,
}

/// Result of [`apply_engine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    pub version: Version,
    pub changed: bool,
    pub carets: Vec<Range<usize>>,
}

fn valid(text: &str, range: &Range<usize>) -> bool {
    range.start <= range.end
        && range.end <= text.len()
        && text.is_char_boundary(range.start)
        && text.is_char_boundary(range.end)
}

/// `a.start <= b.start` is assumed.
fn merges(a: &Range<usize>, b: &Range<usize>) -> bool {
    b.start < a.end || (b.start == a.end && (a.is_empty() || b.is_empty()))
}

/// Validate, sort and merge carets. Rejects reversed ranges, ranges past the
/// end and offsets inside a multi-byte scalar.
pub fn normalize<I>(text: &str, ranges: I) -> Result<Vec<Range<usize>>, CommandError>
where
    I: IntoIterator<Item = Range<usize>>,
{
    let mut sorted: Vec<Range<usize>> = ranges.into_iter().collect();
    if sorted.iter().any(|range| !valid(text, range)) {
        return Err(CommandError::InvalidSelection);
    }
    sorted.sort_by_key(|range| (range.start, range.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(sorted.len());
    for range in sorted {
        if let Some(last) = merged.last_mut() {
            if merges(last, &range) {
                last.end = last.end.max(range.end);
                continue;
            }
        }
        merged.push(range);
    }
    Ok(merged)
}

/// Add one caret to a set (merging as needed).
pub fn add_caret(
    text: &str,
    carets: &[Range<usize>],
    caret: Range<usize>,
) -> Result<Vec<Range<usize>>, CommandError> {
    normalize(text, carets.iter().cloned().chain(std::iter::once(caret)))
}

/// Remove the first caret containing `byte` (inclusive ends). The last caret
/// is never removed. Returns `None` when nothing was removed.
pub fn remove_caret(carets: &[Range<usize>], byte: usize) -> Option<Vec<Range<usize>>> {
    if carets.len() <= 1 {
        return None;
    }
    let index = carets
        .iter()
        .position(|range| range.start <= byte && byte <= range.end)?;
    let mut rest = carets.to_vec();
    rest.remove(index);
    Some(rest)
}

fn prev_boundary(text: &str, at: usize) -> usize {
    let before = &text[..at];
    if before.ends_with("\r\n") {
        return at - 2;
    }
    before.char_indices().next_back().map_or(at, |(i, _)| i)
}

fn next_boundary(text: &str, at: usize) -> usize {
    let after = &text[at..];
    if after.starts_with("\r\n") {
        return at + 2;
    }
    after.chars().next().map_or(at, |c| at + c.len_utf8())
}

fn distribute(clip: &str, count: usize) -> Vec<String> {
    let mut lines: Vec<&str> = clip
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    if clip.ends_with('\n') && lines.len() > 1 {
        lines.pop();
    }
    if count > 1 && lines.len() == count {
        lines.into_iter().map(str::to_owned).collect()
    } else {
        vec![clip.to_owned(); count]
    }
}

/// Turn an operation on a caret set into edits. The text is not touched.
pub fn plan(text: &str, carets: &[Range<usize>], op: &CaretEdit) -> Result<Plan, CommandError> {
    let carets = normalize(text, carets.iter().cloned())?;
    let pieces = match op {
        CaretEdit::Paste(clip) => distribute(clip, carets.len()),
        CaretEdit::Type(typed) => vec![typed.clone(); carets.len()],
        CaretEdit::Backspace | CaretEdit::Delete => vec![String::new(); carets.len()],
    };
    let selecting = carets.iter().any(|range| !range.is_empty());
    let mut spans: Vec<(Range<usize>, String)> = Vec::with_capacity(carets.len());
    for (range, replacement) in carets.into_iter().zip(pieces) {
        let target = match op {
            CaretEdit::Backspace if !selecting => prev_boundary(text, range.start)..range.end,
            CaretEdit::Delete if !selecting => range.start..next_boundary(text, range.end),
            _ => range,
        };
        if let Some(last) = spans.last_mut() {
            if target.start < last.0.end {
                last.0.start = last.0.start.min(target.start);
                last.0.end = last.0.end.max(target.end);
                last.1.push_str(&replacement);
                continue;
            }
        }
        spans.push((target, replacement));
    }
    let mut edits = Vec::new();
    let mut after: Vec<Range<usize>> = Vec::with_capacity(spans.len());
    let mut delta: isize = 0;
    for (range, replacement) in spans {
        let start = (range.start as isize + delta) as usize;
        let caret = start + replacement.len();
        after.push(caret..caret);
        delta += replacement.len() as isize - range.len() as isize;
        if !(range.is_empty() && replacement.is_empty()) {
            edits.push(Edit { range, replacement });
        }
    }
    after.dedup();
    Ok(Plan { edits, after })
}

/// Combine sorted, non-overlapping edits into one edit spanning all of them.
pub fn compose(text: &str, edits: &[Edit]) -> Option<Edit> {
    let span = edits.first()?.range.start..edits.last()?.range.end;
    let mut replacement = String::new();
    let mut at = span.start;
    for edit in edits {
        replacement.push_str(&text[at..edit.range.start]);
        replacement.push_str(&edit.replacement);
        at = edit.range.end;
    }
    Some(Edit {
        range: span,
        replacement,
    })
}

/// The text after applying a plan's edits.
pub fn apply_text(text: &str, edits: &[Edit]) -> String {
    let mut out = text.to_owned();
    if let Some(edit) = compose(text, edits) {
        out.replace_range(edit.range, &edit.replacement);
    }
    out
}

fn check(current: Version, expected: Version) -> Result<(), CommandError> {
    if current.document != expected.document {
        return Err(CommandError::WrongDocument);
    }
    if current.revision != expected.revision {
        return Err(CommandError::StaleRevision);
    }
    Ok(())
}

/// Apply an operation through the plain engine interface: one `replace`, so
/// exactly one undo unit. The first resulting caret becomes the selection.
pub fn apply_engine(
    engine: &dyn EditorEngine,
    expected: Version,
    carets: &[Range<usize>],
    op: &CaretEdit,
) -> Result<Applied, CommandError> {
    check(engine.version(), expected)?;
    let text = engine.text();
    let plan = plan(&text, carets, op)?;
    let changed = match compose(&text, &plan.edits) {
        Some(edit) => {
            engine.replace(expected, &edit)?;
            true
        }
        None => false,
    };
    if let Some(first) = plan.after.first() {
        engine.select(first.clone())?;
    }
    Ok(Applied {
        version: engine.version(),
        changed,
        carets: plan.after,
    })
}

/// Caret set attached to a live GtkSourceBuffer. While more than one caret
/// exists, each is a pair of right-gravity GTK marks, so buffer changes made
/// by native typing, undo or redo keep the set coherent. With zero or one
/// stored caret the native GTK selection is the only caret.
pub struct SourceCarets {
    buffer: sourceview5::Buffer,
    marks: RefCell<Vec<(gtk::TextMark, gtk::TextMark)>>,
}

impl SourceCarets {
    pub fn new(engine: &SourceEngine) -> Self {
        Self {
            buffer: engine.buffer().clone(),
            marks: RefCell::default(),
        }
    }

    fn text(&self) -> String {
        self.buffer
            .text(&self.buffer.start_iter(), &self.buffer.end_iter(), true)
            .to_string()
    }

    fn byte(text: &str, iter: &gtk::TextIter) -> Option<usize> {
        char_to_byte(text, usize::try_from(iter.offset()).ok()?)
    }

    fn char_offset(text: &str, byte: usize) -> Result<i32, CommandError> {
        byte_to_char(text, byte)
            .and_then(|chars| i32::try_from(chars).ok())
            .ok_or(CommandError::InvalidSelection)
    }

    fn primary(&self, text: &str) -> Range<usize> {
        let insert = self.buffer.iter_at_mark(&self.buffer.get_insert());
        let bound = self.buffer.iter_at_mark(&self.buffer.selection_bound());
        let a = Self::byte(text, &insert).unwrap_or(0);
        let b = Self::byte(text, &bound).unwrap_or(0);
        a.min(b)..a.max(b)
    }

    /// True while more than one caret exists.
    pub fn is_active(&self) -> bool {
        self.marks.borrow().len() > 1
    }

    /// All carets, sorted and merged, in current buffer coordinates.
    pub fn ranges(&self) -> Vec<Range<usize>> {
        let text = self.text();
        let stored: Vec<Range<usize>> = self
            .marks
            .borrow()
            .iter()
            .filter_map(|(start, end)| {
                let a = Self::byte(&text, &self.buffer.iter_at_mark(start))?;
                let b = Self::byte(&text, &self.buffer.iter_at_mark(end))?;
                Some(a.min(b)..a.max(b))
            })
            .collect();
        if stored.is_empty() {
            self.clear();
            return vec![self.primary(&text)];
        }
        let carets = normalize(&text, stored.iter().cloned()).unwrap_or_default();
        if carets.len() <= 1 {
            // Native edits merged or collapsed the extra carets: drop stale
            // marks so the ordinary GTK caret/selection is the only one.
            self.clear();
            if let Some(only) = carets.first() {
                let _ = self.set(vec![only.clone()]);
            }
            return vec![self.primary(&text)];
        }
        if carets != stored {
            // Native edits reordered carets: store the merged set.
            let _ = self.set(carets.clone());
        }
        carets
    }

    /// Replace the caret set. The first caret becomes the native selection.
    /// An empty set clears the extra carets.
    pub fn set<I>(&self, ranges: I) -> Result<(), CommandError>
    where
        I: IntoIterator<Item = Range<usize>>,
    {
        let text = self.text();
        let carets = normalize(&text, ranges)?;
        let mut iters = Vec::with_capacity(carets.len());
        for range in &carets {
            iters.push((
                self.buffer
                    .iter_at_offset(Self::char_offset(&text, range.start)?),
                self.buffer
                    .iter_at_offset(Self::char_offset(&text, range.end)?),
            ));
        }
        self.clear();
        let Some((start, end)) = iters.first() else {
            return Ok(());
        };
        if iters.len() > 1 {
            let mut marks = self.marks.borrow_mut();
            for (start, end) in &iters {
                marks.push((
                    self.buffer.create_mark(None, start, false),
                    self.buffer.create_mark(None, end, false),
                ));
            }
        }
        self.buffer.select_range(start, end);
        Ok(())
    }

    /// Add a caret (or selection), seeding the set with the native caret.
    pub fn add(&self, range: Range<usize>) -> Result<(), CommandError> {
        let text = self.text();
        let carets = add_caret(&text, &self.ranges(), range)?;
        self.set(carets)
    }

    /// Remove the caret containing `byte`. The last caret is kept.
    pub fn remove_at(&self, byte: usize) -> bool {
        match remove_caret(&self.ranges(), byte) {
            Some(rest) => self.set(rest).is_ok(),
            None => false,
        }
    }

    /// Drop the extra carets; the native selection stays.
    pub fn clear(&self) {
        for (start, end) in self.marks.borrow_mut().drain(..) {
            for mark in [start, end] {
                if !mark.is_deleted() {
                    self.buffer.delete_mark(&mark);
                }
            }
        }
    }

    /// Apply an operation at every caret as one user action, so one native
    /// undo restores the text. Returns `Ok(None)` when the text is unchanged.
    pub fn apply(
        &self,
        engine: &SourceEngine,
        expected: Version,
        op: &CaretEdit,
    ) -> Result<Option<Version>, CommandError> {
        if engine.buffer() != &self.buffer {
            return Err(CommandError::WrongDocument);
        }
        check(engine.version(), expected)?;
        let text = self.text();
        let carets = self.ranges();
        let plan = plan(&text, &carets, op)?;
        if plan.edits.is_empty() {
            self.set(plan.after)?;
            return Ok(None);
        }
        let mut offsets = Vec::with_capacity(plan.edits.len());
        for edit in &plan.edits {
            offsets.push((
                Self::char_offset(&text, edit.range.start)?,
                Self::char_offset(&text, edit.range.end)?,
            ));
        }
        // Last edit first: earlier character offsets stay valid.
        self.buffer.begin_user_action();
        for (edit, (first, last)) in plan.edits.iter().zip(&offsets).rev() {
            let mut start = self.buffer.iter_at_offset(*first);
            if first != last {
                let mut end = self.buffer.iter_at_offset(*last);
                self.buffer.delete(&mut start, &mut end);
            }
            if !edit.replacement.is_empty() {
                self.buffer.insert(&mut start, &edit.replacement);
            }
        }
        self.buffer.end_user_action();
        debug_assert_eq!(self.text(), apply_text(&text, &plan.edits));
        self.set(plan.after)?;
        Ok(Some(engine.version()))
    }
}

impl Drop for SourceCarets {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{gtk_thread, MemoryEngine};

    fn at(text: &str, needle: &str) -> usize {
        text.find(needle).unwrap()
    }

    fn after(text: &str, needle: &str) -> usize {
        at(text, needle) + needle.len()
    }

    fn carets(points: &[usize]) -> Vec<Range<usize>> {
        points.iter().map(|&p| p..p).collect()
    }

    /// One range per line between character columns, like a column block.
    fn block(text: &str, columns: Range<usize>) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        let mut line_start = 0;
        for line in text.split('\n') {
            let byte_at = |col: usize| {
                line.char_indices()
                    .map(|(b, _)| b)
                    .chain(std::iter::once(line.len()))
                    .nth(col)
                    .unwrap_or(line.len())
            };
            out.push(line_start + byte_at(columns.start)..line_start + byte_at(columns.end));
            line_start += line.len() + 1;
        }
        out.reverse();
        out
    }

    const BOUNDARY: &str = "çiçek\nşişe\nığdır";
    const OVERLAP: &str = "öğle yemeği şimdi";

    fn overlapping() -> Vec<Range<usize>> {
        let t = OVERLAP;
        let y = at(t, "yemeği");
        let s = at(t, "şimdi");
        vec![
            s..s,
            0.."öğ".len(),
            "ö".len().."öğle".len(),
            "öğle".len().."öğle".len(),
            y..y + "yemeği".len(),
            s..s,
        ]
    }

    #[test]
    fn t032_normalize_merges_overlaps_and_touching_carets() {
        let t = OVERLAP;
        let y = at(t, "yemeği");
        let s = at(t, "şimdi");
        assert_eq!(
            normalize(t, overlapping()).unwrap(),
            vec![0.."öğle".len(), y..y + "yemeği".len(), s..s]
        );
        // Adjacent non-empty selections stay separate.
        assert_eq!(normalize(t, vec![2..4, 0..2]).unwrap(), vec![0..2, 2..4]);
        // A caret inside a selection merges into it.
        assert_eq!(normalize(t, vec![0..6, 4..4]).unwrap(), vec![0..6]);
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn t032_normalize_rejects_offsets_inside_turkish_scalars() {
        let t = OVERLAP;
        assert_eq!(
            normalize(t, vec![1..2]),
            Err(CommandError::InvalidSelection)
        );
        let reversed = Range { start: 4, end: 2 };
        assert_eq!(
            normalize(t, vec![reversed]),
            Err(CommandError::InvalidSelection)
        );
        assert_eq!(
            normalize(t, vec![0..t.len() + 1]),
            Err(CommandError::InvalidSelection)
        );
        assert_eq!(
            add_caret(t, &[0..0], 3..3),
            Err(CommandError::InvalidSelection)
        );
    }

    #[test]
    fn t032_plan_backspace_and_delete_at_boundaries() {
        let t = BOUNDARY;
        let line2 = at(t, "şişe");
        let in_word = after(t, "ığ");
        let back = plan(t, &carets(&[in_word, 0, line2]), &CaretEdit::Backspace).unwrap();
        let joined = "çiçekşişe\nıdır";
        assert_eq!(apply_text(t, &back.edits), joined);
        assert_eq!(back.edits.len(), 2, "the caret at 0 does nothing");
        assert_eq!(back.after, carets(&[0, "çiçek".len(), after(joined, "ı")]));

        // Delete: adjacent deletions across a line end, and a no-op at the end.
        let fwd = plan(
            t,
            &carets(&[t.len(), "çiçek".len(), line2]),
            &CaretEdit::Delete,
        )
        .unwrap();
        let joined = "çiçekişe\nığdır";
        assert_eq!(apply_text(t, &fwd.edits), joined);
        assert_eq!(fwd.after, carets(&["çiçek".len(), joined.len()]));

        // CRLF is one unit.
        let crlf = plan("a\r\nb", &carets(&[3]), &CaretEdit::Backspace).unwrap();
        assert_eq!(apply_text("a\r\nb", &crlf.edits), "ab");
        let crlf = plan("a\r\nb", &carets(&[1]), &CaretEdit::Delete).unwrap();
        assert_eq!(apply_text("a\r\nb", &crlf.edits), "ab");

        // With a selection present, empty carets are not expanded.
        let sel = plan(t, &[0.."çi".len(), line2..line2], &CaretEdit::Delete).unwrap();
        assert_eq!(apply_text(t, &sel.edits), "çek\nşişe\nığdır");
    }

    #[test]
    fn t032_paste_distributes_one_line_per_caret() {
        let t = "a\nb\nc";
        let points = carets(&[1, 3, 5]);
        let p = plan(t, &points, &CaretEdit::Paste("bir\r\niki\nüç\n".into())).unwrap();
        assert_eq!(apply_text(t, &p.edits), "abir\nbiki\ncüç");
        let p = plan(t, &points, &CaretEdit::Paste("ş\nğ".into())).unwrap();
        assert_eq!(apply_text(t, &p.edits), "aş\nğ\nbş\nğ\ncş\nğ");
        let single = plan(t, &carets(&[0]), &CaretEdit::Paste("x\ny".into())).unwrap();
        assert_eq!(apply_text(t, &single.edits), "x\nya\nb\nc");
    }

    #[test]
    fn t032_remove_caret_keeps_last() {
        assert_eq!(remove_caret(&carets(&[0, 4]), 4), Some(carets(&[0])));
        assert_eq!(remove_caret(&carets(&[0, 4]), 9), None);
        assert_eq!(remove_caret(&carets(&[0]), 0), None);
    }

    #[test]
    fn t032_memory_engine_three_carets_one_undo() {
        let original = "ılık su\nçiğ köfte\nİğde ağacı";
        let engine = MemoryEngine::new();
        engine.load(original);
        let points = carets(&[
            after(original, "ılık"),
            after(original, "çiğ"),
            after(original, "İğde"),
        ]);
        let stale = engine.version();
        let applied = apply_engine(&engine, stale, &points, &CaretEdit::Type("ş".into())).unwrap();
        assert!(applied.changed);
        let edited = "ılıkş su\nçiğş köfte\nİğdeş ağacı";
        assert_eq!(engine.text(), edited);
        assert_eq!(
            applied.carets,
            carets(&[
                after(edited, "ılıkş"),
                after(edited, "çiğş"),
                after(edited, "İğdeş")
            ])
        );
        assert_eq!(
            apply_engine(&engine, stale, &points, &CaretEdit::Backspace),
            Err(CommandError::StaleRevision)
        );
        assert_eq!(engine.text(), edited);
        assert!(engine.undo());
        assert_eq!(engine.text(), original);
        assert!(!engine.undo());
    }

    #[test]
    fn t032_source_three_carets_turkish_text_single_undo() {
        gtk_thread::run(|| {
            // Typing at three carets.
            let original = "ılık su\nçiğ köfte\nİğde ağacı";
            let engine = SourceEngine::new();
            engine.load(original);
            let set = SourceCarets::new(&engine);
            set.set(carets(&[
                after(original, "İğde"),
                after(original, "ılık"),
                after(original, "çiğ"),
            ]))
            .unwrap();
            assert!(set.is_active());
            let version = set
                .apply(&engine, engine.version(), &CaretEdit::Type("ş".into()))
                .unwrap()
                .unwrap();
            assert_eq!(version, engine.version());
            let edited = "ılıkş su\nçiğş köfte\nİğdeş ağacı";
            assert_eq!(engine.text(), edited);
            assert_eq!(
                set.ranges(),
                carets(&[
                    after(edited, "ılıkş"),
                    after(edited, "çiğş"),
                    after(edited, "İğdeş")
                ])
            );
            assert!(engine.undo());
            assert_eq!(engine.text(), original);
            assert!(!engine.undo(), "exactly one undo step");

            // Overlapping ranges merge before typing.
            let engine = SourceEngine::new();
            engine.load(OVERLAP);
            let set = SourceCarets::new(&engine);
            set.set(overlapping()).unwrap();
            assert_eq!(set.ranges().len(), 3);
            set.apply(&engine, engine.version(), &CaretEdit::Type("Ş".into()))
                .unwrap()
                .unwrap();
            assert_eq!(engine.text(), "Ş Ş Şşimdi");
            assert_eq!(set.ranges(), carets(&[2, 5, 8]));
            assert_eq!(engine.selection(), None, "native caret collapsed");
            assert!(engine.undo());
            assert_eq!(engine.text(), OVERLAP);
            assert!(!engine.undo());

            // Deletion at boundaries: document start, line start, mid-word.
            let engine = SourceEngine::new();
            engine.load(BOUNDARY);
            let set = SourceCarets::new(&engine);
            set.set(carets(&[0, at(BOUNDARY, "şişe"), after(BOUNDARY, "ığ")]))
                .unwrap();
            set.apply(&engine, engine.version(), &CaretEdit::Backspace)
                .unwrap()
                .unwrap();
            assert_eq!(engine.text(), "çiçekşişe\nıdır");
            assert!(engine.undo());
            assert_eq!(engine.text(), BOUNDARY);
            assert!(!engine.undo());

            // Delete at the document end only: nothing changes, no undo step.
            set.set(carets(&[BOUNDARY.len()])).unwrap();
            assert_eq!(
                set.apply(&engine, engine.version(), &CaretEdit::Delete),
                Ok(None)
            );
            assert_eq!(engine.text(), BOUNDARY);
            assert!(!engine.undo());
        });
    }

    #[test]
    fn t032_source_rectangular_block_one_undo() {
        gtk_thread::run(|| {
            let original = "çay\nşeker\nı\nüzüm";
            let engine = SourceEngine::new();
            engine.load(original);
            let set = SourceCarets::new(&engine);
            set.set(block(original, 1..3)).unwrap();
            assert_eq!(set.ranges().len(), 4);
            set.apply(&engine, engine.version(), &CaretEdit::Delete)
                .unwrap()
                .unwrap();
            assert_eq!(
                engine.text(),
                "ç\nşer\nı\nüm",
                "short line kept its newline"
            );
            assert!(engine.undo());
            assert_eq!(engine.text(), original);

            set.set(block(original, 1..3)).unwrap();
            set.apply(&engine, engine.version(), &CaretEdit::Type("-".into()))
                .unwrap()
                .unwrap();
            assert_eq!(engine.text(), "ç-\nş-er\nı-\nü-m");
            assert!(engine.undo());
            assert_eq!(engine.text(), original);
            assert!(!engine.undo());
        });
    }

    #[test]
    fn t032_source_carets_follow_native_edits_and_undo() {
        gtk_thread::run(|| {
            let original = "abc\nçiğ\nşu";
            let engine = SourceEngine::new();
            engine.load(original);
            let set = SourceCarets::new(&engine);
            let ends = carets(&[3, after(original, "çiğ"), original.len()]);
            set.set(ends.clone()).unwrap();

            // Native typing at the document start shifts every caret.
            let buffer = engine.buffer();
            buffer.begin_user_action();
            buffer.insert(&mut buffer.start_iter(), "ö");
            buffer.end_user_action();
            let shifted: Vec<_> = ends.iter().map(|r| r.start + 2..r.end + 2).collect();
            assert_eq!(set.ranges(), shifted);

            // Native undo brings them back; revision checks use the live version.
            assert!(engine.undo());
            assert_eq!(engine.text(), original);
            assert_eq!(set.ranges(), ends);
            let stale = engine.version();
            set.apply(&engine, stale, &CaretEdit::Paste("1\n2\n3".into()))
                .unwrap()
                .unwrap();
            assert_eq!(engine.text(), "abc1\nçiğ2\nşu3");
            assert_eq!(
                set.apply(&engine, stale, &CaretEdit::Backspace),
                Err(CommandError::StaleRevision)
            );
            assert!(engine.undo());
            assert_eq!(engine.text(), original);
            assert!(!engine.undo());

            // A set from another document is refused.
            let other = SourceEngine::new();
            assert_eq!(
                set.apply(&other, other.version(), &CaretEdit::Delete),
                Err(CommandError::WrongDocument)
            );
        });
    }

    #[test]
    fn t032_source_add_and_remove_carets() {
        gtk_thread::run(|| {
            let text = "bir iki üç";
            let engine = SourceEngine::new();
            engine.load(text);
            let set = SourceCarets::new(&engine);
            assert_eq!(set.ranges(), carets(&[0]));
            assert!(!set.is_active());
            set.add(4..4).unwrap();
            set.add(4..4).unwrap();
            assert_eq!(set.ranges(), carets(&[0, 4]));
            let u = at(text, "üç");
            assert_eq!(set.add(u + 1..u + 1), Err(CommandError::InvalidSelection));
            assert_eq!(set.ranges(), carets(&[0, 4]));
            set.add(u..u).unwrap();
            assert_eq!(set.ranges(), carets(&[0, 4, u]));
            assert!(set.remove_at(4));
            assert!(!set.remove_at(99));
            assert_eq!(set.ranges(), carets(&[0, u]));
            assert!(set.remove_at(0));
            assert!(!set.is_active());
            assert_eq!(set.ranges(), carets(&[u]));
            assert!(!set.remove_at(u), "the last caret stays");
            assert_eq!(engine.text(), text);
            assert!(!engine.undo(), "caret changes never touch undo");
        });
    }
}
