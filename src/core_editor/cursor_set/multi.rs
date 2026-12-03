use std::fmt;
use std::ops::Range;

use super::{CursorSet, SingleCursor};
use crate::core_editor::cursor::{Cursor, Direction};
use crate::core_editor::transaction::{
    apply_edits, apply_single_edit, Edit, OverlapPolicy, TransactionError,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum MultiCursorError {
    Empty,
    PrimaryOutOfBounds { primary: usize, len: usize },
    IndexOutOfBounds { index: usize, len: usize },
    CannotRemoveLastCursor,
    UnsortedOrOverlapping,
}

impl fmt::Display for MultiCursorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "expected at least one cursor"),
            Self::PrimaryOutOfBounds { primary, len } => {
                write!(f, "primary index {primary} out of bounds for {len} cursors")
            }
            Self::IndexOutOfBounds { index, len } => {
                write!(f, "cursor index {index} out of bounds for {len} cursors")
            }
            Self::CannotRemoveLastCursor => write!(f, "cannot remove the last remaining cursor"),
            Self::UnsortedOrOverlapping => {
                write!(f, "cursors must be sorted and strictly non-overlapping")
            }
        }
    }
}

impl std::error::Error for MultiCursorError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiCursor {
    cursors: Vec<Cursor>,
    primary_index: usize,
}

impl Default for MultiCursor {
    fn default() -> Self {
        Self::from(Cursor::default())
    }
}

impl From<Cursor> for MultiCursor {
    fn from(cursor: Cursor) -> Self {
        Self {
            cursors: vec![cursor],
            primary_index: 0,
        }
    }
}

impl From<SingleCursor> for MultiCursor {
    fn from(single: SingleCursor) -> Self {
        Self::from(single.primary())
    }
}

fn merged(left: Cursor, right: Cursor, direction: Direction) -> Cursor {
    Cursor::new(left.start().min(right.start()), left.end().max(right.end()))
        .with_direction(direction)
}

fn cursors_strictly_sorted(cursors: &[Cursor]) -> bool {
    cursors.windows(2).all(|w| w[0].end() < w[1].start())
}

fn merge_range(cursors: &[Cursor], new: Cursor) -> Range<usize> {
    let start_match = cursors.binary_search_by_key(&new.start(), |&cursor| cursor.end());
    let end_match = cursors.binary_search_by_key(&new.end(), |&cursor| cursor.start());

    let start = start_match.unwrap_or_else(|e| e);
    let end = match end_match {
        Ok(e) => e + 1,
        Err(e) => e,
    };

    start..end
}

fn merge_cursors(overlapping: &[Cursor], new: Cursor) -> Cursor {
    let mut to_be_added = new;
    let direction = to_be_added.direction();

    if let Some(&first) = overlapping.first() {
        to_be_added = merged(to_be_added, first, direction);
    }
    if let Some(&last) = overlapping.last() {
        to_be_added = merged(to_be_added, last, direction);
    }

    to_be_added
}

#[allow(dead_code)]
fn remap_primary_after_splice(primary: usize, range: Range<usize>) -> usize {
    if primary >= range.end {
        primary + 1 - range.len()
    } else if primary >= range.start {
        range.start
    } else {
        primary
    }
}

fn normalize_and_merge(mut tagged: Vec<(Cursor, bool)>) -> (Vec<Cursor>, usize) {
    debug_assert!(!tagged.is_empty(), "tagged cursors must be non-empty");
    debug_assert_eq!(
        tagged.iter().filter(|(_, is_primary)| *is_primary).count(),
        1,
        "exactly one cursor must be marked primary"
    );

    tagged.sort_by_key(|(c, _)| (c.start(), c.end()));

    let mut result = Vec::with_capacity(tagged.len());
    let mut primary_index = 0;

    let mut iter = tagged.into_iter();
    let (mut current, mut current_is_primary) = iter.next().expect("non-empty");

    for (next, next_is_primary) in iter {
        if next.start() <= current.end() {
            // If the primary participates in a merge, keep its direction;
            // otherwise keep the leftmost cursor's direction.
            let direction = if next_is_primary {
                next.direction()
            } else {
                current.direction()
            };
            current = merged(current, next, direction);
            current_is_primary |= next_is_primary;
        } else {
            if current_is_primary {
                primary_index = result.len();
            }
            result.push(current);
            current = next;
            current_is_primary = next_is_primary;
        }
    }

    if current_is_primary {
        primary_index = result.len();
    }
    result.push(current);

    (result, primary_index)
}

