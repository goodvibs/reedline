use std::borrow::Cow;
use std::fmt;
use std::ops::Range;

use super::cursor::Cursor;
#[cfg(feature = "multicursor")]
use super::cursor_set::CursorSet;

/// Where a cursor should be placed relative to its edit's post-replacement span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostEditCursor {
    /// Point cursor at the start of the replacement.
    Start,
    /// Point cursor at the end of the replacement.
    End,
    /// Forward selection covering the entire replacement (`start..end`).
    #[allow(dead_code)]
    Select,
    /// Backward selection covering the entire replacement (`end..start`).
    #[allow(dead_code)]
    SelectBackward,
}

impl PostEditCursor {
    pub fn resolve(self, new_range: Range<usize>) -> Cursor {
        match self {
            Self::Start => Cursor::point(new_range.start),
            Self::End => Cursor::point(new_range.end),
            Self::Select => Cursor::new(new_range.start, new_range.end),
            Self::SelectBackward => Cursor::new(new_range.end, new_range.start),
        }
    }
}

/// A single buffer replacement paired with how its cursor should be placed
/// after the edit is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit<'a> {
    pub range: Range<usize>,
    pub replacement: Cow<'a, str>,
    pub cursor: PostEditCursor,
}

#[allow(dead_code)]
impl<'a> Edit<'a> {
    pub fn insert(pos: usize, text: impl Into<Cow<'a, str>>) -> Self {
        Self {
            range: pos..pos,
            replacement: text.into(),
            cursor: PostEditCursor::End,
        }
    }

    pub fn delete(range: Range<usize>) -> Self {
        Self {
            range,
            replacement: Cow::Borrowed(""),
            cursor: PostEditCursor::Start,
        }
    }

    pub fn replace(
        range: Range<usize>,
        text: impl Into<Cow<'a, str>>,
        cursor: PostEditCursor,
    ) -> Self {
        Self {
            range,
            replacement: text.into(),
            cursor,
        }
    }

    pub fn noop(pos: usize) -> Self {
        Self::delete(pos..pos)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionError {
    #[cfg(feature = "multicursor")]
    CursorCountMismatch {
        expected: usize,
        actual: usize,
    },
    RangeOutOfBounds {
        index: usize,
        start: usize,
        end: usize,
        len: usize,
    },
    InvalidCharBoundary {
        index: usize,
        offset: usize,
    },
    #[cfg(feature = "multicursor")]
    Unsorted {
        index: usize,
        prev_start: usize,
        next_start: usize,
    },
    #[cfg(feature = "multicursor")]
    Overlapping {
        index: usize,
        prev_end: usize,
        next_start: usize,
    },
}

impl fmt::Display for TransactionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(feature = "multicursor")]
            Self::CursorCountMismatch { expected, actual } => {
                write!(f, "expected {expected} edits for cursors, got {actual}")
            }
            Self::RangeOutOfBounds {
                index,
                start,
                end,
                len,
            } => write!(
                f,
                "edit {index} range {start}..{end} out of bounds for buffer len {len}"
            ),
            Self::InvalidCharBoundary { index, offset } => {
                write!(
                    f,
                    "edit {index} offset {offset} is not a UTF-8 char boundary"
                )
            }
            #[cfg(feature = "multicursor")]
            Self::Unsorted {
                index,
                prev_start,
                next_start,
            } => write!(
                f,
                "edit {index} starts at {next_start} before previous edit start {prev_start}"
            ),
            #[cfg(feature = "multicursor")]
            Self::Overlapping {
                index,
                prev_end,
                next_start,
            } => write!(
                f,
                "edit {index} starts at {next_start} before previous edit end {prev_end}"
            ),
        }
    }
}

impl std::error::Error for TransactionError {}

fn validate_edit(buf: &str, index: usize, edit: &Edit<'_>) -> Result<(), TransactionError> {
    let Range { start, end } = edit.range;
    let buf_len = buf.len();
    if start > end || end > buf_len {
        return Err(TransactionError::RangeOutOfBounds {
            index,
            start,
            end,
            len: buf_len,
        });
    }
    if !buf.is_char_boundary(start) {
        return Err(TransactionError::InvalidCharBoundary {
            index,
            offset: start,
        });
    }
    if !buf.is_char_boundary(end) {
        return Err(TransactionError::InvalidCharBoundary { index, offset: end });
    }
    Ok(())
}

