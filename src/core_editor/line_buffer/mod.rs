use {
    crate::{
        core_editor::{
            cursor::Cursor,
            cursor_set::{ActiveCursors, CursorSet},
            graphemes::{
                ensure_grapheme_boundary_next, next_grapheme_boundary, prev_grapheme_boundary,
            },
            line,
            transaction::{Edit, OverlapPolicy, PostEditCursor},
            word,
        },
        enums::{Direction, WordEdge, WordKind},
    },
    std::{convert::From, ops::Range},
    unicode_segmentation::UnicodeSegmentation,
};

/// Which slice of emitted cursors a [`PrimaryPolicy`] picks from.
#[cfg(feature = "multicursor")]
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrimaryScope {
    /// Pick from the cursors emitted for the old primary cursor.
    Relative,
    /// Pick from the full list of emitted cursors.
    Global,
}

/// Strategy for choosing a primary cursor index from a candidate slice.
#[cfg(feature = "multicursor")]
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pick {
    First,
    Last,
}

#[cfg(feature = "multicursor")]
impl Pick {
    fn pick(self, cursors: &[Cursor]) -> Option<usize> {
        (!cursors.is_empty()).then(|| match self {
            Self::First => 0,
            Self::Last => cursors.len() - 1,
        })
    }
}

/// Controls how [`LineBuffer::flat_map_cursors`] chooses the new primary cursor.
#[cfg(feature = "multicursor")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PrimaryPolicy {
    pub(crate) scope: PrimaryScope,
    pub(crate) picker: Pick,
}

#[cfg(feature = "multicursor")]
#[allow(dead_code)]
impl PrimaryPolicy {
    pub(crate) const fn relative(picker: Pick) -> Self {
        Self {
            scope: PrimaryScope::Relative,
            picker,
        }
    }

    pub(crate) const fn global(picker: Pick) -> Self {
        Self {
            scope: PrimaryScope::Global,
            picker,
        }
    }
}

/// In memory representation of the entered line(s) including a cursor position to facilitate cursor based editing.
///
/// ## Line-ending contract
///
/// The buffer may contain `\r` — it is **not** guaranteed LF-only. Typing emits
/// `\n`, and the paste and history-recall boundaries normalize CRLF→LF, but
/// other entry points do not: the public `EditCommand::InsertString`, the
/// external-editor (`edit-command-line`) round-trip, and completer-supplied text
/// can all introduce `\r` (e.g. a `\r\n` from a Windows editor). Line, word, and
/// cursor logic therefore treats `\r`/`\r\n` as a terminator throughout (see
/// the `line` and `word` modules and the rest policies). Do not drop those
/// guards on the assumption that the buffer is CR-free.
#[derive(Debug, PartialEq, Eq, Clone, Default)]
pub struct LineBuffer {
    lines: String,
    /// The cursor(s) as (possibly empty) ranges. An empty cursor (anchor == head)
    /// is a plain insertion point; a wider one carries the active selection.
    /// Single source of truth — the old `insertion_point` + `selection_anchor`
    /// pair collapsed into this.
    cursors: ActiveCursors,
}

impl From<&str> for LineBuffer {
    fn from(input: &str) -> Self {
        let mut line_buffer = LineBuffer::new();
        line_buffer.insert_str(input);
        line_buffer
    }
}

impl LineBuffer {
    /// Create a line buffer instance
    pub fn new() -> LineBuffer {
        Self::default()
    }

    /// Check to see if the line buffer is empty
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Check if the line buffer is valid utf-8 and all cursors sit on valid grapheme boundaries
    pub fn is_valid(&self) -> bool {
        if std::str::from_utf8(self.lines.as_bytes()).is_err() {
            return false;
        }
        let is_valid_pos = |pos: usize| {
            self.lines.is_char_boundary(pos)
                && (pos == self.lines.len()
                    || self.lines.grapheme_indices(true).any(|(i, _)| i == pos))
        };
        self.cursors.cursors().iter().all(|c| {
            is_valid_pos(c.head()) && is_valid_pos(c.anchor()) && is_valid_pos(c.caret(&self.lines))
        })
    }

    #[cfg(test)]
    fn assert_valid(&self) {
        assert!(
            std::str::from_utf8(self.lines.as_bytes()).is_ok(),
            "Not valid utf-8"
        );
        let assert_valid_pos = |pos: usize| {
            assert!(
                self.lines.is_char_boundary(pos),
                "Not on valid char boundary"
            );
            assert!(
                self.lines.grapheme_indices(true).any(|(i, _)| i == pos) || pos == self.lines.len(),
                "Not on valid grapheme"
            );
        };
        for c in self.cursors.cursors() {
            assert_valid_pos(c.head());
            assert_valid_pos(c.anchor());
            assert_valid_pos(c.caret(&self.lines));
        }
    }

    /// Gets the current edit position — the caret, i.e. the left edge of the
    /// grapheme the cursor covers. For a point (Between) this equals the head;
    /// for a forward block/selection it is one grapheme inward from the head.
    pub fn insertion_point(&self) -> usize {
        self.cursor().caret(&self.lines)
    }

    /// Sets the current edit position. Does not touch the selection anchor —
    /// use [`clear_selection`](Self::clear_selection) explicitly when needed.
    ///
    /// ## Unicode safety:
    /// Not checked, improper use may cause panics in following operations
    pub fn set_insertion_point(&mut self, offset: usize) {
        self.set_head(offset);
    }

    /// Clamps `pos` to `self.lines.len()`.
    fn clamp_offset(&self, pos: usize) -> usize {
        clamp_offset(&self.lines, pos)
    }

    /// Clamps both endpoints of `c` to `self.lines.len()`.
    fn clamp_cursor(&self, c: Cursor) -> Cursor {
        clamp_cursor(&self.lines, c)
    }

