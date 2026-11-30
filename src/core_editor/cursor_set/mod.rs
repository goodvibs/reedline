use std::fmt;

use super::cursor::Cursor;

#[cfg(feature = "multicursor")]
mod multi;
#[cfg(feature = "multicursor")]
#[allow(unused_imports)]
pub use multi::{MultiCursor, MultiCursorError};

#[cfg(feature = "multicursor")]
#[allow(dead_code)]
pub type ActiveCursors = MultiCursor;
#[cfg(not(feature = "multicursor"))]
#[allow(dead_code)]
pub type ActiveCursors = SingleCursor;

#[allow(dead_code)]
pub trait CursorSet: Clone + Default + fmt::Debug + PartialEq + Eq {
    fn primary(&self) -> Cursor;

    fn set_primary(&mut self, cursor: Cursor);

    fn cursors(&self) -> &[Cursor];

    fn primary_index(&self) -> usize;

    #[allow(clippy::len_without_is_empty)]
    fn len(&self) -> usize;

    fn collapse_to_primary(&mut self);

    fn map_all<F: FnMut(Cursor) -> Cursor>(&mut self, f: F);
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SingleCursor {
    cursor: Cursor,
}

impl CursorSet for SingleCursor {
    fn primary(&self) -> Cursor {
        self.cursor
    }

    fn set_primary(&mut self, cursor: Cursor) {
        self.cursor = cursor;
    }

    fn cursors(&self) -> &[Cursor] {
        std::slice::from_ref(&self.cursor)
    }

    fn primary_index(&self) -> usize {
        0
    }

    fn len(&self) -> usize {
        1
    }

    fn collapse_to_primary(&mut self) {}

    fn map_all<F: FnMut(Cursor) -> Cursor>(&mut self, mut f: F) {
        self.cursor = f(self.cursor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_starts_at_origin() {
        let s = SingleCursor::default();
        assert_eq!(s.primary(), Cursor::point(0));
        assert_eq!(s.cursors(), &[Cursor::point(0)]);
        assert_eq!(s.primary_index(), 0);
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn set_primary_overwrites_cursor_and_direction() {
        let mut s = SingleCursor::default();
        let forward = Cursor::new(2, 7);
        s.set_primary(forward);
        assert_eq!(s.primary(), forward);
        assert_eq!(s.cursors(), &[forward]);
        assert_eq!(s.primary_index(), 0);

        let backward = Cursor::new(9, 4);
        s.set_primary(backward);
        assert_eq!(s.primary(), backward);
        assert_eq!(s.cursors(), &[backward]);

        let point = Cursor::point(3);
        s.set_primary(point);
        assert_eq!(s.primary(), point);
        assert_eq!(s.cursors(), &[point]);
    }

    #[test]
    fn collapse_to_primary_is_noop() {
        let mut s = SingleCursor::default();
        let backward = Cursor::new(9, 4);
        s.set_primary(backward);
        s.collapse_to_primary();
        assert_eq!(s.primary(), backward);
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn map_all_transforms_single_cursor() {
        let mut s = SingleCursor::default();
        s.set_primary(Cursor::new(2, 5));

        s.map_all(|c| Cursor::new(c.anchor() + 3, c.head() + 3));
        assert_eq!(s.primary(), Cursor::new(5, 8));
        assert_eq!(s.cursors(), &[Cursor::new(5, 8)]);
        assert_eq!(s.primary_index(), 0);

        s.map_all(|c| c.flip());
        assert_eq!(s.primary(), Cursor::new(8, 5));
        assert_eq!(s.cursors(), &[Cursor::new(8, 5)]);
    }
}
