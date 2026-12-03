//! Line-boundary math for `&str` buffers — the shared substrate every
//! line-aware consumer resolves through.
//!
//! Motions (`resolve_motion`), the linewise operator snap (`Editor::operate`),
//! and the [`LineBuffer`](super::LineBuffer) accessors all delegate here, so
//! line-start/line-end semantics (including CRLF handling) live in one place
//! instead of drifting across hand-rolled `find`/`rfind` copies.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use super::graphemes::prev_grapheme_boundary;
#[cfg(feature = "multicursor")]
use super::Cursor;
#[cfg(feature = "multicursor")]
use crate::Direction;

/// Byte offset of the first character of the line containing `pos`.
///
/// Returns 0 for the first line.
pub(crate) fn start_of_line(buf: &str, pos: usize) -> usize {
    buf[..pos].rfind('\n').map_or(0, |i| i + 1)
    // str is guaranteed to be utf8, thus \n is safe to assume 1 byte long
}

/// Byte offset where the line containing `pos` ends, *excluding* the line
/// terminator: the position of the `\n` — or of the `\r` in a `\r\n` pair —
/// or `buf.len()` when the line is unterminated.
pub(crate) fn end_of_line(buf: &str, pos: usize) -> usize {
    match buf[pos..].find('\n') {
        None => buf.len(),
        Some(i) => {
            let newline = pos + i;
            if newline > 0 && buf.as_bytes().get(newline - 1) == Some(&b'\r') {
                newline - 1
            } else {
                newline
            }
        }
    }
}

/// Byte offset of the first non-whitespace character on the line containing
/// `pos`, or `None` when the line is blank.
///
/// Bounding the search to the line is what makes the `None` reachable.
/// [`LineBuffer::line_non_blank_start_index`](super::LineBuffer::line_non_blank_start_index)
/// searches on into the buffer and settles for the terminator, so it *moves* on
/// a blank line. The bound also keeps a `\r\n`'s `\r` out of the haystack.
pub(crate) fn first_non_blank(buf: &str, pos: usize) -> Option<usize> {
    let start = start_of_line(buf, pos);
    buf[start..end_of_line(buf, pos)]
        .find(|c: char| !c.is_whitespace())
        // `find` reports into the slice, not the buffer.
        .map(|offset| start + offset)
}

/// Byte offset just past the `\n` terminating the line containing `pos`, or
/// `None` when the line is unterminated (there is no line below).
pub(crate) fn start_of_next_line(buf: &str, pos: usize) -> Option<usize> {
    buf[pos..].find('\n').map(|i| pos + i + 1)
}

/// Exclusive byte range covering the line containing `pos`, including any
/// trailing `\r\n` or `\n` terminator.
pub(crate) fn line_range(buf: &str, pos: usize) -> Range<usize> {
    let start = start_of_line(buf, pos);
    let end = start_of_next_line(buf, pos).unwrap_or(buf.len());
    start..end
}

/// Byte offset of the first non-whitespace character on the line containing
/// `pos`, or the line's terminating `\n` / buffer end when blank.
pub(crate) fn non_blank_start_or_eol(buf: &str, pos: usize) -> usize {
    let line_start = start_of_line(buf, pos);
    buf[line_start..]
        .find(|c: char| !c.is_whitespace() || c == '\n')
        .map_or(buf.len(), |offset| line_start + offset)
}

/// Whether `caret` sits on the first line of `buf`.
pub(crate) fn is_at_first_line(buf: &str, caret: usize) -> bool {
    !buf[0..caret].contains('\n')
}

/// Whether `caret` sits on the last line of `buf`.
pub(crate) fn is_at_last_line(buf: &str, caret: usize) -> bool {
    !buf[caret..].contains('\n')
}

fn caret_column(buf: &str, caret: usize) -> (Range<usize>, usize) {
    let line = line_range(buf, caret);
    let col = buf[line.start..caret].graphemes(true).count();
    (line, col)
}

/// Byte offset one line up at `caret`'s grapheme column, or `None` on the first
/// line.
pub(crate) fn line_up_target(buf: &str, caret: usize) -> Option<usize> {
    if is_at_first_line(buf, caret) {
        return None;
    }
    let (cur, col) = caret_column(buf, caret);
    // The previous line is the one ending at this line's start; step back
    // over the `\n` (or `\r\n`) to land in it.
    let prev = line_range(buf, prev_grapheme_boundary(buf, cur.start));
    let line = &buf[prev.clone()];
    // Clamp to the line's last grapheme when it is shorter than the column.
    Some(
        line.grapheme_indices(true)
            .take(col + 1)
            .last()
            .map_or(prev.start, |(i, _)| i + prev.start),
    )
}

/// Byte offset one line down at `caret`'s grapheme column, or `None` on the last
/// line.
pub(crate) fn line_down_target(buf: &str, caret: usize) -> Option<usize> {
    if is_at_last_line(buf, caret) {
        return None;
    }
    let (cur, col) = caret_column(buf, caret);
    // The current line's exclusive range already starts the next line.
    let next = line_range(buf, cur.end);
    let line = &buf[next.clone()];
    // A short last line (no trailing `\n`) falls back to its content end.
    Some(
        line.grapheme_indices(true)
            .nth(col)
            .map_or_else(|| end_of_line(buf, next.start), |(i, _)| i + next.start),
    )
}