    /// Move the head to `head`, preserving whether a selection is active.
    ///
    /// Mirrors the old bare `self.insertion_point = head` field write, which
    /// left the anchor untouched: a point (no selection) drags its degenerate
    /// anchor along so it stays a point, while an active selection keeps its
    /// anchor fixed. ([`Cursor::move_head`] alone would turn a point into a
    /// spurious selection.)
    fn set_head(&mut self, head: usize) {
        let head = self.clamp_offset(head);
        let cursor = self.cursor().set_head_preserving_point(head);
        self.cursors.set_primary(cursor);
    }

    /// Returns a reference to the underlying cursor set.
    #[allow(dead_code)]
    pub(crate) fn cursors(&self) -> &ActiveCursors {
        &self.cursors
    }

    /// Returns a mutable reference to the underlying cursor set.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn cursors_mut(&mut self) -> &mut ActiveCursors {
        &mut self.cursors
    }

    /// Collapses the cursor set to only the primary cursor.
    pub(crate) fn collapse_to_primary(&mut self) {
        self.cursors.collapse_to_primary();
    }

    /// Removes the cursor at `index`, returning `true` if it was removed.
    /// Returns `false` if only one cursor remains or `index` is out of range.
    #[cfg(feature = "multicursor")]
    pub(crate) fn remove_cursor(&mut self, index: usize) -> bool {
        self.cursors.remove(index).is_ok()
    }

    /// Rotates which cursor is primary in the given direction.
    #[cfg(feature = "multicursor")]
    pub(crate) fn cycle_primary(&mut self, direction: Direction) {
        match direction {
            Direction::Forward => self.cursors.cycle_primary_forward(),
            Direction::Backward => self.cursors.cycle_primary_backward(),
        }
    }

    /// Replaces the cursor set with `cursors` and `primary` index, clamping
    /// every cursor to the current buffer bounds and normalizing/merging overlaps.
    /// No-op if `cursors` is empty.
    #[cfg(feature = "multicursor")]
    pub(crate) fn replace_cursors(&mut self, mut cursors: Vec<Cursor>, primary: usize) {
        if cursors.is_empty() {
            return;
        }
        let buf = self.lines.as_str();
        for c in &mut cursors {
            *c = clamp_cursor(buf, *c);
            debug_assert!(
                buf.is_char_boundary(c.anchor()) && buf.is_char_boundary(c.head()),
                "replace_cursors produced non-char-boundary cursor {c:?}"
            );
        }
        let primary = primary.min(cursors.len() - 1);
        self.cursors.replace(cursors, primary);
    }

    /// Replaces each cursor with 0, 1, or many cursors pushed into `out`, then
    /// chooses the new primary according to `policy` (falling back to index 0
    /// if the policy yields `None`). Leaves the cursor set unchanged if nothing
    /// is emitted overall.
    #[cfg(feature = "multicursor")]
    pub(crate) fn flat_map_cursors(
        &mut self,
        policy: PrimaryPolicy,
        mut f: impl FnMut(&str, Cursor, &mut Vec<Cursor>),
    ) {
        let primary_idx = self.cursors.primary_index();
        let mut out = Vec::with_capacity(self.cursors.len());
        let mut from_primary = 0..0;
        {
            let buf = self.lines.as_str();
            for (i, &c) in self.cursors.cursors().iter().enumerate() {
                let before = out.len();
                f(buf, c, &mut out);
                if i == primary_idx {
                    from_primary = before..out.len();
                }
            }
        }
        if out.is_empty() {
            return;
        }
        let (base, slice) = match policy.scope {
            PrimaryScope::Relative => (from_primary.start, &out[from_primary]),
            PrimaryScope::Global => (0, out.as_slice()),
        };
        let primary = policy.picker.pick(slice).map_or(0, |i| base + i);
        self.replace_cursors(out, primary);
    }

    /// Transforms every cursor in the cursor set using read-only access to the
    /// buffer text, normalizing and merging any colliding cursors.
    pub(crate) fn map_cursors(&mut self, mut f: impl FnMut(&str, Cursor) -> Cursor) {
        let buf = self.lines.as_str();
        self.cursors.map_all(|c| {
            let next = f(buf, c);
            debug_assert!(
                next.anchor() <= buf.len() && next.head() <= buf.len(),
                "map_cursors produced out-of-bounds cursor {next:?} for len {}",
                buf.len()
            );
            let clamped = clamp_cursor(buf, next);
            debug_assert!(
                buf.is_char_boundary(clamped.anchor()) && buf.is_char_boundary(clamped.head()),
                "map_cursors produced non-char-boundary cursor {clamped:?}"
            );
            clamped
        });
    }

    /// Replaces the entire buffer string and remaps every cursor in place,
    /// preserving primary tracking and normalizing/merging colliding cursors.
    pub(crate) fn replace_buffer_and_map_cursors(
        &mut self,
        new_buf: String,
        mut f: impl FnMut(Cursor) -> Cursor,
    ) {
        self.lines = new_buf;
        let buf = self.lines.as_str();
        self.cursors.map_all(|c| {
            let next = f(c);
            debug_assert!(
                next.anchor() <= buf.len() && next.head() <= buf.len(),
                "replace_buffer_and_map_cursors produced out-of-bounds cursor {next:?} for len {}",
                buf.len()
            );
            let clamped = clamp_cursor(buf, next);
            debug_assert!(
                buf.is_char_boundary(clamped.anchor()) && buf.is_char_boundary(clamped.head()),
                "replace_buffer_and_map_cursors produced non-char-boundary cursor {clamped:?}"
            );
            clamped
        });
    }

    /// Applies one atomic buffer edit per cursor in the cursor set.
    pub(crate) fn edit_cursors<'a>(
        &mut self,
        policy: OverlapPolicy,
        make_edit: impl FnMut(&str, Cursor) -> Edit<'a>,
    ) {
        self.cursors
            .edit_with(&mut self.lines, policy, make_edit)
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Applies one atomic buffer edit per cursor, passing each cursor's 0-based
    /// index in sorted cursor order.
    pub(crate) fn edit_cursors_indexed<'a>(
        &mut self,
        policy: OverlapPolicy,
        mut make_edit: impl FnMut(usize, &str, Cursor) -> Edit<'a>,
    ) {
        let mut idx = 0;
        self.edit_cursors(policy, |buf, cursor| {
            let edit = make_edit(idx, buf, cursor);
            idx += 1;
            edit
        });
    }

    /// Deletes one range per cursor, coalescing overlapping deletions.
    pub(crate) fn delete_cursors(&mut self, mut range: impl FnMut(&str, Cursor) -> Range<usize>) {
        self.edit_cursors(OverlapPolicy::Coalesce, |buf, cursor| {
            Edit::delete(range(buf, cursor))
        });
    }

    /// Replaces the grapheme at each cursor with `change` of it and advances past it.
    fn map_current_grapheme(&mut self, mut change: impl FnMut(&str) -> String) {
        self.edit_cursors(OverlapPolicy::Coalesce, |buf, cursor| {
            let start = cursor.caret(buf);
            let end = next_grapheme_boundary(buf, cursor.head());
            if end > start {
                Edit::replace(start..end, change(&buf[start..end]), PostEditCursor::End)
            } else {
                Edit::noop(start)
            }
        });
    }

    /// Returns the cursor as a [`Cursor`] (anchor + head), reflecting any
    /// active selection.
    pub(crate) fn cursor(&self) -> Cursor {
        self.cursors.primary()
    }

    /// Sets the cursor to the given [`Cursor`]. An empty cursor (anchor == head)
    /// is a plain insertion point; a non-empty cursor carries a selection.
    ///
    /// ## Unicode safety:
    /// Not checked, improper use may cause panics in following operations
    pub(crate) fn set_cursor(&mut self, cursor: Cursor) {
        let cursor = self.clamp_cursor(cursor);
        self.cursors.set_primary(cursor);
    }

    /// The current selection anchor, if any. `Some(pos)` while a selection is
    /// active; `None` otherwise.
    pub fn selection_anchor(&self) -> Option<usize> {
        (!self.cursor().is_empty()).then(|| self.cursor().anchor())
    }

    /// Sets the selection anchor without moving the cursor head.
    pub fn set_selection_anchor(&mut self, anchor: Option<usize>) {
        let head = self.cursor().head();
        let cursor = match anchor {
            Some(anchor) => Cursor::new(self.clamp_offset(anchor), head),
            None => Cursor::point(head),
        };
        self.cursors.set_primary(cursor);
    }

    /// Clears any active selection. The cursor head is unchanged.
    pub fn clear_selection(&mut self) {
        self.cursors.map_all(|c| Cursor::point(c.head()));
    }

    /// The selected byte range, ascending, or `None` for a point cursor.
    pub(crate) fn get_selection(&self) -> Option<(usize, usize)> {
        // `None` exactly when the cursor is empty (head == anchor): with the
        // collapsed `Cursor` storage, `selection_anchor()` is derived from
        // `!is_empty()`, so an anchor on the head is simply no selection.
        self.selection_anchor()?;
        let cursor = self.cursor();

        // Inclusivity is geometric (widened by put_cursor).
        Some((cursor.start(), cursor.end()))
    }

    /// Deletes the selected text, if any, and leaves a point cursor where it was.
    pub(crate) fn delete_selection(&mut self) {
        self.edit_cursors(OverlapPolicy::Reject, |_, c| {
            if c.is_empty() {
                Edit::noop(c.head())
            } else {
                Edit::delete(c.to_range())
            }
        });
    }

    /// Moves the cursor head to `pos`. If `select` is true, preserves any
    /// existing selection anchor (or plants one at the current head if none
    /// exists). If `select` is false, clears the selection.
    ///
    /// ## Unicode safety:
    /// Not checked, improper use may cause panics in following operations
    pub fn move_head(&mut self, pos: usize, select: bool) {
        let pos = self.clamp_offset(pos);
        // `select` on a point uses `move_head`, which plants the anchor at the
        // old head (the degenerate anchor) and so opens a selection — exactly
        // the old "plant anchor at insertion_point if none" behavior.
        let cursor = if select {
            self.cursor().move_head(pos)
        } else {
            Cursor::point(pos)
        };
        self.cursors.set_primary(cursor);
    }

    /// Output the current line in the multiline buffer
    pub fn get_buffer(&self) -> &str {
        &self.lines
    }

    /// Set to a single line of `buffer` and reset the `InsertionPoint` cursor to the end
    pub fn set_buffer(&mut self, buffer: String) {
        self.lines = buffer;
        self.cursors.collapse_to_primary();
        self.cursors.set_primary(Cursor::point(self.lines.len()));
    }

    /// Calculates the current the user is on
    ///
    /// Zero-based index
    pub fn line(&self) -> usize {
        self.lines[..self.cursor().head()].matches('\n').count()
    }

    /// Calculates the grapheme index in the line the cursor head is on.
    ///
    /// Zero-based index
    pub fn col(&self) -> usize {
        self.lines[self.line_start_index()..self.cursor().head()]
            .grapheme_indices(true)
            .count()
    }

    /// Counts the number of lines in the buffer
    pub fn num_lines(&self) -> usize {
        self.lines.split('\n').count()
    }

    /// Checks to see if the buffer ends with a given character
    pub fn ends_with(&self, c: char) -> bool {
        self.lines.ends_with(c)
    }

    /// Reset the insertion point to the start of the buffer
    pub fn move_to_start(&mut self) {
        self.cursors.map_all(|c| c.set_head_preserving_point(0));
    }

    /// Byte offset of the first character on the line containing the cursor.
    ///
    /// Returns 0 for the first line. Pure accessor — does not mutate state.
    pub fn line_start_index(&self) -> usize {
        line::start_of_line(&self.lines, self.cursor().head())
    }

    /// Move the cursor before the first character of the line
    pub fn move_to_line_start(&mut self) {
        self.map_cursors(|buf, c| c.set_head_preserving_point(line::start_of_line(buf, c.head())));
    }

    /// Byte offset of the first non-whitespace character on the line
    /// containing the cursor. If the line is entirely blank, returns the
    /// position of its terminating `\n`; if no further non-whitespace or
    /// newline exists, returns the buffer length. Pure accessor — does not
    /// mutate state.
    pub fn line_non_blank_start_index(&self) -> usize {
        line::non_blank_start_or_eol(&self.lines, self.cursor().head())
    }

    /// Move the cursor before the first non whitespace character of the line
    pub fn move_to_line_non_blank_start(&mut self) {
        self.map_cursors(|buf, c| {
            c.set_head_preserving_point(line::non_blank_start_or_eol(buf, c.head()))
        });
    }

    /// Move cursor position to the end of the line
    ///
    /// Insertion will append to the line.
    /// Cursor on top of the potential `\n` or `\r` of `\r\n`
    pub fn move_to_line_end(&mut self) {
        self.map_cursors(|buf, c| c.set_head_preserving_point(line::end_of_line(buf, c.head())));
    }

    /// Set the insertion point *behind* the last character.
    pub fn move_to_end(&mut self) {
        let len = self.lines.len();
        self.cursors.map_all(|c| c.set_head_preserving_point(len));
    }

    /// Get the length of the buffer
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// Returns where the current line terminates
    ///
    /// Either:
    /// - end of buffer (`len()`)
    /// - `\n` or `\r\n` (on the first byte)
    pub fn find_current_line_end(&self) -> usize {
        line::end_of_line(&self.lines, self.cursor().head())
    }

    /// Cursor position *behind* the next unicode grapheme to the right
    pub fn grapheme_right_index(&self) -> usize {
        self.grapheme_right_index_from_pos(self.cursor().head())
    }

    /// Cursor position *in front of* the next unicode grapheme to the left
    pub fn grapheme_left_index(&self) -> usize {
        self.grapheme_left_index_from_pos(self.cursor().head())
    }

    /// Cursor position *behind* the next unicode grapheme to the right from the given position
    pub fn grapheme_right_index_from_pos(&self, pos: usize) -> usize {
        next_grapheme_boundary(&self.lines, pos)
    }

    /// Cursor position *behind* the previous unicode grapheme to the left from the given position
    pub(crate) fn grapheme_left_index_from_pos(&self, pos: usize) -> usize {
        prev_grapheme_boundary(&self.lines, pos)
    }

    /// Returns the range of consecutive whitespace characters that includes
    /// the cursor position. If cursor is at the end of trailing whitespace, includes
    /// that trailing block. Return None if no surrounding whitespace.
    #[allow(dead_code)]
    pub(crate) fn current_whitespace_range(&self) -> Option<Range<usize>> {
        current_whitespace_range_at(&self.lines, self.cursor().head())
    }

    /// Move cursor position *behind* the next unicode grapheme to the right
    pub fn move_right(&mut self) {
        self.map_cursors(|buf, c| {
            c.set_head_preserving_point(next_grapheme_boundary(buf, c.head()))
        });
    }

    /// Move cursor position *in front of* the next unicode grapheme to the left
    pub fn move_left(&mut self) {
        self.map_cursors(|buf, c| {
            c.set_head_preserving_point(prev_grapheme_boundary(buf, c.head()))
        });
    }

    /// Insert a single character at the insertion point and move right
    pub fn insert_char(&mut self, c: char) {
        let mut encoded = [0u8; 4];
        let s: &str = c.encode_utf8(&mut encoded);
        self.edit_cursors(OverlapPolicy::Reject, |_, cursor| {
            Edit::insert(cursor.head(), s)
        });
        // Snap past any grapheme cluster formed with the following code point
        // (e.g., inserting `\r` before `\n` or a base char before a combining mark).
        self.map_cursors(|buf, cursor| {
            Cursor::point(ensure_grapheme_boundary_next(buf, cursor.head()))
        });
    }

    /// Insert `&str` at the cursor position in the current line.
    ///
    /// Sets cursor to end of inserted string
    ///
    /// ## Unicode safety:
    /// Does not validate the incoming string or the current cursor position
    pub fn insert_str(&mut self, string: &str) {
        self.edit_cursors(OverlapPolicy::Reject, |buf, cursor| {
            Edit::insert(cursor.caret(buf), string)
        });
    }

    /// Inserts a newline character (`'\n'`) into the buffer at the current
    /// insertion point.
    ///
    /// Only LF is inserted regardless of platform. The painter's writer
    /// turns LF into CRLF as it writes to the terminal in raw mode.
    pub fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    /// Empty buffer and reset cursor
    pub fn clear(&mut self) {
        self.lines = String::new();
        self.cursors.collapse_to_primary();
        self.cursors.set_primary(Cursor::point(0));
    }

    /// Clear everything beginning at the cursor to the right/end.
    /// Keeps the cursor at the end.
    pub fn clear_to_end(&mut self) {
        // Truncate at the caret (the visible edit position), not the head: the
        // callers (`cut_from_end`) copy the slice from `insertion_point()`, so a
        // Block/selection cursor (head past the caret) would otherwise leave the
        // covered grapheme behind while reporting it as cut.
        self.delete_cursors(|buf, cursor| cursor.caret(buf)..buf.len());
    }

    /// Clear beginning at the cursor up to the end of the line.
    /// Newline character at the end remains.
    pub fn clear_to_line_end(&mut self) {
        // Caret-anchored to match the slice `cut_to_line_end` copies; see
        // `clear_to_end`.
        self.delete_cursors(|buf, cursor| {
            let pos = cursor.caret(buf);
            let end = line::end_of_line(buf, cursor.head());
            pos..end.max(pos)
        });
    }

    /// Clear from the start of the buffer to the cursor.
    /// Keeps the cursor at the beginning of the line/buffer.
    pub fn clear_to_insertion_point(&mut self) {
        self.delete_cursors(|_, cursor| 0..cursor.head());
    }

    /// Clear all contents between `start` and `end` and change insertion point if necessary.
    ///
    /// If a cursor endpoint is located between `start` and `end` it is adjusted to `start`.
    /// If a cursor endpoint is located after `end` it is adjusted to stay at its current char boundary.
    pub fn clear_range_safe(&mut self, range: Range<usize>) {
        let (start, end) = if range.start > range.end {
            (range.end, range.start)
        } else {
            (range.start, range.end)
        };
        let removed = end - start;
        let adjust = |pos: usize| {
            if pos <= start {
                pos
            } else if pos < end {
                start
            } else {
                pos - removed
            }
        };
        self.cursors
            .map_all(|c| Cursor::new(adjust(c.anchor()), adjust(c.head())));
        self.clear_range(start..end);
    }

    /// Clear text covered by `range` in the current line
    ///
    /// Safety: Does not change the insertion point/offset and is thus not unicode safe!
    pub(crate) fn clear_range<R>(&mut self, range: R)
    where
        R: std::ops::RangeBounds<usize>,
    {
        self.replace_range(range, "");
    }

    /// Substitute text covered by `range` in the current line
    ///
    /// Safety: Does not change the insertion point/offset and is thus not unicode safe!
    pub fn replace_range<R>(&mut self, range: R, replace_with: &str)
    where
        R: std::ops::RangeBounds<usize>,
    {
        self.lines.replace_range(range, replace_with);
    }

    /// Checks to see if the current edit position is pointing to whitespace
    pub fn on_whitespace(&self) -> bool {
        on_whitespace_at(&self.lines, self.cursor().head())
    }

    /// Get the grapheme immediately to the right of the cursor, if any
    pub fn grapheme_right(&self) -> &str {
        &self.lines[self.cursor().head()..self.grapheme_right_index()]
    }

    /// Get the grapheme immediately to the left of the cursor, if any
    pub fn grapheme_left(&self) -> &str {
        &self.lines[self.grapheme_left_index()..self.cursor().head()]
    }

    /// Gets the range of the word the current edit position is pointing to
    pub fn current_word_range(&self) -> Range<usize> {
        word::current_word_range(&self.lines, self.cursor().head())
    }

    /// Range over the current line (the one the cursor head is on).
    pub fn current_line_range(&self) -> Range<usize> {
        line::line_range(&self.lines, self.cursor().head())
    }

    /// Replaces the whole word under the cursor with `change` of it and moves
    /// the insertion point past it.
    fn map_current_word(&mut self, mut change: impl FnMut(&str) -> String) {
        self.edit_cursors(OverlapPolicy::Coalesce, |buf, cursor| {
            let range = word::current_word_range(buf, cursor.head());
            Edit::replace(range.clone(), change(&buf[range]), PostEditCursor::End)
        });
    }

    /// Uppercases the current word
    pub fn uppercase_word(&mut self) {
        self.map_current_word(str::to_uppercase);
    }

    /// Lowercases the current word
    pub fn lowercase_word(&mut self) {
        self.map_current_word(str::to_lowercase);
    }

    /// Capitalizes the current word: upper cases its first character and
    /// lower cases the rest. Like [`Self::uppercase_word`] it acts on the
    /// whole word under the cursor and moves the insertion point past it.
    pub fn capitalize_word(&mut self) {
        self.map_current_word(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => {
                    first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
                }
                None => String::new(),
            }
        });
    }

    /// Switches the ASCII case of the current char
    pub fn switchcase_char(&mut self) {
        self.map_current_grapheme(|grapheme| {
            grapheme
                .chars()
                .map(|c| {
                    if c.is_ascii_uppercase() {
                        c.to_ascii_lowercase()
                    } else {
                        c.to_ascii_uppercase()
                    }
                })
                .collect()
        });
    }

    /// Capitalize the character at insertion point (or the first character
    /// following the whitespace at the insertion point) and move the insertion
    /// point right one grapheme.
    pub fn capitalize_char(&mut self) {
        self.map_cursors(|buf, cursor| {
            if on_whitespace_at(buf, cursor.head()) {
                let end = word::locate_word(
                    buf,
                    cursor.head(),
                    WordKind::Unicode,
                    WordEdge::End,
                    Direction::Forward,
                );
                let start = word::locate_word(
                    buf,
                    end,
                    WordKind::Unicode,
                    WordEdge::Start,
                    Direction::Backward,
                );
                cursor.set_head_preserving_point(start)
            } else {
                cursor
            }
        });
        self.map_current_grapheme(str::to_uppercase);
    }

    /// Deletes on grapheme to the left
    pub fn delete_left_grapheme(&mut self) {
        self.delete_cursors(|buf, cursor| {
            let pos = cursor.caret(buf);
            prev_grapheme_boundary(buf, cursor.head()).min(pos)..pos
        });
    }

    /// Deletes one grapheme to the right
    pub fn delete_right_grapheme(&mut self) {
        self.delete_cursors(|buf, cursor| {
            let pos = cursor.caret(buf);
            pos..next_grapheme_boundary(buf, cursor.head()).max(pos)
        });
    }

    /// Deletes one word to the left
    pub fn delete_word_left(&mut self) {
        self.delete_cursors(|buf, cursor| {
            let pos = cursor.caret(buf);
            let left = word::locate_word(
                buf,
                cursor.head(),
                WordKind::Unicode,
                WordEdge::Start,
                Direction::Backward,
            );
            left.min(pos)..pos
        });
    }

    /// Deletes one word to the right
    pub fn delete_word_right(&mut self) {
        self.delete_cursors(|buf, cursor| {
            let pos = cursor.caret(buf);
            let right = word::locate_word(
                buf,
                cursor.head(),
                WordKind::Unicode,
                WordEdge::End,
                Direction::Forward,
            );
            pos..right.max(pos)
        });
    }

    /// Swaps current word with word on right
    pub fn swap_words(&mut self) {
        self.edit_cursors(OverlapPolicy::Coalesce, |buf, cursor| {
            let word_1_range = word::current_word_range(buf, cursor.head());
            let after_word_1 = word::locate_word(
                buf,
                cursor.head(),
                WordKind::Unicode,
                WordEdge::End,
                Direction::Forward,
            );
            let word_2_range = word::current_word_range(buf, after_word_1);

            if word_1_range != word_2_range && word_1_range.end <= word_2_range.start {
                let mut swapped = String::with_capacity(word_2_range.end - word_1_range.start);
                swapped.push_str(&buf[word_2_range.clone()]);
                swapped.push_str(&buf[word_1_range.end..word_2_range.start]);
                swapped.push_str(&buf[word_1_range.clone()]);
                Edit::replace(
                    word_1_range.start..word_2_range.end,
                    swapped,
                    PostEditCursor::Start,
                )
            } else {
                Edit::noop(after_word_1)
            }
        });
    }

    /// Swaps current grapheme with grapheme on right
    pub fn swap_graphemes(&mut self) {
        self.map_cursors(|buf, cursor| {
            let initial_offset = cursor.caret(buf);
            if initial_offset == 0 {
                cursor.set_head_preserving_point(next_grapheme_boundary(buf, cursor.head()))
            } else if initial_offset == buf.len() {
                cursor.set_head_preserving_point(prev_grapheme_boundary(buf, cursor.head()))
            } else {
                cursor
            }
        });
        self.edit_cursors(OverlapPolicy::Coalesce, |buf, cursor| {
            let updated_offset = cursor.caret(buf);
            let grapheme_1_start = prev_grapheme_boundary(buf, cursor.head());
            let grapheme_2_end = next_grapheme_boundary(buf, cursor.head());

            if grapheme_1_start < updated_offset && grapheme_2_end > updated_offset {
                let mut swapped = String::with_capacity(grapheme_2_end - grapheme_1_start);
                swapped.push_str(&buf[updated_offset..grapheme_2_end]);
                swapped.push_str(&buf[grapheme_1_start..updated_offset]);
                Edit::replace(
                    grapheme_1_start..grapheme_2_end,
                    swapped,
                    PostEditCursor::End,
                )
            } else {
                Edit::noop(updated_offset)
            }
        });
    }

    /// Moves one line up, preserving the caret's column.
    pub fn move_line_up(&mut self) {
        self.map_cursors(|buf, c| match line::line_up_target(buf, c.caret(buf)) {
            Some(target) => c.set_head_preserving_point(target),
            None => c,
        });
    }

    /// Moves one line down, preserving the caret's column.
    pub fn move_line_down(&mut self) {
        self.map_cursors(|buf, c| match line::line_down_target(buf, c.caret(buf)) {
            Some(target) => c.set_head_preserving_point(target),
            None => c,
        });
    }

    /// Checks to see if the cursor is on the first line of the buffer
    pub fn is_cursor_at_first_line(&self) -> bool {
        line::is_at_first_line(&self.lines, self.insertion_point())
    }

    /// Checks to see if the cursor is on the last line of the buffer
    pub fn is_cursor_at_last_line(&self) -> bool {
        line::is_at_last_line(&self.lines, self.insertion_point())
    }

    /// Finds index for the first occurrence of a char to the right of offset
    pub fn find_char_right(&self, c: char, current_line: bool) -> Option<usize> {
        find_char_right_at(&self.lines, self.cursor().head(), c, current_line)
    }

    /// Finds index for the first occurrence of a char to the left of offset
    pub fn find_char_left(&self, c: char, current_line: bool) -> Option<usize> {
        find_char_left_at(&self.lines, self.cursor(), c, current_line)
    }

    /// Moves the insertion point until the next char to the right
    pub fn move_right_until(&mut self, c: char, current_line: bool) -> usize {
        self.map_cursors(|buf, cursor| {
            match find_char_right_at(buf, cursor.head(), c, current_line) {
                Some(index) => cursor.set_head_preserving_point(index),
                None => cursor,
            }
        });

        self.cursor().head()
    }

    /// Moves the insertion point before the next char to the right
    pub fn move_right_before(&mut self, c: char, current_line: bool) -> usize {
        self.map_cursors(|buf, cursor| {
            match find_char_right_at(buf, cursor.head(), c, current_line) {
                Some(index) => cursor.set_head_preserving_point(prev_grapheme_boundary(buf, index)),
                None => cursor,
            }
        });

        self.cursor().head()
    }

    /// Moves the insertion point until the next char to the left of offset
    pub fn move_left_until(&mut self, c: char, current_line: bool) -> usize {
        self.map_cursors(
            |buf, cursor| match find_char_left_at(buf, cursor, c, current_line) {
                Some(index) => cursor.set_head_preserving_point(index),
                None => cursor,
            },
        );

        self.cursor().head()
    }

    /// Moves the insertion point before the next char to the left of offset
    pub fn move_left_before(&mut self, c: char, current_line: bool) -> usize {
        self.map_cursors(
            |buf, cursor| match find_char_left_at(buf, cursor, c, current_line) {
                Some(index) => cursor.set_head_preserving_point(index + c.len_utf8()),
                None => cursor,
            },
        );

        self.cursor().head()
    }

    /// Deletes until first character to the right of offset
    pub fn delete_right_until_char(&mut self, c: char, current_line: bool) {
        self.delete_cursors(|buf, cursor| {
            let pos = cursor.caret(buf);
            match find_char_right_at(buf, cursor.head(), c, current_line) {
                Some(index) => pos..(index + c.len_utf8()),
                None => pos..pos,
            }
        });
    }

    /// Deletes before first character to the right of offset
    pub fn delete_right_before_char(&mut self, c: char, current_line: bool) {
        self.delete_cursors(|buf, cursor| {
            let pos = cursor.caret(buf);
            match find_char_right_at(buf, cursor.head(), c, current_line) {
                Some(index) => pos..index,
                None => pos..pos,
            }
        });
    }

    /// Deletes until first character to the left of offset
    pub fn delete_left_until_char(&mut self, c: char, current_line: bool) {
        self.delete_cursors(|buf, cursor| {
            let pos = cursor.caret(buf);
            match find_char_left_at(buf, cursor, c, current_line) {
                Some(index) => index..pos,
                None => pos..pos,
            }
        });
    }

    /// Deletes before first character to the left of offset
    pub fn delete_left_before_char(&mut self, c: char, current_line: bool) {
        self.delete_cursors(|buf, cursor| {
            let pos = cursor.caret(buf);
            match find_char_left_at(buf, cursor, c, current_line) {
                Some(index) => (index + c.len_utf8())..pos,
                None => pos..pos,
            }
        });
    }

    /// Returns `Some(Range<usize>)` for the range inside the surrounding
    /// `open_char` and `close_char`, or `None` if no pair is found.
    ///
    /// If cursor is positioned just before an opening character, treat it as
    /// being "inside" that pair.
    ///
    /// For symmetric characters (e.g. quotes), the search is restricted to the current line only.
    /// For asymmetric characters (e.g. brackets), the search spans the entire buffer.
    #[allow(dead_code)]
    pub(crate) fn range_inside_current_pair(
        &self,
        open_char: char,
        close_char: char,
    ) -> Option<Range<usize>> {
        range_inside_current_pair_at(&self.lines, self.cursor().head(), open_char, close_char)
    }

    /// Returns `Some(Range<usize>)` for the range inside the next pair
    /// or `None` if no pair is found
    ///
    /// Search forward from the cursor to find the next occurrence of `open_char`
    /// (including char at cursors current position), then finds its matching
    /// `close_char` and returns the range of text inside those characters.
    /// Note the end of Range is exclusive so the end of the range returned so
    /// the end of the range is index of final char + 1.
    ///
    /// For symmetric characters (e.g. quotes), the search is restricted to the current line only.
    /// For asymmetric characters (e.g. brackets), the search spans the entire buffer.
    #[allow(dead_code)]
    pub(crate) fn range_inside_next_pair(
        &self,
        open_char: char,
        close_char: char,
    ) -> Option<Range<usize>> {
        range_inside_next_pair_at(&self.lines, self.cursor().head(), open_char, close_char)
    }

    /// Returns `Some(Range<usize>)` for the range inside pair in `pair_group`
    /// at cursor position including pair of character at current cursor position,
    /// or `None` if cursor is not inside or at a pair included in `pair_group`.
    ///
    /// If the opening and closing char in the pair are equal then search is
    /// restricted to the current line.
    ///
    /// If multiple pair types are found in the buffer or line, return the innermost
    /// pair that surrounds the cursor. Handles empty quotes as zero-length ranges inside quote.
    #[allow(dead_code)]
    pub(crate) fn range_inside_current_pair_in_group(
        &self,
        matching_pair_group: &[(char, char)],
    ) -> Option<Range<usize>> {
        range_inside_current_pair_in_group_at(
            &self.lines,
            self.cursor().head(),
            matching_pair_group,
        )
    }

    /// Returns `Some(Range<usize>)` for the range inside the next pair in `pair_group`
    /// or `None` if cursor is not inside a pair included in `pair_group`.
    ///
    /// If the opening and closing char in the pair are equal then search is
    /// restricted to the current line.
    ///
    /// If multiple pair types are found in the buffer or line, return the innermost
    /// pair that surrounds the cursor. Handles empty pairs as zero-length ranges
    /// inside pair (this enables caller to still get the location of the pair).
    #[allow(dead_code)]
    pub(crate) fn range_inside_next_pair_in_group(
        &self,
        matching_pair_group: &[(char, char)],
    ) -> Option<Range<usize>> {
        range_inside_next_pair_in_group_at(&self.lines, self.cursor().head(), matching_pair_group)
    }

    /// Get the range of the current big word (WORD) at cursor position
    #[allow(dead_code)]
    pub(crate) fn current_big_word_range(&self) -> Range<usize> {
        current_big_word_range_at(&self.lines, self.cursor().head())
    }

    /// Return range of `range` expanded with neighbouring whitespace for "around" operations
    /// Prioritizes whitespace after the word, falls back to whitespace before if none after
    #[allow(dead_code)]
    pub(crate) fn expand_range_with_whitespace(&self, range: Range<usize>) -> Range<usize> {
        expand_range_with_whitespace_at(&self.lines, range)
    }
}

