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
}