#[cfg(feature = "multicursor")]
fn validate_edits(
    buf: &str,
    edits: &[Edit<'_>],
    policy: OverlapPolicy,
) -> Result<(), TransactionError> {
    let mut prev_start = 0;
    let mut prev_end = 0;
    for (index, edit) in edits.iter().enumerate() {
        validate_edit(buf, index, edit)?;
        if index > 0 {
            if edit.range.start < prev_start {
                return Err(TransactionError::Unsorted {
                    index,
                    prev_start,
                    next_start: edit.range.start,
                });
            }
            if policy == OverlapPolicy::Reject && edit.range.start < prev_end {
                return Err(TransactionError::Overlapping {
                    index,
                    prev_end,
                    next_start: edit.range.start,
                });
            }
        }
        prev_start = edit.range.start;
        prev_end = edit.range.end;
    }
    Ok(())
}

/// Merge overlapping sorted edits into a disjoint list and return a mapping
/// from each original edit index to its index in the coalesced list.
///
/// Overlapping pure deletions (`replacement.is_empty()`) merge into their union
/// range. Otherwise the earlier edit is kept and the overlapping edit maps to
/// it.
#[cfg(feature = "multicursor")]
fn coalesce_edits<'a>(edits: &[Edit<'a>]) -> (Vec<Edit<'a>>, Vec<usize>) {
    let mut coalesced: Vec<Edit<'a>> = Vec::with_capacity(edits.len());
    let mut edit_to_coalesced: Vec<usize> = Vec::with_capacity(edits.len());

    for edit in edits {
        if let Some(current) = coalesced.last_mut() {
            if edit.range.start < current.range.end {
                if current.replacement.is_empty() && edit.replacement.is_empty() {
                    current.range.end = current.range.end.max(edit.range.end);
                }
                edit_to_coalesced.push(coalesced.len() - 1);
                continue;
            }
        }
        edit_to_coalesced.push(coalesced.len());
        coalesced.push(edit.clone());
    }

    (coalesced, edit_to_coalesced)
}

/// Apply validated, sorted, non-overlapping edits to `buf`, returning the new
/// buffer string and the resolved post-edit [`Cursor`] for each edit.
#[cfg(feature = "multicursor")]
fn apply_disjoint_edits(buf: &str, edits: &[Edit<'_>]) -> (String, Vec<Cursor>) {
    let removed: usize = edits.iter().map(|e| e.range.len()).sum();
    let added: usize = edits.iter().map(|e| e.replacement.len()).sum();
    let mut out = String::with_capacity(buf.len() - removed + added);
    let mut resolved = Vec::with_capacity(edits.len());

    let mut last = 0;
    for edit in edits {
        out.push_str(&buf[last..edit.range.start]);
        let new_start = out.len();
        out.push_str(&edit.replacement);
        let new_end = out.len();
        resolved.push(edit.cursor.resolve(new_start..new_end));
        last = edit.range.end;
    }
    out.push_str(&buf[last..]);

    (out, resolved)
}

/// Validate and apply a single edit to `buf` in place, returning the resolved
/// post-edit [`Cursor`].
///
/// Leaves `buf` untouched if validation fails.
pub fn apply_single_edit(buf: &mut String, edit: &Edit<'_>) -> Result<Cursor, TransactionError> {
    validate_edit(buf, 0, edit)?;
    let new_start = edit.range.start;
    let new_end = new_start + edit.replacement.len();
    buf.replace_range(edit.range.clone(), &edit.replacement);
    Ok(edit.cursor.resolve(new_start..new_end))
}

/// How multi-cursor edits handle overlapping edit ranges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlapPolicy {
    /// Reject any overlapping edits (`prev.range.end > next.range.start`) with
    /// `TransactionError::Overlapping`. Touching ranges are allowed.
    Reject,
    /// Coalesce overlapping sorted edits (`prev.range.start <= next.range.start`):
    /// overlapping pure deletions (`replacement.is_empty()`) merge into their union
    /// range; otherwise the earlier edit is kept and overlapping cursors bind to
    /// its post-edit cursor so `CursorSet::map_all` merges them cleanly.
    Coalesce,
}