fn clamp_offset(buf: &str, pos: usize) -> usize {
    pos.min(buf.len())
}

fn clamp_cursor(buf: &str, c: Cursor) -> Cursor {
    Cursor::new(clamp_offset(buf, c.anchor()), clamp_offset(buf, c.head()))
}

fn on_whitespace_at(buf: &str, pos: usize) -> bool {
    buf[pos..]
        .chars()
        .next()
        .map(char::is_whitespace)
        .unwrap_or(false)
}

pub(crate) fn current_whitespace_range_at(buf: &str, pos: usize) -> Option<Range<usize>> {
    let range_start = prev_non_whitespace_index(buf, pos);
    if on_whitespace_at(buf, pos) {
        let range_end = next_non_whitespace_index(buf, pos);
        Some(range_start..range_end)
    } else if !buf.is_empty()
        && pos == buf.len()
        && buf.chars().last().is_some_and(char::is_whitespace)
    {
        Some(range_start..pos)
    } else {
        None
    }
}

pub(crate) fn current_big_word_range_at(buf: &str, pos: usize) -> Range<usize> {
    let end = word::locate_word(
        buf,
        pos,
        WordKind::LongWord,
        WordEdge::End,
        Direction::Forward,
    );

    let mut left_index = 0;
    for (i, ch) in buf[..end].char_indices().rev() {
        if ch.is_whitespace() {
            left_index = i + ch.len_utf8();
            break;
        }
    }
    left_index..end
}

