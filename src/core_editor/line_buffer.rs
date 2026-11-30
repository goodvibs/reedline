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
    std::{borrow::Cow, convert::From, ops::Range},
    unicode_segmentation::UnicodeSegmentation,
};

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

    /// Move the head to `head`, preserving whether a selection is active.
    ///
    /// Mirrors the old bare `self.insertion_point = head` field write, which
    /// left the anchor untouched: a point (no selection) drags its degenerate
    /// anchor along so it stays a point, while an active selection keeps its
    /// anchor fixed. ([`Cursor::move_head`] alone would turn a point into a
    /// spurious selection.)
    fn set_head(&mut self, head: usize) {
        let cursor = move_cursor_head(self.cursor(), head);
        self.cursors.set_primary(cursor);
    }

    /// Returns a reference to the underlying cursor set.
    #[allow(dead_code)]
    pub(crate) fn cursors(&self) -> &ActiveCursors {
        &self.cursors
    }

    /// Returns a mutable reference to the underlying cursor set.
    #[allow(dead_code)]
    pub(crate) fn cursors_mut(&mut self) -> &mut ActiveCursors {
        &mut self.cursors
    }

    /// Transforms every cursor in the cursor set using read-only access to the
    /// buffer text, normalizing and merging any colliding cursors.
    pub(crate) fn map_cursors(&mut self, mut f: impl FnMut(&str, Cursor) -> Cursor) {
        let buf = self.lines.as_str();
        self.cursors.map_all(|c| f(buf, c));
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
            Some(anchor) => Cursor::new(anchor, head),
            None => Cursor::point(head),
        };
        self.cursors.set_primary(cursor);
    }

    /// Clears any active selection. The cursor head is unchanged.
    pub fn clear_selection(&mut self) {
        self.cursors.map_all(|c| Cursor::point(c.head()));
    }

    /// Collapse any selection to a zero-width point at the **caret** — the
    /// visible edit position (left edge of the covered grapheme), not the head.
    ///
    /// Editing primitives (`delete_right_grapheme`, `insert_char`, …) anchor on
    /// the caret via [`insertion_point`](Self::insertion_point) but derive their
    /// other end from `head`; those agree only for a point cursor. Collapsing
    /// here before an in-place edit makes `head == caret` so the edit acts on the
    /// grapheme under the caret instead of overshooting into the selection. A
    /// no-op when the cursor is already a point.
    pub(crate) fn collapse_to_caret(&mut self) {
        self.map_cursors(|buf, c| Cursor::point(c.caret(buf)));
    }

    /// The selected byte range, ascending, or `None` for a point cursor.
    pub(crate) fn get_selection(&self) -> Option<(usize, usize)> {
        // `None` exactly when the cursor is empty (head == anchor): with the
        // collapsed `Cursor` storage, `selection_anchor()` is derived from
        // `!is_empty()`, so an anchor on the head is simply no selection.
        self.selection_anchor()?;
        let cursor = self.cursor();

        // Inclusivity is geometric (widened by put_cursor).
        Some((cursor.start(), cursor.end().min(self.len())))
    }

    /// Deletes the selected text, if any, and leaves a point cursor where it was.
    ///
    /// Collapses with [`collapse_to_caret`](Self::collapse_to_caret), not
    /// [`clear_selection`](Self::clear_selection): that one collapses to the
    /// head, which under `Block` sits one grapheme past the visible position.
    pub(crate) fn delete_selection(&mut self) {
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Reject, |buf, c| {
                if c.is_empty() {
                    Edit {
                        range: c.head()..c.head(),
                        replacement: Cow::Borrowed(""),
                        cursor: PostEditCursor::Start,
                    }
                } else {
                    Edit {
                        range: c.start()..c.end().min(buf.len()),
                        replacement: Cow::Borrowed(""),
                        cursor: PostEditCursor::Start,
                    }
                }
            })
            .expect("cursors in LineBuffer are sorted, disjoint, and on char boundaries");
    }

    /// Moves the cursor head to `pos`. If `select` is true, preserves any
    /// existing selection anchor (or plants one at the current head if none
    /// exists). If `select` is false, clears the selection.
    ///
    /// ## Unicode safety:
    /// Not checked, improper use may cause panics in following operations
    pub fn move_head(&mut self, pos: usize, select: bool) {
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
        self.cursors.map_all(|c| move_cursor_head(c, 0));
    }

    /// Byte offset of the first character on the line containing the cursor.
    ///
    /// Returns 0 for the first line. Pure accessor — does not mutate state.
    pub fn line_start_index(&self) -> usize {
        line::start_of_line(&self.lines, self.cursor().head())
    }

    /// Move the cursor before the first character of the line
    pub fn move_to_line_start(&mut self) {
        self.map_cursors(|buf, c| move_cursor_head(c, line::start_of_line(buf, c.head())));
    }

    /// Byte offset of the first non-whitespace character on the line
    /// containing the cursor. If the line is entirely blank, returns the
    /// position of its terminating `\n`; if no further non-whitespace or
    /// newline exists, returns the buffer length. Pure accessor — does not
    /// mutate state.
    pub fn line_non_blank_start_index(&self) -> usize {
        line_non_blank_start_at(&self.lines, self.cursor().head())
    }

    /// Move the cursor before the first non whitespace character of the line
    pub fn move_to_line_non_blank_start(&mut self) {
        self.map_cursors(|buf, c| move_cursor_head(c, line_non_blank_start_at(buf, c.head())));
    }

    /// Move cursor position to the end of the line
    ///
    /// Insertion will append to the line.
    /// Cursor on top of the potential `\n` or `\r` of `\r\n`
    pub fn move_to_line_end(&mut self) {
        self.map_cursors(|buf, c| move_cursor_head(c, line::end_of_line(buf, c.head())));
    }

    /// Set the insertion point *behind* the last character.
    pub fn move_to_end(&mut self) {
        let len = self.lines.len();
        self.cursors.map_all(|c| move_cursor_head(c, len));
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

    /// Resolve a word boundary from the cursor through the shared
    /// [`word::locate_word`] resolver — the single definition the old per-flavor
    /// `*_index` scans collapsed into. Returns the bar boundary; these buffer
    /// edits work in gap (bar) terms, so caret geometry doesn't apply.
    fn word_boundary(&self, kind: WordKind, edge: WordEdge, direction: Direction) -> usize {
        word::locate_word(&self.lines, self.cursor().head(), kind, edge, direction)
    }

    /// Returns true if cursor is at the end of the buffer with preceding whitespace.
    fn at_end_of_line_with_preceding_whitespace(&self) -> bool {
        !self.is_empty() // No point checking if empty
        && self.cursor().head() == self.lines.len()
        && self.lines.chars().last().is_some_and(|c| c.is_whitespace())
    }

    /// Cursor position at the end of the current whitespace block.
    fn current_whitespace_end_index(&self) -> usize {
        self.lines[self.cursor().head()..]
            .char_indices()
            .find(|(_, ch)| !ch.is_whitespace())
            .map(|(i, _)| self.cursor().head() + i)
            .unwrap_or(self.lines.len())
    }

    /// Cursor position at the start of the current whitespace block.
    fn current_whitespace_start_index(&self) -> usize {
        self.lines[..self.cursor().head()]
            .char_indices()
            .rev()
            .find(|(_, ch)| !ch.is_whitespace())
            .map(|(i, _)| i + 1)
            .unwrap_or(0)
    }

    /// Returns the range of consecutive whitespace characters that includes
    /// the cursor position. If cursor is at the end of trailing whitespace, includes
    /// that trailing block. Return None if no surrounding whitespace.
    pub(crate) fn current_whitespace_range(&self) -> Option<Range<usize>> {
        let range_start = self.current_whitespace_start_index();
        if self.on_whitespace() {
            let range_end = self.current_whitespace_end_index();
            Some(range_start..range_end)
        } else if self.at_end_of_line_with_preceding_whitespace() {
            Some(range_start..self.cursor().head())
        } else {
            None
        }
    }

    /// Move cursor position *behind* the next unicode grapheme to the right
    pub fn move_right(&mut self) {
        self.map_cursors(|buf, c| move_cursor_head(c, next_grapheme_boundary(buf, c.head())));
    }

    /// Move cursor position *in front of* the next unicode grapheme to the left
    pub fn move_left(&mut self) {
        self.map_cursors(|buf, c| move_cursor_head(c, prev_grapheme_boundary(buf, c.head())));
    }

    /// Insert a single character at the insertion point and move right
    pub fn insert_char(&mut self, c: char) {
        let mut encoded = [0u8; 4];
        let s: &str = c.encode_utf8(&mut encoded);
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Reject, |_, cursor| {
                let pos = cursor.head();
                Edit {
                    range: pos..pos,
                    replacement: Cow::Borrowed(s),
                    cursor: PostEditCursor::End,
                }
            })
            .expect("cursors in LineBuffer are sorted, disjoint, and on char boundaries");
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
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Reject, |buf, cursor| {
                let pos = cursor.caret(buf);
                Edit {
                    range: pos..pos,
                    replacement: Cow::Borrowed(string),
                    cursor: PostEditCursor::End,
                }
            })
            .expect("cursors in LineBuffer are sorted, disjoint, and on char boundaries");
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
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let pos = cursor.caret(buf);
                Edit {
                    range: pos..buf.len(),
                    replacement: Cow::Borrowed(""),
                    cursor: PostEditCursor::Start,
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Clear beginning at the cursor up to the end of the line.
    /// Newline character at the end remains.
    pub fn clear_to_line_end(&mut self) {
        // Caret-anchored to match the slice `cut_to_line_end` copies; see
        // `clear_to_end`.
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let pos = cursor.caret(buf);
                let end = line::end_of_line(buf, cursor.head());
                Edit {
                    range: pos..end.max(pos),
                    replacement: Cow::Borrowed(""),
                    cursor: PostEditCursor::Start,
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Clear from the start of the buffer to the cursor.
    /// Keeps the cursor at the beginning of the line/buffer.
    pub fn clear_to_insertion_point(&mut self) {
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |_, cursor| Edit {
                range: 0..cursor.head(),
                replacement: Cow::Borrowed(""),
                cursor: PostEditCursor::Start,
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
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
        current_word_range_at(&self.lines, self.cursor().head())
    }

    /// Range over the current line (the one the cursor head is on).
    pub fn current_line_range(&self) -> Range<usize> {
        line_range_at(&self.lines, self.cursor().head())
    }

    /// Replaces the whole word under the cursor with `change` of it and moves
    /// the insertion point past it.
    fn map_current_word(&mut self, mut change: impl FnMut(&str) -> String) {
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let change_range = current_word_range_at(buf, cursor.head());
                let changed = change(&buf[change_range.clone()]);
                Edit {
                    range: change_range,
                    replacement: Cow::Owned(changed),
                    cursor: PostEditCursor::End,
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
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
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let insertion_offset = cursor.caret(buf);
                let right_index = next_grapheme_boundary(buf, cursor.head());

                if right_index > insertion_offset {
                    let change_range = insertion_offset..right_index;
                    let swapped = buf[change_range.clone()]
                        .chars()
                        .map(|c| {
                            if c.is_ascii_uppercase() {
                                c.to_ascii_lowercase()
                            } else {
                                c.to_ascii_uppercase()
                            }
                        })
                        .collect::<String>();
                    Edit {
                        range: change_range,
                        replacement: Cow::Owned(swapped),
                        cursor: PostEditCursor::End,
                    }
                } else {
                    Edit {
                        range: insertion_offset..insertion_offset,
                        replacement: Cow::Borrowed(""),
                        cursor: PostEditCursor::Start,
                    }
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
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
                move_cursor_head(cursor, start)
            } else {
                cursor
            }
        });
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let insertion_offset = cursor.caret(buf);
                let right_index = next_grapheme_boundary(buf, cursor.head());

                if right_index > insertion_offset {
                    let change_range = insertion_offset..right_index;
                    let uppercased = buf[change_range.clone()].to_uppercase();
                    Edit {
                        range: change_range,
                        replacement: Cow::Owned(uppercased),
                        cursor: PostEditCursor::End,
                    }
                } else {
                    Edit {
                        range: insertion_offset..insertion_offset,
                        replacement: Cow::Borrowed(""),
                        cursor: PostEditCursor::Start,
                    }
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Deletes on grapheme to the left
    pub fn delete_left_grapheme(&mut self) {
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let pos = cursor.caret(buf);
                let left = prev_grapheme_boundary(buf, cursor.head());
                let range = if left < pos { left..pos } else { pos..pos };
                Edit {
                    range,
                    replacement: Cow::Borrowed(""),
                    cursor: PostEditCursor::Start,
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Deletes one grapheme to the right
    pub fn delete_right_grapheme(&mut self) {
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let pos = cursor.caret(buf);
                let right = next_grapheme_boundary(buf, cursor.head());
                let range = if right > pos { pos..right } else { pos..pos };
                Edit {
                    range,
                    replacement: Cow::Borrowed(""),
                    cursor: PostEditCursor::Start,
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Deletes one word to the left
    pub fn delete_word_left(&mut self) {
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let pos = cursor.caret(buf);
                let left = word::locate_word(
                    buf,
                    cursor.head(),
                    WordKind::Unicode,
                    WordEdge::Start,
                    Direction::Backward,
                );
                Edit {
                    range: left.min(pos)..pos,
                    replacement: Cow::Borrowed(""),
                    cursor: PostEditCursor::Start,
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Deletes one word to the right
    pub fn delete_word_right(&mut self) {
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let pos = cursor.caret(buf);
                let right = word::locate_word(
                    buf,
                    cursor.head(),
                    WordKind::Unicode,
                    WordEdge::End,
                    Direction::Forward,
                );
                Edit {
                    range: pos..right.max(pos),
                    replacement: Cow::Borrowed(""),
                    cursor: PostEditCursor::Start,
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Swaps current word with word on right
    pub fn swap_words(&mut self) {
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let word_1_range = current_word_range_at(buf, cursor.head());
                let after_word_1 = word::locate_word(
                    buf,
                    cursor.head(),
                    WordKind::Unicode,
                    WordEdge::End,
                    Direction::Forward,
                );
                let word_2_range = current_word_range_at(buf, after_word_1);

                if word_1_range != word_2_range && word_1_range.end <= word_2_range.start {
                    let mut swapped = String::with_capacity(word_2_range.end - word_1_range.start);
                    swapped.push_str(&buf[word_2_range.clone()]);
                    swapped.push_str(&buf[word_1_range.end..word_2_range.start]);
                    swapped.push_str(&buf[word_1_range.clone()]);
                    Edit {
                        range: word_1_range.start..word_2_range.end,
                        replacement: Cow::Owned(swapped),
                        cursor: PostEditCursor::Start,
                    }
                } else {
                    Edit {
                        range: after_word_1..after_word_1,
                        replacement: Cow::Borrowed(""),
                        cursor: PostEditCursor::Start,
                    }
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Swaps current grapheme with grapheme on right
    pub fn swap_graphemes(&mut self) {
        self.map_cursors(|buf, cursor| {
            let initial_offset = cursor.caret(buf);
            if initial_offset == 0 {
                move_cursor_head(cursor, next_grapheme_boundary(buf, cursor.head()))
            } else if initial_offset == buf.len() {
                move_cursor_head(cursor, prev_grapheme_boundary(buf, cursor.head()))
            } else {
                cursor
            }
        });
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let updated_offset = cursor.caret(buf);
                let grapheme_1_start = prev_grapheme_boundary(buf, cursor.head());
                let grapheme_2_end = next_grapheme_boundary(buf, cursor.head());

                if grapheme_1_start < updated_offset && grapheme_2_end > updated_offset {
                    let mut swapped = String::with_capacity(grapheme_2_end - grapheme_1_start);
                    swapped.push_str(&buf[updated_offset..grapheme_2_end]);
                    swapped.push_str(&buf[grapheme_1_start..updated_offset]);
                    Edit {
                        range: grapheme_1_start..grapheme_2_end,
                        replacement: Cow::Owned(swapped),
                        cursor: PostEditCursor::End,
                    }
                } else {
                    Edit {
                        range: updated_offset..updated_offset,
                        replacement: Cow::Borrowed(""),
                        cursor: PostEditCursor::Start,
                    }
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Byte offset one line up at the caret's column, or `None` on the first
    /// line. Pure: vertical motion preserves the *caret*'s visual column, so the
    /// column is measured from the caret and the previous line is found by
    /// arithmetic — no cursor mutation, and no head-vs-caret straddle to panic on.
    pub(crate) fn line_up_target(&self) -> Option<usize> {
        line_up_target_at(&self.lines, self.insertion_point())
    }

    /// Byte offset one line down at the caret's column, or `None` on the last
    /// line. See [`line_up_target`](Self::line_up_target).
    pub(crate) fn line_down_target(&self) -> Option<usize> {
        line_down_target_at(&self.lines, self.insertion_point())
    }

    /// Moves one line up, preserving the caret's column.
    pub fn move_line_up(&mut self) {
        self.map_cursors(|buf, c| match line_up_target_at(buf, c.caret(buf)) {
            Some(target) => move_cursor_head(c, target),
            None => c,
        });
    }

    /// Moves one line down, preserving the caret's column.
    pub fn move_line_down(&mut self) {
        self.map_cursors(|buf, c| match line_down_target_at(buf, c.caret(buf)) {
            Some(target) => move_cursor_head(c, target),
            None => c,
        });
    }

    /// Checks to see if the cursor is on the first line of the buffer
    pub fn is_cursor_at_first_line(&self) -> bool {
        is_at_first_line(&self.lines, self.insertion_point())
    }

    /// Checks to see if the cursor is on the last line of the buffer
    pub fn is_cursor_at_last_line(&self) -> bool {
        is_at_last_line(&self.lines, self.insertion_point())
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
                Some(index) => move_cursor_head(cursor, index),
                None => cursor,
            }
        });

        self.cursor().head()
    }

    /// Moves the insertion point before the next char to the right
    pub fn move_right_before(&mut self, c: char, current_line: bool) -> usize {
        self.map_cursors(|buf, cursor| {
            match find_char_right_at(buf, cursor.head(), c, current_line) {
                Some(index) => move_cursor_head(cursor, prev_grapheme_boundary(buf, index)),
                None => cursor,
            }
        });

        self.cursor().head()
    }

    /// Moves the insertion point until the next char to the left of offset
    pub fn move_left_until(&mut self, c: char, current_line: bool) -> usize {
        self.map_cursors(
            |buf, cursor| match find_char_left_at(buf, cursor, c, current_line) {
                Some(index) => move_cursor_head(cursor, index),
                None => cursor,
            },
        );

        self.cursor().head()
    }

    /// Moves the insertion point before the next char to the left of offset
    pub fn move_left_before(&mut self, c: char, current_line: bool) -> usize {
        self.map_cursors(
            |buf, cursor| match find_char_left_at(buf, cursor, c, current_line) {
                Some(index) => move_cursor_head(cursor, index + c.len_utf8()),
                None => cursor,
            },
        );

        self.cursor().head()
    }

    /// Deletes until first character to the right of offset
    pub fn delete_right_until_char(&mut self, c: char, current_line: bool) {
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let pos = cursor.caret(buf);
                let range = match find_char_right_at(buf, cursor.head(), c, current_line) {
                    Some(index) => pos..(index + c.len_utf8()),
                    None => pos..pos,
                };
                Edit {
                    range,
                    replacement: Cow::Borrowed(""),
                    cursor: PostEditCursor::Start,
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Deletes before first character to the right of offset
    pub fn delete_right_before_char(&mut self, c: char, current_line: bool) {
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let pos = cursor.caret(buf);
                let range = match find_char_right_at(buf, cursor.head(), c, current_line) {
                    Some(index) => pos..index,
                    None => pos..pos,
                };
                Edit {
                    range,
                    replacement: Cow::Borrowed(""),
                    cursor: PostEditCursor::Start,
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Deletes until first character to the left of offset
    pub fn delete_left_until_char(&mut self, c: char, current_line: bool) {
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let pos = cursor.caret(buf);
                let range = match find_char_left_at(buf, cursor, c, current_line) {
                    Some(index) => index..pos,
                    None => pos..pos,
                };
                Edit {
                    range,
                    replacement: Cow::Borrowed(""),
                    cursor: PostEditCursor::Start,
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Deletes before first character to the left of offset
    pub fn delete_left_before_char(&mut self, c: char, current_line: bool) {
        self.cursors
            .edit_with(&mut self.lines, OverlapPolicy::Coalesce, |buf, cursor| {
                let pos = cursor.caret(buf);
                let range = match find_char_left_at(buf, cursor, c, current_line) {
                    Some(index) => (index + c.len_utf8())..pos,
                    None => pos..pos,
                };
                Edit {
                    range,
                    replacement: Cow::Borrowed(""),
                    cursor: PostEditCursor::Start,
                }
            })
            .expect("cursors in LineBuffer are sorted and on char boundaries");
    }

    /// Returns `Some(Range<usize>)` for the range inside the surrounding
    /// `open_char` and `close_char`, or `None` if no pair is found.
    ///
    /// If cursor is positioned just before an opening character, treat it as
    /// being "inside" that pair.
    ///
    /// For symmetric characters (e.g. quotes), the search is restricted to the current line only.
    /// For asymmetric characters (e.g. brackets), the search spans the entire buffer.
    pub(crate) fn range_inside_current_pair(
        &self,
        open_char: char,
        close_char: char,
    ) -> Option<Range<usize>> {
        let only_search_current_line: bool = open_char == close_char;
        let find_range_between_pair_at_position = |pos| {
            self.range_between_matching_pair_at_pos(
                pos,
                only_search_current_line,
                open_char,
                close_char,
            )
        };

        // First try to find pair from current cursor position
        find_range_between_pair_at_position(self.cursor().head()).or_else(|| {
            // Second try, if cursor is positioned just before an opening character,
            // treat it as being "inside" that pair and try from the next position
            self.grapheme_right()
                .starts_with(open_char)
                .then(|| find_range_between_pair_at_position(self.grapheme_right_index()))
                .flatten()
        })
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
    pub(crate) fn range_inside_next_pair(
        &self,
        open_char: char,
        close_char: char,
    ) -> Option<Range<usize>> {
        let only_search_current_line: bool = open_char == close_char;

        // Find the next opening character, including the current position
        let open_pair_index = if self.grapheme_right().starts_with(open_char) {
            self.cursor().head()
        } else {
            self.find_char_right(open_char, only_search_current_line)?
        };

        self.range_between_matching_pair_at_pos(
            self.grapheme_right_index_from_pos(open_pair_index),
            only_search_current_line,
            open_char,
            close_char,
        )
    }

    /// Returns `Some(Range<usize>)` for the range inside the pair `open_char`
    /// and `close_char` surrounding the cursor position NOT including the character
    /// at the current cursor position, or `None` if no valid pair is found.
    ///
    /// This is the underlying algorithm used by both `range_inside_current_pair` and
    /// `range_inside_next_pair`.
    /// It uses a forward-first search approach:
    /// 1. Search forward from cursor to find the closing character (ignoring nested pairs)
    /// 2. Search backward from closing to find the matching opening character
    /// 3. Return the range between them
    fn range_between_matching_pair_at_pos(
        &self,
        position: usize,
        only_search_current_line: bool,
        open_char: char,
        close_char: char,
    ) -> Option<Range<usize>> {
        let search_range = if only_search_current_line {
            self.current_line_range()
        } else {
            0..self.lines.len()
        };

        let after_cursor = &self.lines[position..search_range.end];
        let close_pair_index_after_cursor =
            Self::find_index_of_matching_pair(after_cursor, open_char, close_char, false)?;
        let close_char_index_in_buffer = position + close_pair_index_after_cursor;

        let start_to_close_char = &self.lines[search_range.start..close_char_index_in_buffer];

        Self::find_index_of_matching_pair(start_to_close_char, open_char, close_char, true).map(
            |open_char_index_from_start| {
                let open_char_index_in_buffer = search_range.start + open_char_index_from_start;
                (open_char_index_in_buffer + open_char.len_utf8())..close_char_index_in_buffer
            },
        )
    }

    /// Find the index of a pair character that matches the nesting depth at the
    /// start or end of `slice` using depth counting to handle nested pairs.
    /// Helper for [`LineBuffer::range_between_matching_pair_at_pos`]
    ///
    /// If `search_backwards` is false:
    /// Find close_char at same level of nesting as start of slice.
    ///
    /// If `search_backwards` is true:
    /// Find open_char at same level of nesting as end of slice.
    ///
    /// Returns index of the open or closing character that matches the start of slice,
    /// or `None` if not found.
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
            if let Some(char) = grapheme.chars().next() {
                if char == target {
                    if depth == 0 {
                        return Some(index);
                    }
                    depth -= 1;
                } else if char == increment && index > 0 {
                    depth += 1;
                }
            }
        }
        None
    }

    /// Returns `Some(Range<usize>)` for the range inside pair in `pair_group`
    /// at cursor position including pair of character at current cursor position,
    /// or `None` if cursor is not inside or at a pair included in `pair_group.
    ///
    /// If the opening and closing char in the pair are equal then search is
    /// restricted to the current line.
    ///
    /// If multiple pair types are found in the buffer or line, return the innermost
    /// pair that surrounds the cursor. Handles empty quotes as zero-length ranges inside quote.
    pub(crate) fn range_inside_current_pair_in_group(
        &self,
        matching_pair_group: &[(char, char)],
    ) -> Option<Range<usize>> {
        matching_pair_group
            .iter()
            .filter_map(|(open_char, close_char)| {
                self.range_inside_current_pair(*open_char, *close_char)
            })
            .min_by_key(|range| range.len())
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
    pub(crate) fn range_inside_next_pair_in_group(
        &self,
        matching_pair_group: &[(char, char)],
    ) -> Option<Range<usize>> {
        matching_pair_group
            .iter()
            .filter_map(|(open_char, close_char)| {
                self.range_inside_next_pair(*open_char, *close_char)
            })
            .min_by_key(|range| range.start)
    }

    /// Get the range of the current big word (WORD) at cursor position
    pub(crate) fn current_big_word_range(&self) -> Range<usize> {
        // Trailing boundary of the big WORD under/after the cursor (grapheme-safe
        // end, unlike the old `*_end_index + 1` which stepped one *byte*).
        let end = self.word_boundary(WordKind::LongWord, WordEdge::End, Direction::Forward);

        let mut left_index = 0;
        for (i, char) in self.lines[..end].char_indices().rev() {
            if char.is_whitespace() {
                left_index = i + char.len_utf8();
                break;
            }
        }
        left_index..end
    }

    /// Return range of `range` expanded with neighbouring whitespace for "around" operations
    /// Prioritizes whitespace after the word, falls back to whitespace before if none after
    pub(crate) fn expand_range_with_whitespace(&self, range: Range<usize>) -> Range<usize> {
        let end = self.next_non_whitespace_index(range.end);
        let start = if end == range.end {
            self.prev_non_whitespace_index(range.start)
        } else {
            range.start
        };
        start..end
    }

    /// Return next non-whitespace character index after `pos`
    fn next_non_whitespace_index(&self, pos: usize) -> usize {
        self.lines[pos..]
            .char_indices()
            .find(|(_, char)| !char.is_whitespace())
            .map_or(self.lines.len(), |(i, _)| pos + i)
    }

    /// Extend range leftward to include leading whitespace
    fn prev_non_whitespace_index(&self, pos: usize) -> usize {
        self.lines[..pos]
            .char_indices()
            .rev()
            .find(|(_, char)| !char.is_whitespace())
            .map_or(0, |(i, char)| i + char.len_utf8())
    }
}

/// Move a cursor's head to `head`, keeping a point cursor as a point and
/// preserving the anchor on an active selection.
fn move_cursor_head(cursor: Cursor, head: usize) -> Cursor {
    if cursor.is_empty() {
        Cursor::point(head)
    } else {
        cursor.move_head(head)
    }
}

/// Byte offset of the first non-whitespace character on the line containing `pos`.
fn line_non_blank_start_at(buf: &str, pos: usize) -> usize {
    let line_start = line::start_of_line(buf, pos);
    buf[line_start..]
        .find(|c: char| !c.is_whitespace() || c == '\n')
        .map_or(buf.len(), |offset| line_start + offset)
}

/// Range over the line containing byte `pos`.
///
/// Starts on the first character after the previous line feed and is an
/// exclusive range extending beyond the carriage return and line feed
/// characters terminating the line.
fn line_range_at(buf: &str, pos: usize) -> Range<usize> {
    let start = buf[..pos].rfind('\n').map_or(0, |offset| offset + 1);
    let end = buf[pos..]
        .find('\n')
        .map_or_else(|| buf.len(), |i| i + pos + 1);
    start..end
}

fn on_whitespace_at(buf: &str, pos: usize) -> bool {
    buf[pos..]
        .chars()
        .next()
        .map(char::is_whitespace)
        .unwrap_or(false)
}

fn current_word_range_at(buf: &str, pos: usize) -> Range<usize> {
    let right_index = word::locate_word(
        buf,
        pos,
        WordKind::Unicode,
        WordEdge::End,
        Direction::Forward,
    );
    let left_index = buf[..right_index]
        .split_word_bound_indices()
        .rfind(|(_, word)| !is_whitespace_str(word))
        .map(|(i, _)| i)
        .unwrap_or(0);
    left_index..right_index
}

fn caret_column_at(buf: &str, caret: usize) -> (Range<usize>, usize) {
    let line = line_range_at(buf, caret);
    let col = buf[line.start..caret].graphemes(true).count();
    (line, col)
}

fn is_at_first_line(buf: &str, caret: usize) -> bool {
    !buf[0..caret].contains('\n')
}

fn is_at_last_line(buf: &str, caret: usize) -> bool {
    !buf[caret..].contains('\n')
}

fn line_up_target_at(buf: &str, caret: usize) -> Option<usize> {
    if is_at_first_line(buf, caret) {
        return None;
    }
    let (cur, col) = caret_column_at(buf, caret);
    // The previous line is the one ending at this line's start; step back
    // over the `\n` (or `\r\n`) to land in it.
    let prev = line_range_at(buf, prev_grapheme_boundary(buf, cur.start));
    let line = &buf[prev.clone()];
    // Clamp to the line's last grapheme when it is shorter than the column.
    Some(
        line.grapheme_indices(true)
            .take(col + 1)
            .last()
            .map_or(prev.start, |(i, _)| i + prev.start),
    )
}

fn line_down_target_at(buf: &str, caret: usize) -> Option<usize> {
    if is_at_last_line(buf, caret) {
        return None;
    }
    let (cur, col) = caret_column_at(buf, caret);
    // The current line's exclusive range already starts the next line.
    let next = line_range_at(buf, cur.end);
    let line = &buf[next.clone()];
    // A short last line (no trailing `\n`) falls back to its content end.
    Some(line.grapheme_indices(true).nth(col).map_or_else(
        || line::end_of_line(buf, next.start),
        |(i, _)| i + next.start,
    ))
}

fn find_char_right_at(buf: &str, head: usize, c: char, current_line: bool) -> Option<usize> {
    let char_offset = next_grapheme_boundary(buf, head);
    let range = if current_line {
        char_offset..line_range_at(buf, head).end
    } else {
        char_offset..buf.len()
    };
    buf[range].find(c).map(|index| index + char_offset)
}

fn find_char_left_at(buf: &str, cursor: Cursor, c: char, current_line: bool) -> Option<usize> {
    let caret = cursor.caret(buf);
    let range = if current_line {
        line_range_at(buf, cursor.head()).start..caret
    } else {
        0..caret
    };
    buf[range.clone()].rfind(c).map(|i| i + range.start)
}

/// Match any sequence of characters that are considered a word boundary
pub(crate) fn is_whitespace_str(s: &str) -> bool {
    s.chars().all(char::is_whitespace)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::core_editor::word::locate_word;
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    fn buffer_with(content: &str) -> LineBuffer {
        let mut line_buffer = LineBuffer::new();
        line_buffer.insert_str(content);

        line_buffer
    }

    #[test]
    fn test_new_buffer_is_empty() {
        let line_buffer = LineBuffer::new();
        assert!(line_buffer.is_empty());
        line_buffer.assert_valid();
    }

    #[test]
    fn test_clearing_line_buffer_resets_buffer_and_insertion_point() {
        let mut line_buffer = buffer_with("this is a command");
        line_buffer.clear();
        let empty_buffer = LineBuffer::new();

        assert_eq!(line_buffer, empty_buffer);
        line_buffer.assert_valid();
    }

    #[test]
    fn insert_str_updates_insertion_point_point_correctly() {
        let mut line_buffer = LineBuffer::new();
        line_buffer.insert_str("this is a command");

        let expected_updated_insertion_point = 17;

        assert_eq!(
            expected_updated_insertion_point,
            line_buffer.insertion_point()
        );
        line_buffer.assert_valid();
    }

    #[test]
    fn insert_char_updates_insertion_point_point_correctly() {
        let mut line_buffer = LineBuffer::new();
        line_buffer.insert_char('c');

        let expected_updated_insertion_point = 1;

        assert_eq!(
            expected_updated_insertion_point,
            line_buffer.insertion_point()
        );
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("hello", 5, "hello\n", 6)]
    #[case("hello", 0, "\nhello", 1)]
    #[case("hello", 3, "hel\nlo", 4)]
    #[case("line1\nline2", 11, "line1\nline2\n", 12)]
    #[case("", 0, "\n", 1)]
    fn insert_newline_inserts_lf_only(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] output: &str,
        #[case] out_location: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);

        line_buffer.insert_newline();

        assert_eq!(line_buffer.get_buffer(), output);
        assert!(
            !line_buffer.get_buffer().contains('\r'),
            "Buffer should never contain CR"
        );
        assert_eq!(line_buffer.insertion_point(), out_location);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("new string", 10)]
    #[case("new line1\nnew line 2", 20)]
    fn set_buffer_updates_insertion_point_to_new_buffer_length(
        #[case] string_to_set: &str,
        #[case] expected_insertion_point: usize,
    ) {
        let mut line_buffer = buffer_with("test string");
        let before_operation_location = 11;
        assert_eq!(before_operation_location, line_buffer.insertion_point());

        line_buffer.set_buffer(string_to_set.to_string());

        assert_eq!(expected_insertion_point, line_buffer.insertion_point());
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("This is a test", "This is a tes")]
    #[case("This is a test 😊", "This is a test ")]
    #[case("", "")]
    fn delete_left_grapheme_works(#[case] input: &str, #[case] expected: &str) {
        let mut line_buffer = buffer_with(input);
        line_buffer.delete_left_grapheme();

        let expected_line_buffer = buffer_with(expected);

        assert_eq!(expected_line_buffer, line_buffer);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("This is a test", "This is a tes")]
    #[case("This is a test 😊", "This is a test ")]
    #[case("", "")]
    fn delete_right_grapheme_works(#[case] input: &str, #[case] expected: &str) {
        let mut line_buffer = buffer_with(input);
        line_buffer.move_left();
        line_buffer.delete_right_grapheme();

        let expected_line_buffer = buffer_with(expected);

        assert_eq!(expected_line_buffer, line_buffer);
        line_buffer.assert_valid();
    }

    #[test]
    fn delete_word_left_works() {
        let mut line_buffer = buffer_with("This is a test");
        line_buffer.delete_word_left();

        let expected_line_buffer = buffer_with("This is a ");

        assert_eq!(expected_line_buffer, line_buffer);
        line_buffer.assert_valid();
    }

    #[test]
    fn delete_word_right_works() {
        let mut line_buffer = buffer_with("This is a test");
        line_buffer.set_insertion_point(10); // start of "test"
        line_buffer.delete_word_right();

        let expected_line_buffer = buffer_with("This is a ");

        assert_eq!(expected_line_buffer, line_buffer);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("This is a test", 13, "This is a tesT", 14)]
    #[case("This is a test", 10, "This is a Test", 11)]
    #[case("This is a test", 9, "This is a Test", 11)]
    fn capitalize_char_works(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] output: &str,
        #[case] out_location: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);
        line_buffer.capitalize_char();

        let mut expected = buffer_with(output);
        expected.set_insertion_point(out_location);

        assert_eq!(expected, line_buffer);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("This is a test", 13, "This is a TEST", 14)]
    #[case("This is a test", 10, "This is a TEST", 14)]
    #[case("", 0, "", 0)]
    #[case("This", 0, "THIS", 4)]
    #[case("This", 4, "THIS", 4)]
    fn uppercase_word_works(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] output: &str,
        #[case] out_location: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);
        line_buffer.uppercase_word();

        let mut expected = buffer_with(output);
        expected.set_insertion_point(out_location);

        assert_eq!(expected, line_buffer);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("This is a test", 13, "This is a Test", 14)]
    #[case("This is a test", 10, "This is a Test", 14)]
    #[case("", 0, "", 0)]
    #[case("this", 0, "This", 4)]
    #[case("this", 4, "This", 4)]
    #[case("ALREADY", 0, "Already", 7)]
    #[case("hELLO world", 0, "Hello world", 5)]
    #[case("ärger", 0, "Ärger", 6)]
    fn capitalize_word_works(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] output: &str,
        #[case] out_location: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);
        line_buffer.capitalize_word();

        let mut expected = buffer_with(output);
        expected.set_insertion_point(out_location);

        assert_eq!(expected, line_buffer);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("This is a TEST", 13, "This is a test", 14)]
    #[case("This is a TEST", 10, "This is a test", 14)]
    #[case("", 0, "", 0)]
    #[case("THIS", 0, "this", 4)]
    #[case("THIS", 4, "this", 4)]
    fn lowercase_word_works(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] output: &str,
        #[case] out_location: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);
        line_buffer.lowercase_word();

        let mut expected = buffer_with(output);
        expected.set_insertion_point(out_location);

        assert_eq!(expected, line_buffer);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("", 0, "", 0)]
    #[case("a test", 2, "a Test", 3)]
    #[case("a Test", 2, "a test", 3)]
    #[case("test", 0, "Test", 1)]
    #[case("Test", 0, "test", 1)]
    #[case("test", 3, "tesT", 4)]
    #[case("tesT", 3, "test", 4)]
    #[case("ß", 0, "ß", 2)]
    fn switchcase_char(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] output: &str,
        #[case] out_location: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);
        line_buffer.switchcase_char();

        let mut expected = buffer_with(output);
        expected.set_insertion_point(out_location);

        assert_eq!(expected, line_buffer);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("This is a test", 13, "This is a tets", 14)]
    #[case("This is a test", 14, "This is a tets", 14)] // NOTE: Swapping works in opposite direction at last index
    #[case("This is a test", 4, "Thi sis a test", 5)] // NOTE: Swaps space, moves right
    #[case("This is a test", 0, "hTis is a test", 2)]
    fn swap_graphemes_work(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] output: &str,
        #[case] out_location: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);

        line_buffer.swap_graphemes();

        let mut expected = buffer_with(output);
        expected.set_insertion_point(out_location);

        assert_eq!(line_buffer, expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("This is a test", 8, "This is test a", 8)]
    #[case("This is a test", 0, "is This a test", 0)]
    #[case("This is a test", 14, "This is a test", 14)]
    fn swap_words_works(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] output: &str,
        #[case] out_location: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);

        line_buffer.swap_words();

        let mut expected = buffer_with(output);
        expected.set_insertion_point(out_location);

        assert_eq!(line_buffer, expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("line 1\nline 2", 7, 0)]
    #[case("line 1\nline 2", 8, 1)]
    #[case("line 1\nline 2", 0, 0)]
    #[case("line\nlong line", 14, 4)]
    #[case("line\nlong line", 8, 3)]
    #[case("line 1\n😇line 2", 11, 1)]
    #[case("line\n\nline", 8, 5)]
    fn moving_up_works(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] out_location: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);

        line_buffer.move_line_up();

        let mut expected = buffer_with(input);
        expected.set_insertion_point(out_location);

        assert_eq!(line_buffer, expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("line 1", 0, 0)]
    #[case("line 1\nline 2", 0, 7)]
    #[case("line 1\n😇line 2", 1, 11)]
    #[case("line 😇 1\nline 2 long", 9, 18)]
    #[case("line 1\nline 2", 7, 7)]
    #[case("long line\nline", 8, 14)]
    #[case("long line\nline", 4, 14)]
    #[case("long line\nline", 3, 13)]
    #[case("long line\nline\nline", 8, 14)]
    #[case("line\n\nline", 3, 5)]
    fn moving_down_works(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] out_location: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);

        line_buffer.move_line_down();

        let mut expected = buffer_with(input);
        expected.set_insertion_point(out_location);

        assert_eq!(line_buffer, expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("line", 4, true)]
    #[case("line 1\nline 2\nline 3", 0, true)]
    #[case("line 1\nline 2\nline 3", 6, true)]
    #[case("line 1\nline 2\nline 3", 8, false)]
    fn test_first_line_detection(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] expected: bool,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);
        line_buffer.assert_valid();

        assert_eq!(line_buffer.is_cursor_at_first_line(), expected);
    }

    #[rstest]
    #[case("line", 4, true)]
    #[case("line\nline", 9, true)]
    #[case("line 1\nline 2\nline 3", 8, false)]
    #[case("line 1\nline 2\nline 3", 13, false)]
    #[case("line 1\nline 2\nline 3", 14, true)]
    #[case("line 1\nline 2\nline 3", 20, true)]
    #[case("line 1\nline 2\nline 3\n", 20, false)]
    #[case("line 1\nline 2\nline 3\n", 21, true)]
    fn test_last_line_detection(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] expected: bool,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);
        line_buffer.assert_valid();

        assert_eq!(line_buffer.is_cursor_at_last_line(), expected);
    }

    #[rstest]
    #[case("abc def ghi", 0, 'c', true, 2)]
    #[case("abc def ghi", 0, 'a', true, 0)]
    #[case("abc def ghi", 0, 'z', true, 0)]
    #[case("a😇c", 0, 'c', true, 5)]
    #[case("😇bc", 0, 'c', true, 5)]
    #[case("abc\ndef", 0, 'f', true, 0)]
    #[case("abc\ndef", 3, 'f', true, 3)]
    #[case("abc\ndef", 0, 'f', false, 6)]
    #[case("abc\ndef", 3, 'f', false, 6)]
    fn test_move_right_until(
        #[case] input: &str,
        #[case] position: usize,
        #[case] c: char,
        #[case] current_line: bool,
        #[case] expected: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(position);

        line_buffer.move_right_until(c, current_line);

        assert_eq!(line_buffer.insertion_point(), expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("abc def ghi", 0, 'd', true, 3)]
    #[case("abc def ghi", 3, 'd', true, 3)]
    #[case("a😇c", 0, 'c', true, 1)]
    #[case("😇bc", 0, 'c', true, 4)]
    fn test_move_right_before(
        #[case] input: &str,
        #[case] position: usize,
        #[case] c: char,
        #[case] current_line: bool,
        #[case] expected: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(position);

        line_buffer.move_right_before(c, current_line);

        assert_eq!(line_buffer.insertion_point(), expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("abc def ghi", 0, 'd', true, "ef ghi")]
    #[case("abc def ghi", 0, 'i', true, "")]
    #[case("abc def ghi", 0, 'z', true, "abc def ghi")]
    #[case("abc def ghi", 0, 'a', true, "abc def ghi")]
    fn test_delete_until(
        #[case] input: &str,
        #[case] position: usize,
        #[case] c: char,
        #[case] current_line: bool,
        #[case] expected: &str,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(position);

        line_buffer.delete_right_until_char(c, current_line);

        assert_eq!(line_buffer.lines, expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("abc def ghi", 0, 'b', true, "bc def ghi")]
    #[case("abc def ghi", 0, 'i', true, "i")]
    #[case("abc def ghi", 0, 'z', true, "abc def ghi")]
    fn test_delete_before(
        #[case] input: &str,
        #[case] position: usize,
        #[case] c: char,
        #[case] current_line: bool,
        #[case] expected: &str,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(position);

        line_buffer.delete_right_before_char(c, current_line);

        assert_eq!(line_buffer.lines, expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("abc def ghi", 4, 'c', true, 2)]
    #[case("abc def ghi", 0, 'a', true, 0)]
    #[case("abc def ghi", 6, 'a', true, 0)]
    fn test_move_left_until(
        #[case] input: &str,
        #[case] position: usize,
        #[case] c: char,
        #[case] current_line: bool,
        #[case] expected: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(position);

        line_buffer.move_left_until(c, current_line);

        assert_eq!(line_buffer.insertion_point(), expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("abc def ghi", 4, 'c', true, 3)]
    #[case("abc def ghi", 0, 'a', true, 0)]
    #[case("abc def ghi", 6, 'a', true, 1)]
    fn test_move_left_before(
        #[case] input: &str,
        #[case] position: usize,
        #[case] c: char,
        #[case] current_line: bool,
        #[case] expected: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(position);

        line_buffer.move_left_before(c, current_line);

        assert_eq!(line_buffer.insertion_point(), expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("abc def ghi", 5, 'b', true, "aef ghi")]
    #[case("abc def ghi", 5, 'e', true, "abc def ghi")]
    #[case("abc def ghi", 10, 'a', true, "i")]
    #[case("z\nabc def ghi", 10, 'z', true, "z\nabc def ghi")]
    #[case("z\nabc def ghi", 12, 'z', false, "i")]
    fn test_delete_until_left(
        #[case] input: &str,
        #[case] position: usize,
        #[case] c: char,
        #[case] current_line: bool,
        #[case] expected: &str,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(position);

        line_buffer.delete_left_until_char(c, current_line);

        assert_eq!(line_buffer.lines, expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("abc def ghi", 5, 'b', true, "abef ghi")]
    #[case("abc def ghi", 5, 'e', true, "abc def ghi")]
    #[case("abc def ghi", 10, 'a', true, "ai")]
    fn test_delete_before_left(
        #[case] input: &str,
        #[case] position: usize,
        #[case] c: char,
        #[case] current_line: bool,
        #[case] expected: &str,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(position);

        line_buffer.delete_left_before_char(c, current_line);

        assert_eq!(line_buffer.lines, expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("line", 0, 4)]
    #[case("line\nline", 1, 4)]
    #[case("line\nline", 7, 9)]
    // TODO: Check if this behavior is desired for full vi consistency
    #[case("line\n", 4, 4)]
    #[case("line\n", 5, 5)]
    // Platform agnostic
    #[case("\n", 0, 0)]
    #[case("\r\n", 0, 0)]
    #[case("line\r\nword", 1, 4)]
    #[case("line\r\nword", 7, 10)]
    fn test_find_current_line_end(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] expected: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);
        line_buffer.assert_valid();

        assert_eq!(line_buffer.find_current_line_end(), expected);
    }

    #[rstest]
    #[case("", 0, 0)]
    #[case("\n", 0, 0)]
    #[case("\n", 1, 1)]
    #[case("a\nb", 0, 0)]
    #[case("a\nb", 1, 0)]
    #[case("a\nb", 2, 1)]
    #[case("a\nbc", 3, 1)]
    #[case("a\r\nb", 3, 1)]
    #[case("a\r\nbc", 4, 1)]
    fn test_current_line_num(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] expected: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);
        line_buffer.assert_valid();

        assert_eq!(line_buffer.line(), expected);
    }

    #[rstest]
    #[case("", 0, 1)]
    #[case("line", 0, 1)]
    #[case("\n", 0, 2)]
    #[case("line\n", 0, 2)]
    #[case("a\nb", 0, 2)]
    fn test_num_lines(#[case] input: &str, #[case] in_location: usize, #[case] expected: usize) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);
        line_buffer.assert_valid();

        assert_eq!(line_buffer.num_lines(), expected);
    }

    #[rstest]
    #[case("", 0, 0)]
    #[case("line", 0, 4)]
    #[case("\n", 0, 0)]
    #[case("line\n", 0, 4)]
    #[case("a\nb", 2, 3)]
    #[case("a\nb", 0, 1)]
    #[case("a\r\nb", 0, 1)]
    fn test_move_to_line_end(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] expected: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);

        line_buffer.move_to_line_end();

        assert_eq!(line_buffer.insertion_point(), expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("", 0, 0)]
    #[case("line", 3, 0)]
    #[case("\n", 1, 1)]
    #[case("\n", 0, 0)]
    #[case("\nline", 3, 1)]
    #[case("a\nb", 2, 2)]
    #[case("a\nb", 3, 2)]
    #[case("a\r\nb", 3, 3)]
    fn test_move_to_line_start(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] expected: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);

        line_buffer.move_to_line_start();

        assert_eq!(line_buffer.insertion_point(), expected);
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case("", 0, 0..0)]
    #[case("line", 0, 0..4)]
    #[case("line\n", 0, 0..5)]
    #[case("line\n", 4, 0..5)]
    #[case("line\r\n", 0, 0..6)]
    #[case("line\r\n", 4, 0..6)] // Position 5 would be invalid from a grapheme perspective
    #[case("line\nsecond", 5, 5..11)]
    #[case("line\r\nsecond", 7, 6..12)]
    fn test_current_line_range(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] expected: Range<usize>,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);
        line_buffer.assert_valid();

        assert_eq!(line_buffer.current_line_range(), expected);
    }

    #[rstest]
    #[case("This is a test", 7, "This is", 7)]
    #[case("This is a test\nunrelated", 7, "This is\nunrelated", 7)]
    #[case("This is a test\r\nunrelated", 7, "This is\r\nunrelated", 7)]
    fn test_clear_to_line_end(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] output: &str,
        #[case] out_location: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_insertion_point(in_location);

        line_buffer.clear_to_line_end();

        let mut expected = buffer_with(output);
        expected.set_insertion_point(out_location);

        assert_eq!(expected, line_buffer);
        line_buffer.assert_valid();
    }

    // The `*_index` scans were deleted in favor of `word::locate_word`; these
    // keep their position pins, now asserted directly against the resolver with
    // the matching flavor / edge / direction. (`inclusive` is the caret
    // geometry; the on-char `End` cases pin the block / vi-`e` reading.)
    #[rstest]
    #[case("abc def ghi", 10, 8)]
    #[case("abc def-ghi", 10, 8)]
    #[case("abc def.ghi", 10, 4)]
    fn locate_unicode_word_left(
        #[case] input: &str,
        #[case] position: usize,
        #[case] expected: usize,
    ) {
        let i = locate_word(
            input,
            position,
            WordKind::Unicode,
            WordEdge::Start,
            Direction::Backward,
        );
        assert_eq!(i, expected);
    }

    #[rstest]
    #[case("abc def ghi", 10, 8)]
    #[case("abc def-ghi", 10, 4)]
    #[case("abc def.ghi", 10, 4)]
    #[case("abc def   i", 10, 4)]
    fn locate_long_word_left(
        #[case] input: &str,
        #[case] position: usize,
        #[case] expected: usize,
    ) {
        let i = locate_word(
            input,
            position,
            WordKind::LongWord,
            WordEdge::Start,
            Direction::Backward,
        );
        assert_eq!(i, expected);
    }

    #[rstest]
    #[case("abc def ghi", 0, 4)]
    #[case("abc-def ghi", 0, 3)]
    #[case("abc.def ghi", 0, 8)]
    fn locate_unicode_word_right_start(
        #[case] input: &str,
        #[case] position: usize,
        #[case] expected: usize,
    ) {
        let i = locate_word(
            input,
            position,
            WordKind::Unicode,
            WordEdge::Start,
            Direction::Forward,
        );
        assert_eq!(i, expected);
    }

    // Big-WORD start, forward — vi `W`. Lowers onto `locate_word(LongWord, Start)`
    // like every other word motion; punctuation fuses into one WORD, and from
    // whitespace it lands on the *next* WORD with no skip (matching vi and the
    // small-word `w`, not the old dedicated scan that jumped a word ahead).
    #[rstest]
    #[case("abc def ghi", 0, 4)]
    #[case("abc-def ghi", 0, 8)] // punctuation kept whole by the big-WORD class
    #[case("abc.def ghi", 0, 8)]
    #[case("  lead trail", 0, 2)] // from whitespace: next WORD, not the one after
    fn locate_big_word_right_start(
        #[case] input: &str,
        #[case] position: usize,
        #[case] expected: usize,
    ) {
        let i = locate_word(
            input,
            position,
            WordKind::LongWord,
            WordEdge::Start,
            Direction::Forward,
        );
        assert_eq!(i, expected);
    }

    // vi-correct divergence from the legacy unicode-word scans: vi treats all
    // punctuation as a word break, but `split_word_bound_indices` keeps
    // `abc.def` as one word (a `.` between letters is unicode "MidNumLet"). This
    // is the deliberate fix the classifier brings — pin the vi value.
    #[test]
    fn locate_word_vi_breaks_on_punctuation() {
        // `w` from start of "abc.def ghi" stops on the `.` (byte 3), not "ghi" (8)
        assert_eq!(
            locate_word(
                "abc.def ghi",
                0,
                WordKind::Word,
                WordEdge::Start,
                Direction::Forward
            ),
            3
        );
        // `b` from "abc def.ghi" end lands on "ghi"'s start (byte 8), not "def" (4)
        assert_eq!(
            locate_word(
                "abc def.ghi",
                10,
                WordKind::Word,
                WordEdge::Start,
                Direction::Backward
            ),
            8
        );
    }

    #[rstest]
    #[case("abc", 0, 1)] // Basic ASCII
    #[case("abc", 1, 2)] // From middle position
    #[case("abc", 2, 3)] // From last char
    #[case("abc", 3, 3)] // From end of string
    #[case("🦀rust", 0, 4)] // Unicode emoji
    #[case("🦀rust", 4, 5)] // After emoji
    #[case("é́", 0, 4)] // Combining characters
    fn test_grapheme_right_index_from_pos(
        #[case] input: &str,
        #[case] position: usize,
        #[case] expected: usize,
    ) {
        let mut line = LineBuffer::new();
        line.insert_str(input);
        assert_eq!(
            line.grapheme_right_index_from_pos(position),
            expected,
            "input: {input:?}, pos: {position}"
        );
    }

    const BRACKET_PAIRS: &[(char, char); 3] = &[('(', ')'), ('[', ']'), ('{', '}')];
    const QUOTE_PAIRS: &[(char, char); 3] = &[('"', '"'), ('\'', '\''), ('`', '`')];
    // Tests for range_inside_current_quote - cursor inside or on the boundary
    #[rstest]
    #[case("foo(bar)baz", 5, BRACKET_PAIRS, Some(4..7))] // cursor on 'a' in "bar"
    #[case("foo[bar]baz", 5, BRACKET_PAIRS, Some(4..7))] // square brackets
    #[case("foo{bar}baz", 5, BRACKET_PAIRS, Some(4..7))] // curly brackets
    #[case("foo(bar(baz)qux)end", 9, BRACKET_PAIRS, Some(8..11))] // cursor on 'a' in "baz", finds inner
    #[case("foo(bar(baz)qux)end", 5, BRACKET_PAIRS, Some(4..15))] // cursor on 'a' in "bar", finds outer
    #[case("foo([bar])baz", 6, BRACKET_PAIRS, Some(5..8))] // mixed bracket types, cursor on 'a' - should find [bar], not (...)
    #[case("foo[(bar)]baz", 6, BRACKET_PAIRS, Some(5..8))] // reversed nesting, cursor on 'a' - should find (bar), not [...]
    #[case("foo(bar)baz", 4, BRACKET_PAIRS, Some(4..7))] // cursor just after opening bracket
    #[case("foo(bar)baz", 7, BRACKET_PAIRS, Some(4..7))] // cursor just before closing bracket
    #[case("foo[]bar", 4, BRACKET_PAIRS, Some(4..4))] // empty square brackets
    #[case("(content)", 0, BRACKET_PAIRS, Some(1..8))] // brackets at buffer start/end
    #[case("a(b)c", 2, BRACKET_PAIRS, Some(2..3))] // minimal case - cursor inside brackets
    #[case(r#"foo("bar")baz"#, 6, BRACKET_PAIRS, Some(4..9))] // quotes inside brackets
    #[case(r#"foo"(bar)"baz"#, 6, BRACKET_PAIRS, Some(5..8))] // brackets inside quotes
    #[case("())", 1, BRACKET_PAIRS, Some(1..1))] // extra closing bracket
    #[case("", 0, BRACKET_PAIRS, None)] // empty buffer
    #[case("(", 0, BRACKET_PAIRS, None)] // single opening bracket
    #[case(")", 0, BRACKET_PAIRS, None)] // single closing bracket
    #[case("", 0, BRACKET_PAIRS, None)] // empty buffer
    #[case(r#"foo"bar"baz"#, 5, QUOTE_PAIRS, Some(4..7))] // cursor on 'a' in "bar"
    #[case("foo'bar'baz", 5, QUOTE_PAIRS, Some(4..7))] // single quotes
    #[case("foo`bar`baz", 5, QUOTE_PAIRS, Some(4..7))] // backticks
    #[case(r#"'foo"baz`bar`taz"baz'"#, 0, QUOTE_PAIRS, Some(1..20))] // backticks
    #[case(r#""foo"'bar'`baz`"#, 0, QUOTE_PAIRS, Some(1..4))] // cursor at start, should find first (double)
    #[case("no quotes here", 5, QUOTE_PAIRS, None)] // no quotes in buffer
    #[case(r#"unclosed "quotes"#, 10, QUOTE_PAIRS, None)] // unmatched quotes
    #[case("", 0, QUOTE_PAIRS, None)] // empty buffer
    fn test_range_inside_current_pair_group(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] pairs: &[(char, char); 3],
        #[case] expected: Option<Range<usize>>,
    ) {
        let mut buf = LineBuffer::from(input);
        buf.set_insertion_point(cursor_pos);
        assert_eq!(buf.range_inside_current_pair_in_group(pairs), expected);
    }

    // Tests for range_inside_next_pair_in_group - cursor before pairs, return range inside next pair if exists
    #[rstest]
    #[case("foo (bar)baz", 1, BRACKET_PAIRS, Some(5..8))] // cursor before brackets
    #[case("foo []bar", 1, BRACKET_PAIRS, Some(5..5))] // cursor before empty brackets
    #[case("(first)(second)", 4, BRACKET_PAIRS, Some(8..14))] // inside first, should find second
    #[case("foo{bar[baz]qux}end", 0, BRACKET_PAIRS, Some(4..15))] // cursor at start, finds outermost
    #[case("foo{bar[baz]qux}end", 1, BRACKET_PAIRS, Some(4..15))] // cursor before nested, finds innermost
    #[case("foo{bar[baz]qux}end", 4, BRACKET_PAIRS, Some(8..11))] // cursor before nested, finds innermost
    #[case("(){}[]", 0, BRACKET_PAIRS, Some(1..1))] // cursor at start, finds first empty pair
    #[case("(){}[]", 2, BRACKET_PAIRS, Some(3..3))] // cursor between pairs, finds next
    #[case("no brackets here", 5, BRACKET_PAIRS, None)] // no brackets found
    #[case("", 0, BRACKET_PAIRS, None)] // empty buffer
    #[case(r#"foo "'bar'" baz"#, 1, QUOTE_PAIRS, Some(5..10))] // cursor before nested quotes
    #[case(r#"foo '' "bar" baz"#, 1, QUOTE_PAIRS, Some(5..5))] // cursor before first quotes
    #[case(r#""foo"'bar`b'az`"#, 1, QUOTE_PAIRS, Some(6..11))] // cursor inside first quotes, find single quotes
    #[case(r#""foo"'bar'`baz`"#, 6, QUOTE_PAIRS, Some(11..14))] // cursor after second quotes, find backticks
    #[case(r#"zaz'foo"b`a`r"baz'zaz"#, 3, QUOTE_PAIRS, Some(4..17))] // range inside outermost nested quotes
    #[case(r#""""#, 0, QUOTE_PAIRS, Some(1..1))] // single quote pair (empty) - should find it ahead
    #[case(r#"""asdf"#, 0, QUOTE_PAIRS, Some(1..1))] // unmatched trailing quote
    #[case(r#""foo"'bar'`baz`"#, 0, QUOTE_PAIRS, Some(1..4))] // cursor at start, should find first quotes
    #[case(r#"foo'bar""#, 1, QUOTE_PAIRS, None)] // mismatched quotes
    #[case("no quotes here", 5, QUOTE_PAIRS, None)] // no quotes in buffer
    #[case("", 0, QUOTE_PAIRS, None)] // empty buffer
    fn test_range_inside_next_pair_in_group(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] pairs: &[(char, char); 3],
        #[case] expected: Option<Range<usize>>,
    ) {
        let mut buf = LineBuffer::from(input);
        buf.set_insertion_point(cursor_pos);
        assert_eq!(buf.range_inside_next_pair_in_group(pairs), expected);
    }

    // Tests for range_inside_current_pair - when cursor is inside a pair
    #[rstest]
    #[case("(abc)", 1, '(', ')', Some(1..4))] // cursor inside simple pair
    #[case("foo(bar)baz", 3, '(', ')', Some(4..7))] // cursor inside pair
    #[case("[abc]", 1, '[', ']', Some(1..4))] // square brackets
    #[case("{abc}", 1, '{', '}', Some(1..4))] // curly brackets
    #[case("foo(🦀bar)baz", 8, '(', ')', Some(4..11))] // emoji inside brackets - cursor inside (on 'b')
    #[case("🦀(bar)🦀", 6, '(', ')', Some(5..8))] // emoji outside brackets - cursor inside
    #[case("()", 1, '(', ')', Some(1..1))] // empty pair
    #[case("foo()bar", 4, '(', ')', Some(4..4))] // empty pair - cursor inside
    // Cases where cursor is not inside any pair
    #[case("(abc)", 0, '(', ')', Some(1..4))] // cursor at start, not inside
    #[case("foo(bar)baz", 2, '(', ')', None)] // cursor before pair
    #[case("foo(bar)baz", 0, '(', ')', None)] // cursor at start of buffer
    #[case("", 0, '(', ')', None)] // empty string
    #[case("no brackets", 5, '(', ')', None)] // no brackets
    #[case("(unclosed", 1, '(', ')', None)] // unclosed bracket
    #[case("unclosed)", 1, '(', ')', None)] // unclosed bracket
    #[case("end of line", 11, '(', ')', None)] // unclosed bracket
    fn test_range_inside_current_pair(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] open_char: char,
        #[case] close_char: char,
        #[case] expected: Option<Range<usize>>,
    ) {
        let mut buf = LineBuffer::from(input);
        buf.set_insertion_point(cursor_pos);
        let result = buf.range_inside_current_pair(open_char, close_char);
        assert_eq!(
            result, expected,
            "Failed for input: '{}', cursor: {}, chars: '{}' '{}'",
            input, cursor_pos, open_char, close_char
        );
    }

    // Tests for range_inside_next_pair - when looking for the next pair forward
    #[rstest]
    #[case("(abc)", 0, '(', ')', Some(1..4))] // cursor at start, find first pair
    #[case("foo(bar)baz", 2, '(', ')', Some(4..7))] // cursor before pair
    #[case("(first)(second)", 4, '(', ')', Some(8..14))] // inside first, should find second
    #[case("()", 0, '(', ')', Some(1..1))] // empty pair
    #[case("foo()bar", 2, '(', ')', Some(4..4))] // empty pair
    #[case("[abc]", 0, '[', ']', Some(1..4))] // square brackets
    #[case("{abc}", 0, '{', '}', Some(1..4))] // curly brackets
    #[case("foo(🦀bar)baz", 0, '(', ')', Some(4..11))] // emoji inside brackets - find from start
    #[case("🦀(bar)🦀", 0, '(', ')', Some(5..8))] // emoji outside brackets - find from start
    #[case("", 0, '(', ')', None)] // empty string
    #[case("no brackets", 5, '(', ')', None)] // no brackets
    #[case("(unclosed", 1, '(', ')', None)] // unclosed bracket
    #[case("(abc)", 4, '(', ')', None)] // cursor after pair, no more pairs
    #[case(r#""""#, 0, '"', '"', Some(1..1))] // single quote pair (empty) - should find it ahead
    #[case(r#"""asdf"#, 0, '"', '"', Some(1..1))] // unmatched quote - should find it ahead
    #[case(r#""foo"'bar'`baz`"#, 0, '"', '"', Some(1..4))] // cursor at start, should find first quotes
    fn test_range_inside_next_pair(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] open_char: char,
        #[case] close_char: char,
        #[case] expected: Option<Range<usize>>,
    ) {
        let mut buf = LineBuffer::from(input);
        buf.set_insertion_point(cursor_pos);
        let result = buf.range_inside_next_pair(open_char, close_char);
        assert_eq!(
            result, expected,
            "Failed for input: '{}', cursor: {}, chars: '{}' '{}'",
            input, cursor_pos, open_char, close_char
        );
    }

    #[rstest]
    // Test next quote is restricted to single line
    #[case("line1\n\"quote\"", 7, '"', '"', None)] // Inside second line quote, no quotes after
    #[case("\"quote\"\nline2", 2, '"', '"', None)] // No next quote on current line
    #[case("line1\n\"quote\"", 6, '"', '"', Some(7..12))] // cursor at start of line 2
    #[case("line1\n\"quote\"", 0, '"', '"', None)] // cursor line 1 doesn't find quote on line 2
    #[case("line1\n\"quote\"", 5, '"', '"', None)] // cursor at end of line 1
    fn test_multiline_next_quote_multiline(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] open_char: char,
        #[case] close_char: char,
        #[case] expected: Option<Range<usize>>,
    ) {
        let mut buf = LineBuffer::from(input);
        buf.set_insertion_point(cursor_pos);
        let result = buf.range_inside_next_pair(open_char, close_char);
        assert_eq!(
            result,
            expected,
            "MULTILINE TEST - Input: {:?}, cursor: {}, chars: '{}' '{}', lines: {:?}",
            input,
            cursor_pos,
            open_char,
            close_char,
            input.lines().collect::<Vec<_>>()
        );
    }

    // Test that range_inside_current_pair work across multiple lines
    #[rstest]
    #[case("line1\n(bracket)", 7, '(', ')', Some(7..14))] // cursor at bracket start on line 2
    #[case("(bracket)\nline2", 2, '(', ')', Some(1..8))] // cursor inside bracket on line 1
    #[case("line1\n(bracket)", 5, '(', ')', None)] // cursor end of line 1
    #[case("(1\ninner\n3)", 4, '(', ')', Some(1..10))] // bracket spanning 3 lines
    #[case("(1\ninner\n3)", 2, '(', ')', Some(1..10))] // bracket spanning 3 lines, cursor end of line 1
    #[case("outer(\ninner(\ndeep\n)\nback\n)", 15, '(', ')', Some(13..19))] // nested multiline brackets
    #[case("outer(\ninner(\ndeep\n)\nback\n)", 8, '(', ')', Some(6..26))] // nested multiline brackets
    #[case("{\nkey: [\n  value\n]\n}", 10, '[', ']', Some(8..17))] // mixed bracket types across lines
    fn test_multiline_bracket_behavior(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] open_char: char,
        #[case] close_char: char,
        #[case] expected: Option<Range<usize>>,
    ) {
        let mut buf = LineBuffer::from(input);
        buf.set_insertion_point(cursor_pos);
        let result = buf.range_inside_current_pair(open_char, close_char);
        assert_eq!(
            result,
            expected,
            "MULTILINE BRACKET TEST - Input: {:?}, cursor: {}, chars: '{}' '{}', lines: {:?}",
            input,
            cursor_pos,
            open_char,
            close_char,
            input.lines().collect::<Vec<_>>()
        );
    }

    // Test next brackets work across multiple lines (unlike quotes which are line-restricted)
    #[rstest]
    #[case("line1\n(bracket)", 2, '(', ')', Some(7..14))] // cursor at bracket start on line 2
    #[case("line1\n(bracket)", 5, '(', ')', Some(7..14))] // cursor end of line 1
    #[case("outer(\ninner(\ndeep\n)\nback\n)", 0, '(', ')', Some(6..26))] // nested multiline brackets
    #[case("outer(\ninner(\ndeep\n)\nback\n)", 8, '(', ')', Some(13..19))] // nested multiline brackets
    fn test_multiline_next_bracket_behavior(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] open_char: char,
        #[case] close_char: char,
        #[case] expected: Option<Range<usize>>,
    ) {
        let mut buf = LineBuffer::from(input);
        buf.set_insertion_point(cursor_pos);
        let result = buf.range_inside_next_pair(open_char, close_char);
        assert_eq!(
            result,
            expected,
            "MULTILINE BRACKET TEST - Input: {:?}, cursor: {}, chars: '{}' '{}', lines: {:?}",
            input,
            cursor_pos,
            open_char,
            close_char,
            input.lines().collect::<Vec<_>>()
        );
    }

    // Unicode safety tests for core pair-finding functionality
    #[rstest]
    #[case("(🦀)", 1, '(', ')', Some(1..5))] // emoji inside brackets
    #[case("🦀(text)🦀", 5, '(', ')', Some(5..9))] // emojis outside brackets
    #[case("(multi👨‍👩‍👧‍👦family)", 1, '(', ')', Some(1..37))] // complex emoji family inside (25 bytes)
    #[case("(åëïöü)", 1, '(', ')', Some(1..11))] // accented characters
    #[case("(mixed🦀åëïtext)", 1, '(', ')', Some(1..20))] // mixed unicode content
    #[case("'🦀emoji🦀'", 1, '\'', '\'', Some(1..14))] // emojis in quotes
    #[case("'mixed👨‍👩‍👧‍👦åëï'", 1, '\'', '\'', Some(1..37))] // complex 25 byte family emoji
    fn test_range_inside_current_pair_unicode_safety(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] open_char: char,
        #[case] close_char: char,
        #[case] expected: Option<Range<usize>>,
    ) {
        let mut buf = LineBuffer::from(input);
        buf.set_insertion_point(cursor_pos);
        let result = buf.range_inside_current_pair(open_char, close_char);
        assert_eq!(result, expected);
        // Verify buffer remains valid after operations
        assert!(buf.is_valid());
    }

    #[rstest]
    #[case("start🦀(content)end", 0, '(', ')', Some(10..17))] // emoji before brackets
    #[case("start(🦀)end", 0, '(', ')', Some(6..10))] // emoji inside brackets to find
    #[case("🦀'text'🦀", 0, '\'', '\'', Some(5..9))] // emoji before quotes
    #[case("start'🦀text🦀'", 0, '\'', '\'', Some(6..18))] // emoji before quotes
    #[case("start'multi👨‍👩‍👧‍👦family'end", 0, '\'', '\'', Some(6..42))] // complex 25 byte family emoji
    #[case("start'👨‍👩‍👧‍👦multifamily'end", 0, '\'', '\'', Some(6..42))] // complex 25 byte family emoji
    fn test_range_inside_next_pair_unicode_safety(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] open_char: char,
        #[case] close_char: char,
        #[case] expected: Option<Range<usize>>,
    ) {
        let mut buf = LineBuffer::from(input);
        buf.set_insertion_point(cursor_pos);
        let result = buf.range_inside_next_pair(open_char, close_char);
        assert_eq!(result, expected);
        // Verify buffer remains valid after operations
        assert!(buf.is_valid());
    }
    // The head sits on opposite ends for the two directions, so this pins that
    // the collapse lands on the start of the deleted range either way.
    #[rstest]
    #[case::forward("foo bar baz", Cursor::new(4, 7), "foo  baz", 4)]
    #[case::backward("foo bar baz", Cursor::new(7, 4), "foo  baz", 4)]
    #[case::forward_multibyte("aäöb", Cursor::new(1, 5), "ab", 1)]
    #[case::backward_multibyte("aäöb", Cursor::new(5, 1), "ab", 1)]
    #[case::to_buffer_end("foo bar", Cursor::new(4, 7), "foo ", 4)]
    #[case::point_is_a_no_op("foo bar", Cursor::point(3), "foo bar", 3)]
    fn delete_selection_collapses_to_range_start(
        #[case] input: &str,
        #[case] cursor: Cursor,
        #[case] expected_buffer: &str,
        #[case] expected_position: usize,
    ) {
        let mut line_buffer = buffer_with(input);
        line_buffer.set_cursor(cursor);

        line_buffer.delete_selection();

        assert_eq!(line_buffer.get_buffer(), expected_buffer);
        assert_eq!(line_buffer.cursor(), Cursor::point(expected_position));
        line_buffer.assert_valid();
    }

    #[rstest]
    #[case::cr_before_lf("\n", '\r', "\r\n", 2)]
    #[case::base_before_combining_mark("\u{0301}", 'e', "e\u{0301}", 3)]
    fn insert_char_snaps_to_grapheme_boundary(
        #[case] initial: &str,
        #[case] ch: char,
        #[case] expected_buffer: &str,
        #[case] expected_pos: usize,
    ) {
        let mut lb = buffer_with(initial);
        lb.set_insertion_point(0);
        lb.insert_char(ch);
        assert_eq!(lb.get_buffer(), expected_buffer);
        assert_eq!(lb.insertion_point(), expected_pos);
        lb.assert_valid();
    }

    #[cfg(feature = "multicursor")]
    mod multicursor_tests {
        use super::*;
        use crate::core_editor::cursor_set::MultiCursor;
        use pretty_assertions::assert_eq;

        fn points(positions: &[usize]) -> Vec<Cursor> {
            positions.iter().copied().map(Cursor::point).collect()
        }

        fn multi_buffer(content: &str, cursors: Vec<Cursor>, primary: usize) -> LineBuffer {
            let mut lb = LineBuffer::from(content);
            *lb.cursors_mut() = MultiCursor::new(cursors, primary).unwrap();
            lb.assert_valid();
            lb
        }

        fn assert_cursors(lb: &LineBuffer, expected_cursors: &[Cursor], expected_primary: usize) {
            assert_eq!(lb.cursors().cursors(), expected_cursors);
            assert_eq!(lb.cursors().primary_index(), expected_primary);
            lb.assert_valid();
        }

        fn assert_state(
            lb: &LineBuffer,
            expected_buffer: &str,
            expected_cursors: &[Cursor],
            expected_primary: usize,
        ) {
            assert_eq!(lb.get_buffer(), expected_buffer);
            assert_cursors(lb, expected_cursors, expected_primary);
        }

        #[test]
        fn multi_cursor_horizontal_and_line_movement() {
            let mut lb = multi_buffer("  foo\n  bar\n  baz", points(&[3, 9, 15]), 1);

            lb.move_right();
            assert_cursors(&lb, &points(&[4, 10, 16]), 1);

            lb.move_left();
            assert_cursors(&lb, &points(&[3, 9, 15]), 1);

            lb.move_to_line_non_blank_start();
            assert_cursors(&lb, &points(&[2, 8, 14]), 1);

            lb.move_to_line_start();
            assert_cursors(&lb, &points(&[0, 6, 12]), 1);

            lb.move_to_line_end();
            assert_cursors(&lb, &points(&[5, 11, 17]), 1);

            // Jumping all cursors to start collapses them into one.
            lb.move_to_start();
            assert_cursors(&lb, &points(&[0]), 0);
        }

        #[test]
        fn multi_cursor_vertical_movement_collides_and_merges() {
            // Line 0: "abcd\n" (0..5), Line 1: "efgh\n" (5..10), Line 2: "ijkl" (10..14)
            let mut lb = multi_buffer("abcd\nefgh\nijkl", points(&[1, 6, 12]), 2);

            // Cursor 0 stays at 1; cursor 1 moves up to 1 and merges; primary (col 2) moves to 7.
            lb.move_line_up();
            assert_cursors(&lb, &points(&[1, 7]), 1);

            // Cursor 0 -> line 1 col 1 (6), cursor 1 -> line 2 col 2 (12).
            lb.move_line_down();
            assert_cursors(&lb, &points(&[6, 12]), 1);
        }

        #[test]
        fn multi_cursor_char_search_movement() {
            let mut lb = multi_buffer("axb\ncxd", points(&[0, 4]), 0);

            assert_eq!(lb.move_right_until('x', true), 1);
            assert_cursors(&lb, &points(&[1, 5]), 0);

            lb.move_to_line_end();
            assert_eq!(lb.move_left_until('x', true), 1);
            assert_cursors(&lb, &points(&[1, 5]), 0);

            lb.move_to_line_start();
            assert_eq!(lb.move_right_before('b', true), 1);
            // Second line has no 'b', so cursor 1 stays at 4.
            assert_cursors(&lb, &points(&[1, 4]), 0);
        }

        #[test]
        fn multi_cursor_insert_char_str_newline_and_utf8() {
            let mut lb = multi_buffer("foo bar baz", points(&[0, 4, 8]), 1);

            lb.insert_char('é');
            assert_state(&lb, "éfoo ébar ébaz", &points(&[2, 8, 14]), 1);

            lb.insert_str("->");
            assert_state(&lb, "é->foo é->bar é->baz", &points(&[4, 12, 20]), 1);

            lb.insert_newline();
            assert_state(&lb, "é->\nfoo é->\nbar é->\nbaz", &points(&[5, 14, 23]), 1);
            assert_eq!(lb.num_lines(), 4);
        }

        #[test]
        fn multi_cursor_deletions_and_selection_delete() {
            let mut lb = multi_buffer(
                "foo bar baz",
                vec![Cursor::new(0, 3), Cursor::new(4, 7), Cursor::point(11)],
                1,
            );
            lb.delete_selection();
            assert_state(&lb, "  baz", &points(&[0, 1, 5]), 1);

            // Overlapping word-right deletions coalesce and merge cursors.
            let mut lb2 = multi_buffer("hello world", points(&[1, 3, 7]), 2);
            lb2.delete_word_right();
            assert_state(&lb2, "h w", &points(&[1, 3]), 1);

            // Multi-line clear_to_line_end with two cursors on line 0 and one on line 1.
            let mut lb3 = multi_buffer("abcdef\nghijkl", points(&[2, 4, 9]), 2);
            lb3.clear_to_line_end();
            assert_state(&lb3, "ab\ngh", &points(&[2, 5]), 1);
        }

        #[test]
        fn multi_cursor_grapheme_and_char_deletions_and_clear_range_safe() {
            let mut lb = multi_buffer("a-b c-d", points(&[1, 5]), 0);
            lb.delete_right_grapheme();
            assert_state(&lb, "ab cd", &points(&[1, 4]), 0);

            lb.delete_left_grapheme();
            assert_state(&lb, "b d", &points(&[0, 2]), 0);

            let mut lb2 = multi_buffer("foo:bar\nbaz:qux", points(&[0, 8]), 1);
            lb2.delete_right_until_char(':', true);
            assert_state(&lb2, "bar\nqux", &points(&[0, 4]), 1);

            // clear_range_safe adjusts all cursors and merges those inside the removed span.
            let mut lb3 = multi_buffer("0123456789", points(&[1, 3, 5, 8]), 3);
            lb3.clear_range_safe(2..6);
            assert_state(&lb3, "016789", &points(&[1, 2, 4]), 2);
        }

        #[test]
        fn multi_cursor_word_and_char_transforms_and_swaps() {
            // Distinct words + two cursors inside the same word ("foo").
            let mut lb = multi_buffer("foo bar baz", points(&[0, 2, 9]), 2);
            lb.uppercase_word();
            assert_state(&lb, "FOO bar BAZ", &points(&[3, 11]), 1);

            let mut lb2 = multi_buffer("aB cD", points(&[0, 1, 3]), 0);
            lb2.switchcase_char();
            assert_state(&lb2, "Ab CD", &points(&[1, 2, 4]), 0);

            let mut lb3 = multi_buffer("one two\nthree four", points(&[0, 8]), 1);
            lb3.swap_words();
            assert_state(&lb3, "two one\nfour three", &points(&[0, 8]), 1);

            let mut lb4 = multi_buffer("abcd", points(&[1, 3]), 0);
            lb4.swap_graphemes();
            assert_state(&lb4, "badc", &points(&[2, 4]), 0);
        }

        #[test]
        fn clear_set_buffer_and_is_valid_across_all_cursors() {
            let mut lb = multi_buffer("café bar", points(&[0, 6]), 1);
            assert!(lb.is_valid());

            // Secondary cursor on an invalid UTF-8 byte boundary (byte 4 is inside 'é').
            *lb.cursors_mut() = MultiCursor::new(points(&[0, 4]), 0).unwrap();
            assert!(!lb.is_valid());

            lb.set_buffer("hello".to_string());
            assert_state(&lb, "hello", &points(&[5]), 0);

            lb.cursors_mut().insert_or_merge(Cursor::point(1));
            assert_eq!(lb.cursors().len(), 2);

            lb.clear();
            assert_state(&lb, "", &points(&[0]), 0);
        }

        #[test]
        fn multi_cursor_insert_char_snaps_to_grapheme_boundary() {
            // Inserting `\r` before two `\n`s produces `\r\n` clusters and snaps
            // each cursor past its cluster.
            let mut lb = multi_buffer("\na\n", points(&[0, 2]), 1);
            lb.insert_char('\r');
            assert_state(&lb, "\r\na\r\n", &points(&[2, 5]), 1);

            // Inserting 'e' before two combining acute accents snaps each cursor
            // past the full `e\u{0301}` (3-byte) grapheme cluster.
            let mut lb2 = multi_buffer("\u{0301}\n\u{0301}", points(&[0, 3]), 0);
            lb2.insert_char('e');
            assert_state(&lb2, "e\u{0301}\ne\u{0301}", &points(&[3, 7]), 0);
        }
    }
}