#[cfg(feature = "multicursor")]
struct LineSpan {
    start: usize,
    content_end: usize,
    end: usize,
}

#[cfg(feature = "multicursor")]
enum LinePos {
    /// Grapheme column within the line's content (clamped to `content_end`).
    Column(usize),
    /// Past the line's terminator (`\n` or `\r\n`).
    PastTerminator,
}

#[cfg(feature = "multicursor")]
impl LineSpan {
    fn containing(buf: &str, pos: usize) -> Self {
        let range = line_range(buf, pos);
        Self {
            start: range.start,
            content_end: end_of_line(buf, range.start),
            end: range.end,
        }
    }

    fn adjacent(&self, buf: &str, direction: Direction) -> Option<Self> {
        match direction {
            Direction::Forward => {
                (!is_at_last_line(buf, self.start)).then(|| Self::containing(buf, self.end))
            }
            Direction::Backward => (!is_at_first_line(buf, self.start))
                .then(|| Self::containing(buf, prev_grapheme_boundary(buf, self.start))),
        }
    }

    fn column_of(&self, buf: &str, byte: usize) -> usize {
        buf[self.start..byte.min(self.content_end)]
            .graphemes(true)
            .count()
    }

    fn byte_at(&self, buf: &str, pos: LinePos) -> usize {
        match pos {
            LinePos::PastTerminator => self.end,
            LinePos::Column(col) => buf[self.start..self.content_end]
                .grapheme_indices(true)
                .nth(col)
                .map_or(self.content_end, |(i, _)| self.start + i),
        }
    }
}

#[cfg(feature = "multicursor")]
fn source_line_for(buf: &str, cursor: Cursor, direction: Direction) -> LineSpan {
    let probe = match direction {
        // `cursor.end()` is exclusive, so step back one grapheme to keep a
        // selection ending right after `\n` on its own line rather than the next.
        Direction::Forward if !cursor.is_empty() => prev_grapheme_boundary(buf, cursor.end()),
        _ => cursor.start(),
    };
    LineSpan::containing(buf, probe)
}