pub(crate) fn expand_range_with_whitespace_at(buf: &str, range: Range<usize>) -> Range<usize> {
    let end = next_non_whitespace_index(buf, range.end);
    let start = if end == range.end {
        prev_non_whitespace_index(buf, range.start)
    } else {
        range.start
    };
    start..end
}

fn next_non_whitespace_index(buf: &str, pos: usize) -> usize {
    buf[pos..]
        .char_indices()
        .find(|(_, ch)| !ch.is_whitespace())
        .map_or(buf.len(), |(i, _)| pos + i)
}

fn prev_non_whitespace_index(buf: &str, pos: usize) -> usize {
    buf[..pos]
        .char_indices()
        .rev()
        .find(|(_, ch)| !ch.is_whitespace())
        .map_or(0, |(i, ch)| i + ch.len_utf8())
}

fn range_inside_current_pair_at(
    buf: &str,
    pos: usize,
    open_char: char,
    close_char: char,
) -> Option<Range<usize>> {
    let only_search_current_line = open_char == close_char;
    let find_at = |p| {
        range_between_matching_pair_at_pos(buf, p, only_search_current_line, open_char, close_char)
    };

    find_at(pos).or_else(|| {
        let next = next_grapheme_boundary(buf, pos);
        buf[pos..next]
            .starts_with(open_char)
            .then(|| find_at(next))
            .flatten()
    })
}