#[allow(dead_code)]
impl MultiCursor {
    pub fn new(cursors: Vec<Cursor>, primary_index: usize) -> Result<Self, MultiCursorError> {
        if cursors.is_empty() {
            return Err(MultiCursorError::Empty);
        }
        if primary_index >= cursors.len() {
            return Err(MultiCursorError::PrimaryOutOfBounds {
                primary: primary_index,
                len: cursors.len(),
            });
        }
        if !cursors_strictly_sorted(&cursors) {
            return Err(MultiCursorError::UnsortedOrOverlapping);
        }
        let mc = Self {
            cursors,
            primary_index,
        };
        mc.debug_assert_invariants();
        Ok(mc)
    }

    pub fn set_primary_index(&mut self, index: usize) -> Result<(), MultiCursorError> {
        if index >= self.cursors.len() {
            return Err(MultiCursorError::PrimaryOutOfBounds {
                primary: index,
                len: self.cursors.len(),
            });
        }
        self.primary_index = index;
        self.debug_assert_invariants();
        Ok(())
    }

    pub fn cycle_primary_forward(&mut self) {
        self.primary_index = (self.primary_index + 1) % self.cursors.len();
        self.debug_assert_invariants();
    }

    pub fn cycle_primary_backward(&mut self) {
        self.primary_index = self
            .primary_index
            .checked_sub(1)
            .unwrap_or(self.cursors.len() - 1);
        self.debug_assert_invariants();
    }

    fn is_non_empty(&self) -> bool {
        !self.cursors.is_empty()
    }

    fn is_primary_in_bounds(&self) -> bool {
        self.primary_index < self.cursors.len()
    }

    fn is_strictly_sorted(&self) -> bool {
        cursors_strictly_sorted(&self.cursors)
    }

    fn debug_assert_invariants(&self) {
        debug_assert!(self.is_non_empty(), "cursors must be non-empty");
        debug_assert!(
            self.is_primary_in_bounds(),
            "primary {} out of bounds for len {}",
            self.primary_index,
            self.cursors.len()
        );
        debug_assert!(
            self.is_strictly_sorted(),
            "cursors must be sorted and strictly separated: {:?}",
            self.cursors
        );
    }

    pub fn insert_or_merge(&mut self, new: Cursor) -> usize {
        let range = merge_range(&self.cursors, new);
        let merged = merge_cursors(&self.cursors[range.clone()], new);
        self.primary_index = remap_primary_after_splice(self.primary_index, range.clone());
        self.cursors.splice(range.clone(), [merged]);
        self.debug_assert_invariants();
        range.start
    }

    pub fn replace(&mut self, cursors: Vec<Cursor>, primary_index: usize) {
        debug_assert!(!cursors.is_empty(), "cursors must be non-empty");
        debug_assert!(
            primary_index < cursors.len(),
            "primary {primary_index} out of bounds for len {}",
            cursors.len()
        );
        let tagged = cursors
            .into_iter()
            .enumerate()
            .map(|(i, c)| (c, i == primary_index))
            .collect();
        let (cursors, primary_index) = normalize_and_merge(tagged);
        self.cursors = cursors;
        self.primary_index = primary_index;
        self.debug_assert_invariants();
    }

    pub fn remove(&mut self, index: usize) -> Result<Cursor, MultiCursorError> {
        if index >= self.cursors.len() {
            return Err(MultiCursorError::IndexOutOfBounds {
                index,
                len: self.cursors.len(),
            });
        }
        if self.cursors.len() == 1 {
            return Err(MultiCursorError::CannotRemoveLastCursor);
        }

        let removed = self.cursors.remove(index);
        if index < self.primary_index {
            self.primary_index -= 1;
        } else if index == self.primary_index {
            self.primary_index = self.primary_index.min(self.cursors.len() - 1);
        }

        self.debug_assert_invariants();
        Ok(removed)
    }
}

impl CursorSet for MultiCursor {
    fn primary(&self) -> Cursor {
        self.cursors[self.primary_index]
    }