/// Atomically apply one edit per cursor in `cursors` to `buf`.
///
/// All edits are validated upfront before any mutation occurs according to
/// `policy` (see [`OverlapPolicy`]).
///
/// After the buffer is updated, each cursor is repositioned according to its
/// edit's [`PostEditCursor`] policy and normalized through [`CursorSet::map_all`]
/// so any newly touching or overlapping cursors merge automatically.
#[cfg(feature = "multicursor")]
pub fn apply_edits<C: CursorSet>(
    buf: &mut String,
    cursors: &mut C,
    edits: &[Edit<'_>],
    policy: OverlapPolicy,
) -> Result<(), TransactionError> {
    if edits.len() != cursors.len() {
        return Err(TransactionError::CursorCountMismatch {
            expected: cursors.len(),
            actual: edits.len(),
        });
    }

    // Fast path for the common single-cursor case: mutate in place with zero
    // extra allocations.
    if let [edit] = edits {
        let cursor = apply_single_edit(buf, edit)?;
        cursors.set_primary(cursor);
        return Ok(());
    }

    validate_edits(buf, edits, policy)?;
    let (out, resolved) = match policy {
        OverlapPolicy::Reject => apply_disjoint_edits(buf, edits),
        OverlapPolicy::Coalesce => {
            let (coalesced, edit_to_coalesced) = coalesce_edits(edits);
            let (out, resolved_coalesced) = apply_disjoint_edits(buf, &coalesced);
            let resolved = edit_to_coalesced
                .into_iter()
                .map(|idx| resolved_coalesced[idx])
                .collect();
            (out, resolved)
        }
    };

    *buf = out;
    let mut iter = resolved.into_iter();
    cursors.map_all(|_| iter.next().expect("validated edits.len() == cursors.len()"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn edit(range: Range<usize>, replacement: &str, cursor: PostEditCursor) -> Edit<'_> {
        Edit::replace(range, replacement, cursor)
    }

    #[rstest]
    #[case::start_non_empty(PostEditCursor::Start, 2..5, Cursor::point(2))]
    #[case::end_non_empty(PostEditCursor::End, 2..5, Cursor::point(5))]
    #[case::select_non_empty(PostEditCursor::Select, 2..5, Cursor::new(2, 5))]
    #[case::select_backward_non_empty(PostEditCursor::SelectBackward, 2..5, Cursor::new(5, 2))]
    #[case::start_empty(PostEditCursor::Start, 3..3, Cursor::point(3))]
    #[case::end_empty(PostEditCursor::End, 3..3, Cursor::point(3))]
    #[case::select_empty(PostEditCursor::Select, 3..3, Cursor::point(3))]
    #[case::select_backward_empty(PostEditCursor::SelectBackward, 3..3, Cursor::point(3))]
    fn post_edit_cursor_resolve(
        #[case] mode: PostEditCursor,
        #[case] range: Range<usize>,
        #[case] expected: Cursor,
    ) {
        assert_eq!(mode.resolve(range), expected);
    }

    #[rstest]
    #[case::valid_range("café", 0..3, Ok(()))]
    #[case::valid_empty_at_eof("café", 5..5, Ok(()))]
    #[case::end_out_of_bounds(
        "hello",
        2..6,
        Err(TransactionError::RangeOutOfBounds { index: 0, start: 2, end: 6, len: 5 }),
    )]
    #[case::inverted_range(
        "hello",
        Range { start: 4, end: 2 },
        Err(TransactionError::RangeOutOfBounds { index: 0, start: 4, end: 2, len: 5 }),
    )]
    #[case::invalid_start_boundary(
        "café",
        4..5,
        Err(TransactionError::InvalidCharBoundary { index: 0, offset: 4 }),
    )]
    #[case::invalid_end_boundary(
        "café",
        3..4,
        Err(TransactionError::InvalidCharBoundary { index: 0, offset: 4 }),
    )]
    fn validate_edit_cases(
        #[case] buf: &str,
        #[case] range: Range<usize>,
        #[case] expected: Result<(), TransactionError>,
    ) {
        assert_eq!(
            validate_edit(buf, 0, &edit(range, "x", PostEditCursor::End)),
            expected
        );
    }

    #[test]
    fn apply_single_edit_and_atomicity() {
        let mut buf = String::from("abcde");
        let cursor = apply_single_edit(&mut buf, &edit(1..3, "XYZ", PostEditCursor::Select)).unwrap();
        assert_eq!(buf, "aXYZde");
        assert_eq!(cursor, Cursor::new(1, 4));

        assert_eq!(
            apply_single_edit(&mut buf, &edit(0..99, "!", PostEditCursor::End)),
            Err(TransactionError::RangeOutOfBounds {
                index: 0,
                start: 0,
                end: 99,
                len: 6,
            })
        );
        assert_eq!(buf, "aXYZde");
    }

    #[cfg(feature = "multicursor")]
    mod multi_edit_tests {
        use super::*;
        use crate::core_editor::cursor_set::{MultiCursor, SingleCursor};

        #[rstest]
        #[case::empty("abcdef", vec![], Ok(()))]
        #[case::single("abcdef", vec![1..3], Ok(()))]
        #[case::disjoint("abcdef", vec![0..2, 4..6], Ok(()))]
        #[case::touching_and_zero_width("abcdef", vec![0..2, 2..4, 4..4], Ok(()))]
        #[case::overlapping(
            "abcdef",
            vec![0..3, 2..5],
            Err(TransactionError::Overlapping { index: 1, prev_end: 3, next_start: 2 }),
        )]
        #[case::unsorted(
            "abcdef",
            vec![4..6, 0..2],
            Err(TransactionError::Unsorted { index: 1, prev_start: 4, next_start: 0 }),
        )]
        #[case::inner_out_of_bounds(
            "abcd",
            vec![0..2, 2..6],
            Err(TransactionError::RangeOutOfBounds { index: 1, start: 2, end: 6, len: 4 }),
        )]
        fn validate_disjoint_edits_cases(
            #[case] buf: &str,
            #[case] ranges: Vec<Range<usize>>,
            #[case] expected: Result<(), TransactionError>,
        ) {
            let edits: Vec<_> = ranges
                .into_iter()
                .map(|r| edit(r, "X", PostEditCursor::End))
                .collect();
            assert_eq!(validate_edits(buf, &edits, OverlapPolicy::Reject), expected);
        }

        #[rstest]
        #[case::empty("abcdef", vec![], Ok(()))]
        #[case::single("abcdef", vec![1..3], Ok(()))]
        #[case::disjoint("abcdef", vec![0..2, 4..6], Ok(()))]
        #[case::touching("abcdef", vec![0..2, 2..4], Ok(()))]
        #[case::overlapping_non_decreasing_starts("abcdef", vec![1..4, 1..3, 2..5], Ok(()))]
        #[case::descending_start(
            "abcdef",
            vec![3..5, 1..2],
            Err(TransactionError::Unsorted { index: 1, prev_start: 3, next_start: 1 }),
        )]
        #[case::inner_invalid_boundary(
            "café",
            vec![0..2, 3..4],
            Err(TransactionError::InvalidCharBoundary { index: 1, offset: 4 }),
        )]
        fn validate_sorted_edits_cases(
            #[case] buf: &str,
            #[case] ranges: Vec<Range<usize>>,
            #[case] expected: Result<(), TransactionError>,
        ) {
            let edits: Vec<_> = ranges
                .into_iter()
                .map(|r| edit(r, "", PostEditCursor::Start))
                .collect();
            assert_eq!(
                validate_edits(buf, &edits, OverlapPolicy::Coalesce),
                expected
            );
        }

        #[rstest]
        #[case::disjoint_deletes(
            vec![(0..2, ""), (4..6, "")],
            vec![(0..2, ""), (4..6, "")],
            vec![0, 1],
        )]
        #[case::touching_deletes(
            vec![(1..3, ""), (3..5, "")],
            vec![(1..3, ""), (3..5, "")],
            vec![0, 1],
        )]
        #[case::touching_zero_width(
            vec![(5..5, ""), (5..5, "")],
            vec![(5..5, ""), (5..5, "")],
            vec![0, 1],
        )]
        #[case::partial_overlap_delete_delete(
            vec![(1..4, ""), (2..5, "")],
            vec![(1..5, "")],
            vec![0, 0],
        )]
        #[case::contained_delete_delete(
            vec![(1..6, ""), (2..4, "")],
            vec![(1..6, "")],
            vec![0, 0],
        )]
        #[case::partial_overlap_delete_replace(
            vec![(1..4, ""), (2..5, "X")],
            vec![(1..4, "")],
            vec![0, 0],
        )]
        #[case::contained_delete_replace(
            vec![(1..6, ""), (2..4, "X")],
            vec![(1..6, "")],
            vec![0, 0],
        )]
        #[case::partial_overlap_replace_delete(
            vec![(1..4, "X"), (2..5, "")],
            vec![(1..4, "X")],
            vec![0, 0],
        )]
        #[case::contained_replace_delete(
            vec![(1..6, "X"), (2..4, "")],
            vec![(1..6, "X")],
            vec![0, 0],
        )]
        #[case::partial_overlap_replace_replace(
            vec![(0..2, "ba"), (1..3, "cb")],
            vec![(0..2, "ba")],
            vec![0, 0],
        )]
        #[case::contained_replace_replace(
            vec![(0..4, "X"), (1..3, "Y")],
            vec![(0..4, "X")],
            vec![0, 0],
        )]
        #[case::chain_overlap_then_touching(
            vec![(1..4, ""), (2..5, ""), (5..6, "")],
            vec![(1..5, ""), (5..6, "")],
            vec![0, 0, 1],
        )]
        fn coalesce_edits_cases(
            #[case] input: Vec<(Range<usize>, &str)>,
            #[case] expected_edits: Vec<(Range<usize>, &str)>,
            #[case] expected_map: Vec<usize>,
        ) {
            fn to_edits<'a>(specs: Vec<(Range<usize>, &'a str)>) -> Vec<Edit<'a>> {
                specs
                    .into_iter()
                    .map(|(r, s)| edit(r, s, PostEditCursor::Start))
                    .collect()
            }
            let (coalesced, mapping) = coalesce_edits(&to_edits(input));
            assert_eq!(coalesced, to_edits(expected_edits));
            assert_eq!(mapping, expected_map);
        }

        #[rstest]
        #[case::point_inserts(
            "foo bar baz",
            vec![
                (0..0, ">>", PostEditCursor::End),
                (4..4, ">>", PostEditCursor::End),
                (8..8, ">>", PostEditCursor::End),
            ],
            ">>foo >>bar >>baz",
            vec![Cursor::point(2), Cursor::point(8), Cursor::point(14)],
        )]
        #[case::mixed_grow_shrink_multibyte_utf8(
            "α β γ",
            vec![
                (0..2, "alpha", PostEditCursor::Select),
                (3..5, "b", PostEditCursor::Start),
                (6..8, "γ!", PostEditCursor::SelectBackward),
            ],
            "alpha b γ!",
            vec![Cursor::new(0, 5), Cursor::point(6), Cursor::new(11, 8)],
        )]
        #[case::touching_deletes(
            "abcdef",
            vec![
                (1..3, "", PostEditCursor::Start),
                (3..5, "", PostEditCursor::Start),
            ],
            "af",
            vec![Cursor::point(1), Cursor::point(1)],
        )]
        fn apply_disjoint_edits_cases(
            #[case] buf: &str,
            #[case] specs: Vec<(Range<usize>, &str, PostEditCursor)>,
            #[case] expected_buf: &str,
            #[case] expected_cursors: Vec<Cursor>,
        ) {
            let edits: Vec<_> = specs.into_iter().map(|(r, s, m)| edit(r, s, m)).collect();
            let (out, resolved) = apply_disjoint_edits(buf, &edits);
            assert_eq!(out, expected_buf);
            assert_eq!(resolved, expected_cursors);
        }

        #[rstest]
        #[case::too_few(vec![], 0)]
        #[case::too_many(vec![0..1, 2..3], 2)]
        fn apply_edits_cursor_count_mismatch_is_atomic(
            #[case] ranges: Vec<Range<usize>>,
            #[case] actual: usize,
        ) {
            let mut buf = String::from("hello");
            let mut cursors = SingleCursor::default();
            cursors.set_primary(Cursor::point(2));

            let edits: Vec<_> = ranges
                .into_iter()
                .map(|r| edit(r, "a", PostEditCursor::End))
                .collect();
            assert_eq!(
                apply_edits(&mut buf, &mut cursors, &edits, OverlapPolicy::Reject),
                Err(TransactionError::CursorCountMismatch {
                    expected: 1,
                    actual,
                })
            );
            assert_eq!(buf, "hello");
            assert_eq!(cursors.primary(), Cursor::point(2));
        }

        #[test]
        fn apply_edits_single_cursor_fast_path_and_atomicity() {
            let mut buf = String::from("abcde");
            let mut cursors = SingleCursor::default();
            cursors.set_primary(Cursor::new(1, 3));

            apply_edits(
                &mut buf,
                &mut cursors,
                &[edit(1..3, "XYZ", PostEditCursor::Select)],
                OverlapPolicy::Reject,
            )
            .unwrap();
            assert_eq!(buf, "aXYZde");
            assert_eq!(cursors.primary(), Cursor::new(1, 4));

            // Validation error leaves buffer and cursor untouched.
            assert_eq!(
                apply_edits(
                    &mut buf,
                    &mut cursors,
                    &[edit(0..99, "!", PostEditCursor::End)],
                    OverlapPolicy::Reject,
                ),
                Err(TransactionError::RangeOutOfBounds {
                    index: 0,
                    start: 0,
                    end: 99,
                    len: 6,
                })
            );
            assert_eq!(buf, "aXYZde");
            assert_eq!(cursors.primary(), Cursor::new(1, 4));
        }

        #[test]
        fn reject_policy_applies_merges_touching_and_tracks_primary() {
            // Edits 0 ("aa " -> "X", Forward) and 1 ("bb" -> "YY", Backward, primary)
            // touch at byte 1 after splice and merge into 0..3 with primary's direction.
            let mut buf = String::from("aa bb cc");
            let mut cursors = MultiCursor::new(
                vec![Cursor::new(0, 2), Cursor::new(3, 5), Cursor::new(6, 8)],
                1,
            )
            .unwrap();

            apply_edits(
                &mut buf,
                &mut cursors,
                &[
                    edit(0..3, "X", PostEditCursor::Select),
                    edit(3..5, "YY", PostEditCursor::SelectBackward),
                    edit(6..8, "Z", PostEditCursor::Select),
                ],
                OverlapPolicy::Reject,
            )
            .unwrap();

            assert_eq!(buf, "XYY Z");
            assert_eq!(cursors.cursors(), &[Cursor::new(3, 0), Cursor::new(4, 5)]);
            assert_eq!(cursors.primary_index(), 0);
        }

        #[rstest]
        #[case::overlapping(
            OverlapPolicy::Reject,
            vec![0..3, 2..5],
            TransactionError::Overlapping { index: 1, prev_end: 3, next_start: 2 },
        )]
        #[case::unsorted_reject(
            OverlapPolicy::Reject,
            vec![4..6, 0..2],
            TransactionError::Unsorted { index: 1, prev_start: 4, next_start: 0 },
        )]
        #[case::unsorted_coalesce(
            OverlapPolicy::Coalesce,
            vec![3..5, 1..2],
            TransactionError::Unsorted { index: 1, prev_start: 3, next_start: 1 },
        )]
        fn apply_edits_error_is_atomic(
            #[case] policy: OverlapPolicy,
            #[case] ranges: Vec<Range<usize>>,
            #[case] expected_err: TransactionError,
        ) {
            let mut buf = String::from("abcdef");
            let mut cursors =
                MultiCursor::new(vec![Cursor::new(0, 3), Cursor::new(4, 6)], 1).unwrap();
            let orig = cursors.clone();
            let edits: Vec<_> = ranges
                .into_iter()
                .map(|r| edit(r, "X", PostEditCursor::End))
                .collect();

            assert_eq!(
                apply_edits(&mut buf, &mut cursors, &edits, policy),
                Err(expected_err)
            );
            assert_eq!(buf, "abcdef");
            assert_eq!(cursors, orig);
        }

        #[test]
        fn coalesce_policy_merges_overlaps_and_tracks_primary() {
            // Cursor 0 deletes 1..4, cursor 1 (primary) deletes 2..5 (coalesced to 1..5),
            // cursor 2 inserts "!" at 6..6.
            let mut buf = String::from("abcdef");
            let mut cursors = MultiCursor::new(
                vec![Cursor::point(1), Cursor::point(2), Cursor::point(6)],
                1,
            )
            .unwrap();

            apply_edits(
                &mut buf,
                &mut cursors,
                &[
                    edit(1..4, "", PostEditCursor::Start),
                    edit(2..5, "", PostEditCursor::Start),
                    edit(6..6, "!", PostEditCursor::End),
                ],
                OverlapPolicy::Coalesce,
            )
            .unwrap();

            assert_eq!(buf, "af!");
            assert_eq!(cursors.cursors(), &[Cursor::point(1), Cursor::point(3)]);
            assert_eq!(cursors.primary_index(), 0);
        }
    }
}