fn range_inside_next_pair_at(
    buf: &str,
    pos: usize,
    open_char: char,
    close_char: char,
) -> Option<Range<usize>> {
    let only_search_current_line = open_char == close_char;
    let next = next_grapheme_boundary(buf, pos);
    let open_pair_index = if buf[pos..next].starts_with(open_char) {
        pos
    } else {
        find_char_right_at(buf, pos, open_char, only_search_current_line)?
    };

    range_between_matching_pair_at_pos(
        buf,
        next_grapheme_boundary(buf, open_pair_index),
        only_search_current_line,
        open_char,
        close_char,
    )
}

fn range_between_matching_pair_at_pos(
    buf: &str,
    position: usize,
    only_search_current_line: bool,
    open_char: char,
    close_char: char,
) -> Option<Range<usize>> {
    let search_range = if only_search_current_line {
        line::line_range(buf, position)
    } else {
        0..buf.len()
    };

    let after_cursor = &buf[position..search_range.end];
    let close_pair_index_after_cursor =
        find_index_of_matching_pair(after_cursor, open_char, close_char, false)?;
    let close_char_index_in_buffer = position + close_pair_index_after_cursor;

    let start_to_close_char = &buf[search_range.start..close_char_index_in_buffer];

    find_index_of_matching_pair(start_to_close_char, open_char, close_char, true).map(
        |open_char_index_from_start| {
            let open_char_index_in_buffer = search_range.start + open_char_index_from_start;
            (open_char_index_in_buffer + open_char.len_utf8())..close_char_index_in_buffer
        },
    )
}