    fn set_primary(&mut self, cursor: Cursor) {
        if self.cursors.len() == 1 {
            self.cursors[0] = cursor;
        } else {
            self.cursors.remove(self.primary_index);
            let range = merge_range(&self.cursors, cursor);
            let merged = merge_cursors(&self.cursors[range.clone()], cursor);
            self.cursors.splice(range.clone(), [merged]);
            self.primary_index = range.start;
        }
        self.debug_assert_invariants();
    }

    fn cursors(&self) -> &[Cursor] {
        &self.cursors
    }

    fn primary_index(&self) -> usize {
        self.primary_index
    }

    fn len(&self) -> usize {
        self.cursors.len()
    }

    fn collapse_to_primary(&mut self) {
        let primary = self.primary();
        self.cursors.clear();
        self.cursors.push(primary);
        self.primary_index = 0;
        self.debug_assert_invariants();
    }

    fn map_all<F: FnMut(Cursor) -> Cursor>(&mut self, mut f: F) {
        let cursors: Vec<Cursor> = self.cursors.iter().map(|&c| f(c)).collect();
        self.replace(cursors, self.primary_index);
    }

    fn edit_with<'a, F>(
        &mut self,
        buf: &mut String,
        policy: OverlapPolicy,
        mut make_edit: F,
    ) -> Result<(), TransactionError>
    where
        F: FnMut(&str, Cursor) -> Edit<'a>,
    {
        if self.cursors.len() == 1 {
            let edit = make_edit(buf.as_str(), self.cursors[0]);
            self.cursors[0] = apply_single_edit(buf, &edit)?;
            self.debug_assert_invariants();
            return Ok(());
        }

        let edits: Vec<Edit<'a>> = self
            .cursors
            .iter()
            .map(|&cursor| make_edit(buf.as_str(), cursor))
            .collect();
        apply_edits(buf, self, &edits, policy)
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use rstest::rstest;

    use super::*;
    use crate::core_editor::transaction::PostEditCursor;

    fn assert_invariants(m: &MultiCursor) {
        assert!(m.is_non_empty(), "cursors must be non-empty");
        assert!(
            m.is_primary_in_bounds(),
            "primary {} out of bounds for len {}",
            m.primary_index(),
            m.cursors().len()
        );
        assert!(
            m.is_strictly_sorted(),
            "cursors must be sorted and strictly separated: {:?}",
            m.cursors()
        );
    }

    fn assert_mc(m: &MultiCursor, expected_cursors: &[Cursor], expected_primary: usize) {
        assert_invariants(m);
        assert_eq!(m.cursors(), expected_cursors);
        assert_eq!(m.primary_index(), expected_primary);
        assert_eq!(m.primary(), expected_cursors[expected_primary]);
    }

    mod helper_tests {
        use super::*;

        #[rstest]
        #[case::before_all(vec![Cursor::new(2, 4), Cursor::new(7, 9), Cursor::new(12, 14)], Cursor::new(0, 1), 0..0)]
        #[case::between(vec![Cursor::new(2, 4), Cursor::new(7, 9), Cursor::new(12, 14)], Cursor::new(5, 6), 1..1)]
        #[case::after_all(vec![Cursor::new(2, 4), Cursor::new(7, 9), Cursor::new(12, 14)], Cursor::new(15, 16), 3..3)]
        #[case::touch_left_edge(vec![Cursor::new(2, 4), Cursor::new(7, 9)], Cursor::point(2), 0..1)]
        #[case::touch_right_edge(vec![Cursor::new(2, 4), Cursor::new(7, 9)], Cursor::point(4), 0..1)]
        #[case::touch_bridge(vec![Cursor::new(2, 4), Cursor::new(7, 9)], Cursor::new(4, 7), 0..2)]
        #[case::point_on_point(vec![Cursor::point(5)], Cursor::point(5), 0..1)]
        #[case::point_between_points(vec![Cursor::point(1), Cursor::point(5)], Cursor::point(3), 1..1)]
        #[case::partial_overlap(vec![Cursor::new(2, 4), Cursor::new(7, 9), Cursor::new(12, 14)], Cursor::new(8, 10), 1..2)]
        #[case::bridge_forward(vec![Cursor::new(2, 4), Cursor::new(7, 9), Cursor::new(12, 14)], Cursor::new(3, 8), 0..2)]
        #[case::bridge_backward(vec![Cursor::new(2, 4), Cursor::new(7, 9), Cursor::new(12, 14)], Cursor::new(8, 3), 0..2)]
        #[case::cover_all(vec![Cursor::new(2, 4), Cursor::new(7, 9), Cursor::new(12, 14)], Cursor::new(0, 20), 0..3)]
        fn merge_range_cases(
            #[case] cursors: Vec<Cursor>,
            #[case] new: Cursor,
            #[case] expected: Range<usize>,
        ) {
            assert_eq!(merge_range(&cursors, new), expected);
        }

        #[rstest]
        #[case::empty_forward(vec![], Cursor::new(2, 5), Cursor::new(2, 5))]
        #[case::empty_backward(vec![], Cursor::new(5, 2), Cursor::new(5, 2))]
        #[case::contained_point(vec![Cursor::new(0, 10)], Cursor::point(4), Cursor::new(0, 10))]
        #[case::multi_overlap_keeps_forward(
            vec![Cursor::new(4, 1), Cursor::new(6, 8), Cursor::new(12, 10)],
            Cursor::new(3, 11),
            Cursor::new(1, 12),
        )]
        #[case::multi_overlap_keeps_backward(
            vec![Cursor::new(4, 1), Cursor::new(6, 8), Cursor::new(12, 10)],
            Cursor::new(11, 3),
            Cursor::new(12, 1),
        )]
        fn merge_cursors_cases(
            #[case] overlapping: Vec<Cursor>,
            #[case] new: Cursor,
            #[case] expected: Cursor,
        ) {
            assert_eq!(merge_cursors(&overlapping, new), expected);
        }

        #[rstest]
        // Pure insert (splice len 0): before / at / after
        #[case::insert_before(0, 2..2, 0)]
        #[case::insert_at(2, 2..2, 3)]
        #[case::insert_after(4, 2..2, 5)]
        // Single replacement (splice len 1): before / inside / after
        #[case::replace_before(1, 2..3, 1)]
        #[case::replace_inside(2, 2..3, 2)]
        #[case::replace_after(4, 2..3, 4)]
        // Multi-merge (splice len 3 -> 1): before / start / mid / last / after
        #[case::merge_before(0, 1..4, 0)]
        #[case::merge_start(1, 1..4, 1)]
        #[case::merge_mid(2, 1..4, 1)]
        #[case::merge_last(3, 1..4, 1)]
        #[case::merge_after(4, 1..4, 2)]
        #[case::merge_far_after(6, 1..4, 4)]
        fn remap_primary_after_splice_cases(
            #[case] primary: usize,
            #[case] range: Range<usize>,
            #[case] expected: usize,
        ) {
            assert_eq!(remap_primary_after_splice(primary, range), expected);
        }

        #[rstest]
        #[case::primary_left_backward_wins(
            vec![(Cursor::new(5, 2), true), (Cursor::new(4, 8), false)],
            vec![Cursor::new(8, 2)],
            0,
        )]
        #[case::primary_left_forward_wins(
            vec![(Cursor::new(2, 5), true), (Cursor::new(8, 4), false)],
            vec![Cursor::new(2, 8)],
            0,
        )]
        #[case::primary_right_backward_wins(
            vec![(Cursor::new(2, 5), false), (Cursor::new(8, 4), true)],
            vec![Cursor::new(8, 2)],
            0,
        )]
        #[case::primary_right_forward_wins(
            vec![(Cursor::new(5, 2), false), (Cursor::new(4, 8), true)],
            vec![Cursor::new(2, 8)],
            0,
        )]
        #[case::three_way_primary_middle_wins(
            vec![(Cursor::new(0, 3), false), (Cursor::new(5, 2), true), (Cursor::new(4, 7), false)],
            vec![Cursor::new(7, 0)],
            0,
        )]
        #[case::secondary_merge_leftmost_backward_wins(
            vec![(Cursor::new(4, 1), false), (Cursor::new(3, 6), false), (Cursor::point(10), true)],
            vec![Cursor::new(6, 1), Cursor::point(10)],
            1,
        )]
        #[case::secondary_merge_leftmost_forward_wins(
            vec![(Cursor::new(1, 4), false), (Cursor::new(6, 3), false), (Cursor::point(10), true)],
            vec![Cursor::new(1, 6), Cursor::point(10)],
            1,
        )]
        #[case::reorder_and_track_primary(
            vec![(Cursor::point(10), true), (Cursor::point(5), false), (Cursor::point(0), false)],
            vec![Cursor::point(0), Cursor::point(5), Cursor::point(10)],
            2,
        )]
        #[case::touching_merge(
            vec![(Cursor::new(0, 4), false), (Cursor::new(4, 8), false), (Cursor::new(10, 14), true)],
            vec![Cursor::new(0, 8), Cursor::new(10, 14)],
            1,
        )]
        #[case::full_collapse(
            vec![(Cursor::point(0), false), (Cursor::point(0), true), (Cursor::point(0), false)],
            vec![Cursor::point(0)],
            0,
        )]
        fn normalize_and_merge_cases(
            #[case] tagged: Vec<(Cursor, bool)>,
            #[case] expected_cursors: Vec<Cursor>,
            #[case] expected_primary: usize,
        ) {
            let (cursors, primary) = normalize_and_merge(tagged);
            assert_eq!(cursors, expected_cursors);
            assert_eq!(primary, expected_primary);
        }
    }

    #[rstest]
    #[case::empty(vec![], 0, Err(MultiCursorError::Empty))]
    #[case::primary_oob_single(vec![Cursor::point(0)], 1, Err(MultiCursorError::PrimaryOutOfBounds { primary: 1, len: 1 }))]
    #[case::primary_oob_multi(vec![Cursor::point(0), Cursor::point(5)], 2, Err(MultiCursorError::PrimaryOutOfBounds { primary: 2, len: 2 }))]
    #[case::unsorted(vec![Cursor::point(5), Cursor::point(2)], 0, Err(MultiCursorError::UnsortedOrOverlapping))]
    #[case::duplicate_point(vec![Cursor::point(3), Cursor::point(3)], 0, Err(MultiCursorError::UnsortedOrOverlapping))]
    #[case::touching(vec![Cursor::new(0, 2), Cursor::new(2, 4)], 0, Err(MultiCursorError::UnsortedOrOverlapping))]
    #[case::overlapping(vec![Cursor::new(0, 4), Cursor::new(2, 6)], 0, Err(MultiCursorError::UnsortedOrOverlapping))]
    #[case::backward_overlapping(vec![Cursor::new(4, 0), Cursor::new(3, 6)], 0, Err(MultiCursorError::UnsortedOrOverlapping))]
    fn new_rejects_invalid(
        #[case] cursors: Vec<Cursor>,
        #[case] primary: usize,
        #[case] expected: Result<MultiCursor, MultiCursorError>,
    ) {
        assert_eq!(MultiCursor::new(cursors, primary), expected);
    }

    #[test]
    fn constructors_valid_default_and_from() {
        let cursors = vec![Cursor::point(0), Cursor::new(5, 2), Cursor::new(7, 10)];
        for primary in 0..cursors.len() {
            let m = MultiCursor::new(cursors.clone(), primary).unwrap();
            assert_mc(&m, &cursors, primary);
        }

        assert_mc(&MultiCursor::default(), &[Cursor::point(0)], 0);

        let c = Cursor::new(5, 2);
        let from_cursor = MultiCursor::from(c);
        assert_mc(&from_cursor, &[c], 0);

        let mut single = SingleCursor::default();
        single.set_primary(c);
        assert_eq!(MultiCursor::from(single), from_cursor);
    }

    #[test]
    fn insert_or_merge_wiring_and_primary_tracking() {
        let mut m = MultiCursor::new(vec![Cursor::new(10, 12)], 0).unwrap();

        // Disjoint inserts before primary shift primary_index right.
        assert_eq!(m.insert_or_merge(Cursor::new(0, 1)), 0);
        assert_eq!(m.insert_or_merge(Cursor::new(4, 5)), 1);
        assert_mc(
            &m,
            &[Cursor::new(0, 1), Cursor::new(4, 5), Cursor::new(10, 12)],
            2,
        );

        // Bridging merge before primary shifts primary_index left and keeps new direction.
        assert_eq!(m.insert_or_merge(Cursor::new(4, 1)), 0);
        assert_mc(&m, &[Cursor::new(5, 0), Cursor::new(10, 12)], 1);

        // Merging into primary updates primary to the merged cursor.
        assert_eq!(m.insert_or_merge(Cursor::new(9, 14)), 1);
        assert_mc(&m, &[Cursor::new(5, 0), Cursor::new(9, 14)], 1);
    }

    #[rstest]
    #[case::oob_single(
        vec![Cursor::point(0)], 0, 1,
        Err(MultiCursorError::IndexOutOfBounds { index: 1, len: 1 }),
        vec![Cursor::point(0)], 0,
    )]
    #[case::oob_multi(
        vec![Cursor::point(0), Cursor::point(5)], 1, 2,
        Err(MultiCursorError::IndexOutOfBounds { index: 2, len: 2 }),
        vec![Cursor::point(0), Cursor::point(5)], 1,
    )]
    #[case::cannot_remove_last(
        vec![Cursor::point(0)], 0, 0,
        Err(MultiCursorError::CannotRemoveLastCursor),
        vec![Cursor::point(0)], 0,
    )]
    #[case::before_primary(
        vec![Cursor::point(0), Cursor::point(5), Cursor::point(10)], 2, 0,
        Ok(Cursor::point(0)),
        vec![Cursor::point(5), Cursor::point(10)], 1,
    )]
    #[case::after_primary(
        vec![Cursor::point(0), Cursor::point(5), Cursor::point(10)], 0, 2,
        Ok(Cursor::point(10)),
        vec![Cursor::point(0), Cursor::point(5)], 0,
    )]
    #[case::primary_at_start(
        vec![Cursor::point(0), Cursor::point(5), Cursor::point(10)], 0, 0,
        Ok(Cursor::point(0)),
        vec![Cursor::point(5), Cursor::point(10)], 0,
    )]
    #[case::primary_in_middle(
        vec![Cursor::point(0), Cursor::point(5), Cursor::point(10)], 1, 1,
        Ok(Cursor::point(5)),
        vec![Cursor::point(0), Cursor::point(10)], 1,
    )]
    #[case::primary_at_end(
        vec![Cursor::point(0), Cursor::point(5)], 1, 1,
        Ok(Cursor::point(5)),
        vec![Cursor::point(0)], 0,
    )]
    fn remove_cases(
        #[case] init: Vec<Cursor>,
        #[case] init_primary: usize,
        #[case] remove_idx: usize,
        #[case] expected_res: Result<Cursor, MultiCursorError>,
        #[case] expected_cursors: Vec<Cursor>,
        #[case] expected_primary: usize,
    ) {
        let mut m = MultiCursor::new(init, init_primary).unwrap();
        assert_eq!(m.remove(remove_idx), expected_res);
        assert_mc(&m, &expected_cursors, expected_primary);
    }

    #[rstest]
    #[case::single_in_place(
        vec![Cursor::point(0)], 0, Cursor::new(5, 2),
        vec![Cursor::new(5, 2)], 0,
    )]
    #[case::reorder_without_collision(
        vec![Cursor::point(0), Cursor::point(5), Cursor::point(10)], 0, Cursor::new(7, 8),
        vec![Cursor::point(5), Cursor::new(7, 8), Cursor::point(10)], 1,
    )]
    #[case::merge_into_secondary_keeps_new_direction(
        vec![Cursor::new(0, 2), Cursor::new(5, 8), Cursor::new(12, 14)], 0, Cursor::new(9, 6),
        vec![Cursor::new(9, 5), Cursor::new(12, 14)], 0,
    )]
    #[case::bridge_all_collapses_to_one(
        vec![Cursor::new(0, 1), Cursor::new(3, 5), Cursor::new(7, 9)], 1, Cursor::new(8, 0),
        vec![Cursor::new(9, 0)], 0,
    )]
    fn set_primary_cases(
        #[case] init: Vec<Cursor>,
        #[case] init_primary: usize,
        #[case] new_primary: Cursor,
        #[case] expected_cursors: Vec<Cursor>,
        #[case] expected_primary: usize,
    ) {
        let mut m = MultiCursor::new(init, init_primary).unwrap();
        m.set_primary(new_primary);
        assert_mc(&m, &expected_cursors, expected_primary);
    }

    #[test]
    fn primary_index_cycle_len_and_collapse() {
        let cursors = vec![Cursor::point(0), Cursor::new(4, 2), Cursor::new(6, 9)];
        let mut m = MultiCursor::new(cursors.clone(), 0).unwrap();
        assert_eq!(m.len(), 3);

        for (i, &expected) in cursors.iter().enumerate() {
            assert_eq!(m.set_primary_index(i), Ok(()));
            assert_eq!(m.primary(), expected);
        }
        assert_eq!(
            m.set_primary_index(3),
            Err(MultiCursorError::PrimaryOutOfBounds { primary: 3, len: 3 })
        );
        assert_eq!(m.primary_index(), 2);

        // Cycle forward and backward across wrap boundaries.
        for expected in [0, 1, 2] {
            m.cycle_primary_forward();
            assert_eq!(m.primary_index(), expected);
        }
        for expected in [1, 0, 2] {
            m.cycle_primary_backward();
            assert_eq!(m.primary_index(), expected);
        }

        // Collapse keeps only the active primary cursor.
        m.collapse_to_primary();
        assert_eq!(m.len(), 1);
        assert_mc(&m, &[Cursor::new(6, 9)], 0);

        // Single-cursor cycle and collapse are no-ops.
        m.cycle_primary_forward();
        m.cycle_primary_backward();
        m.collapse_to_primary();
        assert_mc(&m, &[Cursor::new(6, 9)], 0);
    }

    #[test]
    fn map_all_delegates_to_normalize_and_merge() {
        let mut m = MultiCursor::new(
            vec![Cursor::new(0, 2), Cursor::new(4, 6), Cursor::new(10, 12)],
            2,
        )
        .unwrap();
        m.map_all(|c| Cursor::new(c.start(), c.end() + 2));
        assert_mc(&m, &[Cursor::new(0, 8), Cursor::new(10, 14)], 1);
    }

    #[test]
    fn edit_with_single_cursor_fast_path() {
        let mut buf = String::from("hello");
        let mut m = MultiCursor::from(Cursor::new(0, 5));

        m.edit_with(&mut buf, OverlapPolicy::Reject, |b, c| Edit {
            range: c.to_range(),
            replacement: Cow::Owned(b[c.to_range()].to_uppercase()),
            cursor: PostEditCursor::End,
        })
        .unwrap();
        assert_eq!(buf, "HELLO");
        assert_mc(&m, &[Cursor::point(5)], 0);

        let err = m.edit_with(&mut buf, OverlapPolicy::Reject, |_, _| Edit {
            range: 0..99,
            replacement: Cow::Borrowed("x"),
            cursor: PostEditCursor::End,
        });
        assert_eq!(
            err,
            Err(TransactionError::RangeOutOfBounds {
                index: 0,
                start: 0,
                end: 99,
                len: 5,
            })
        );
        assert_eq!(buf, "HELLO");
        assert_mc(&m, &[Cursor::point(5)], 0);
    }

    #[test]
    fn edit_with_multi_cursor_delegates_policies() {
        // Reject policy: `make_edit` observes pre-edit `buf` and updates cursors atomically.
        let mut buf = String::from("foo bar");
        let mut m = MultiCursor::new(vec![Cursor::new(0, 3), Cursor::new(4, 7)], 1).unwrap();
        m.edit_with(&mut buf, OverlapPolicy::Reject, |b, c| Edit {
            range: c.to_range(),
            replacement: Cow::Owned(b[c.to_range()].to_uppercase()),
            cursor: PostEditCursor::Select,
        })
        .unwrap();
        assert_eq!(buf, "FOO BAR");
        assert_mc(&m, &[Cursor::new(0, 3), Cursor::new(4, 7)], 1);

        // Coalesce policy: overlapping pure deletions coalesce and merge cursors.
        let mut buf2 = String::from("abcdef");
        let mut m2 = MultiCursor::new(vec![Cursor::point(1), Cursor::point(3)], 1).unwrap();
        m2.edit_with(&mut buf2, OverlapPolicy::Coalesce, |_, c| Edit {
            range: (c.start() - 1)..(c.start() + 2),
            replacement: Cow::Borrowed(""),
            cursor: PostEditCursor::Start,
        })
        .unwrap();
        assert_eq!(buf2, "f");
        assert_mc(&m2, &[Cursor::point(0)], 0);
    }
}