/// Project `cursor` onto the adjacent line in `direction`, preserving grapheme
/// columns (clamped to the target line's content end) and cursor direction.
///
/// For multi-line selections, projects from the edge line in `direction`
/// (`end()` line for `Forward`, `start()` line for `Backward`). Returns `None`
/// if already at the first/last line of `buf`.
#[cfg(feature = "multicursor")]
pub(crate) fn copy_cursor_to_line(
    buf: &str,
    cursor: Cursor,
    direction: Direction,
) -> Option<Cursor> {
    let source = source_line_for(buf, cursor, direction);
    let target = source.adjacent(buf, direction)?;

    // Restrict multi-line cursors to the portion lying on `source`.
    let start_byte = cursor.start().clamp(source.start, source.end);
    let end_byte = cursor.end().clamp(source.start, source.end);

    let start_pos = LinePos::Column(source.column_of(buf, start_byte));
    let end_pos = if !cursor.is_empty() && end_byte > source.content_end {
        LinePos::PastTerminator
    } else {
        LinePos::Column(source.column_of(buf, end_byte))
    };

    let new_start = target.byte_at(buf, start_pos);
    let new_end = target.byte_at(buf, end_pos);
    Some(Cursor::new(new_start, new_end).with_direction(cursor.direction()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // "ab\ncd\nef": a0 b1 \n2 c3 d4 \n5 e6 f7

    #[test]
    fn start_of_line_finds_current_line() {
        assert_eq!(start_of_line("ab\ncd\nef", 0), 0);
        assert_eq!(start_of_line("ab\ncd\nef", 2), 0); // on the \n itself
        assert_eq!(start_of_line("ab\ncd\nef", 4), 3);
        assert_eq!(start_of_line("ab\ncd\nef", 8), 6);
    }

    #[test]
    fn end_of_line_stops_at_newline_or_buffer_end() {
        assert_eq!(end_of_line("ab\ncd\nef", 0), 2);
        assert_eq!(end_of_line("ab\ncd\nef", 4), 5);
        assert_eq!(end_of_line("ab\ncd\nef", 7), 8); // unterminated last line
    }

    #[test]
    fn end_of_line_backs_over_carriage_return() {
        // CRLF terminator: the line's content ends before the \r, not the \n.
        assert_eq!(end_of_line("ab\r\ncd", 0), 2);
        assert_eq!(end_of_line("ab\r\ncd", 5), 6);
    }

    #[test]
    fn first_non_blank_finds_the_indent_end() {
        assert_eq!(first_non_blank("    foo", 0), Some(4));
        assert_eq!(first_non_blank("foo", 0), Some(0)); // unindented
        assert_eq!(first_non_blank("\t\tfoo", 0), Some(2)); // tabs count as blank
        assert_eq!(first_non_blank("    foo", 6), Some(4)); // origin past the indent
    }

    #[test]
    fn first_non_blank_reports_into_the_buffer_not_the_line() {
        // "ab\n  cd": a0 b1 \n2 ' '3 ' '4 c5 d6. `find` reports into the sliced
        // line, so only a later line catches a missing shift back.
        assert_eq!(first_non_blank("ab\n  cd", 3), Some(5));
        assert_eq!(first_non_blank("ab\n  cd", 6), Some(5));
    }

    #[test]
    fn first_non_blank_is_none_on_a_blank_line() {
        // The point of the bound: never report the *next* line's first
        // non-blank.
        assert_eq!(first_non_blank("   \nfoo", 0), None);
        assert_eq!(first_non_blank("", 0), None);
        assert_eq!(first_non_blank("   ", 1), None); // unterminated blank line
        assert_eq!(first_non_blank("foo\n\nbar", 4), None); // empty middle line
    }

    #[test]
    fn first_non_blank_ignores_a_carriage_return() {
        // `end_of_line` keeps the \r out, so a CRLF blank line reads as blank.
        assert_eq!(first_non_blank("   \r\nfoo", 0), None);
        assert_eq!(first_non_blank("  ab\r\ncd", 0), Some(2));
    }

    #[test]
    fn start_of_next_line_is_none_on_last_line() {
        assert_eq!(start_of_next_line("ab\ncd", 0), Some(3));
        assert_eq!(start_of_next_line("ab\ncd", 4), None);
        assert_eq!(start_of_next_line("ab\r\ncd", 0), Some(4));
    }

    #[cfg(feature = "multicursor")]
    #[test]
    fn copy_cursor_to_line_forward_and_backward() {
        let buf = "abcd\nefgh\nijkl";
        // Forward range: "bc" (1..3) -> "fg" (6..8)
        assert_eq!(
            copy_cursor_to_line(buf, Cursor::new(1, 3), Direction::Forward),
            Some(Cursor::new(6, 8))
        );
        // Backward selection preserves direction: "cb" (8..6) -> "bc" (3..1)
        assert_eq!(
            copy_cursor_to_line(buf, Cursor::new(8, 6), Direction::Backward),
            Some(Cursor::new(3, 1))
        );
        // Point cursor
        assert_eq!(
            copy_cursor_to_line(buf, Cursor::point(2), Direction::Forward),
            Some(Cursor::point(7))
        );
        // Buffer edges return None
        assert_eq!(
            copy_cursor_to_line(buf, Cursor::new(0, 2), Direction::Backward),
            None
        );
        assert_eq!(
            copy_cursor_to_line(buf, Cursor::new(10, 12), Direction::Forward),
            None
        );
    }

    #[cfg(feature = "multicursor")]
    #[test]
    fn copy_cursor_to_line_clamps_short_and_empty_lines() {
        // Target line shorter than selection end
        assert_eq!(
            copy_cursor_to_line("abcd\nef", Cursor::new(1, 4), Direction::Forward),
            Some(Cursor::new(6, 7))
        );
        // Target line shorter than selection start -> point at target content end
        assert_eq!(
            copy_cursor_to_line("abcd\ne", Cursor::new(2, 4), Direction::Forward),
            Some(Cursor::point(6))
        );
        // Empty target line -> point at empty line start
        assert_eq!(
            copy_cursor_to_line("abcd\n\nefgh", Cursor::new(1, 3), Direction::Forward),
            Some(Cursor::point(5))
        );
    }

    #[cfg(feature = "multicursor")]
    #[test]
    fn copy_cursor_to_line_crlf_and_full_line_selection() {
        let buf = "foo\r\nbar\r\nbaz";
        // Full-line selection including \r\n projects to next line including \r\n
        assert_eq!(
            copy_cursor_to_line(buf, Cursor::new(0, 5), Direction::Forward),
            Some(Cursor::new(5, 10))
        );
        // From second line to unterminated last line
        assert_eq!(
            copy_cursor_to_line(buf, Cursor::new(5, 10), Direction::Forward),
            Some(Cursor::new(10, 13))
        );
    }

    #[cfg(feature = "multicursor")]
    #[test]
    fn copy_cursor_to_line_grapheme_columns_and_multiline_cursor() {
        // "café" has 4 graphemes (é is 2 bytes: 3..5); col 3..4 is "é"
        // "xyzw" has 4 ASCII bytes (6..10); col 3..4 is "w" (9..10)
        assert_eq!(
            copy_cursor_to_line("café\nxyzw", Cursor::new(3, 5), Direction::Forward),
            Some(Cursor::new(9, 10))
        );
        // Multi-line selection projects from its edge line in `direction`
        let buf = "aa\nbb\ncc\ndd";
        assert_eq!(
            copy_cursor_to_line(buf, Cursor::new(3, 8), Direction::Forward),
            Some(Cursor::new(9, 11))
        );
        assert_eq!(
            copy_cursor_to_line(buf, Cursor::new(3, 8), Direction::Backward),
            Some(Cursor::new(0, 3))
        );
    }
}