fn find_index_of_matching_pair(
    slice: &str,
    open_char: char,
    close_char: char,
    search_backwards: bool,
) -> Option<usize> {
    let mut depth = 0;
    let mut graphemes: Vec<(usize, &str)> = slice.grapheme_indices(true).collect();

    if search_backwards {
        graphemes.reverse();
    }

    let (target, increment) = if search_backwards {
        (open_char, close_char)
    } else {
        (close_char, open_char)
    };

    for (index, grapheme) in graphemes {
        if let Some(ch) = grapheme.chars().next() {
            if ch == target {
                if depth == 0 {
                    return Some(index);
                }
                depth -= 1;
            } else if ch == increment && index > 0 {
                depth += 1;
            }
        }
    }
    None
}

pub(crate) fn range_inside_current_pair_in_group_at(
    buf: &str,
    pos: usize,
    matching_pair_group: &[(char, char)],
) -> Option<Range<usize>> {
    matching_pair_group
        .iter()
        .filter_map(|(open_char, close_char)| {
            range_inside_current_pair_at(buf, pos, *open_char, *close_char)
        })
        .min_by_key(|range| range.len())
}

pub(crate) fn range_inside_next_pair_in_group_at(
    buf: &str,
    pos: usize,
    matching_pair_group: &[(char, char)],
) -> Option<Range<usize>> {
    matching_pair_group
        .iter()
        .filter_map(|(open_char, close_char)| {
            range_inside_next_pair_at(buf, pos, *open_char, *close_char)
        })
        .min_by_key(|range| range.start)
}

pub(crate) fn find_char_right_at(
    buf: &str,
    head: usize,
    c: char,
    current_line: bool,
) -> Option<usize> {
    let char_offset = next_grapheme_boundary(buf, head);
    let range = if current_line {
        char_offset..line::line_range(buf, head).end
    } else {
        char_offset..buf.len()
    };
    buf[range].find(c).map(|index| index + char_offset)
}

pub(crate) fn find_char_left_at(
    buf: &str,
    cursor: Cursor,
    c: char,
    current_line: bool,
) -> Option<usize> {
    let caret = cursor.caret(buf);
    let range = if current_line {
        line::line_range(buf, cursor.head()).start..caret
    } else {
        0..caret
    };
    buf[range.clone()].rfind(c).map(|i| i + range.start)
}

#[cfg(test)]
mod tests;
