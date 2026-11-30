use std::fmt;

use super::cursor::Cursor;
use super::transaction::{apply_single_edit, Edit, OverlapPolicy, TransactionError};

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

    #[allow(dead_code)]
    fn primary_index(&self) -> usize;

    #[allow(dead_code, clippy::len_without_is_empty)]
    fn len(&self) -> usize;

    fn collapse_to_primary(&mut self);

    fn map_all<F: FnMut(Cursor) -> Cursor>(&mut self, f: F);

    fn edit_with<'a, F>(
        &mut self,
        buf: &mut String,
        policy: OverlapPolicy,
        make_edit: F,
    ) -> Result<(), TransactionError>
    where
        F: FnMut(&str, Cursor) -> Edit<'a>;
}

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

    fn edit_with<'a, F>(
        &mut self,
        buf: &mut String,
        _policy: OverlapPolicy,
        mut make_edit: F,
    ) -> Result<(), TransactionError>
    where
        F: FnMut(&str, Cursor) -> Edit<'a>,
    {
        let edit = make_edit(buf.as_str(), self.cursor);
        self.cursor = apply_single_edit(buf, &edit)?;
        Ok(())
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

    #[test]
    fn edit_with_insert_replace_and_delete() {
        use std::borrow::Cow;

        use crate::core_editor::transaction::PostEditCursor;

        let mut buf = String::from("hello world");
        let mut s = SingleCursor::default();
        s.set_primary(Cursor::new(6, 11));

        // Replace selection using buf context (uppercase)
        s.edit_with(&mut buf, OverlapPolicy::Reject, |b, c| Edit {
            range: c.to_range(),
            replacement: Cow::Owned(b[c.to_range()].to_uppercase()),
            cursor: PostEditCursor::Select,
        })
        .unwrap();
        assert_eq!(buf, "hello WORLD");
        assert_eq!(s.primary(), Cursor::new(6, 11));

        // Insert at start of selection (point cursor)
        s.set_primary(Cursor::point(5));
        s.edit_with(&mut buf, OverlapPolicy::Reject, |_, c| Edit {
            range: c.to_range(),
            replacement: Cow::Borrowed(","),
            cursor: PostEditCursor::End,
        })
        .unwrap();
        assert_eq!(buf, "hello, WORLD");
        assert_eq!(s.primary(), Cursor::point(6));

        // Delete one byte left using buf context
        s.edit_with(&mut buf, OverlapPolicy::Reject, |_, c| Edit {
            range: (c.start() - 1)..c.start(),
            replacement: Cow::Borrowed(""),
            cursor: PostEditCursor::Start,
        })
        .unwrap();
        assert_eq!(buf, "hello WORLD");
        assert_eq!(s.primary(), Cursor::point(5));
    }

    #[test]
    fn edit_with_error_leaves_state_unchanged() {
        use std::borrow::Cow;

        use crate::core_editor::transaction::PostEditCursor;

        let mut buf = String::from("café");
        let mut s = SingleCursor::default();
        s.set_primary(Cursor::point(2));

        let err = s.edit_with(&mut buf, OverlapPolicy::Reject, |_, _| Edit {
            range: 3..4,
            replacement: Cow::Borrowed("e"),
            cursor: PostEditCursor::End,
        });
        assert_eq!(
            err,
            Err(TransactionError::InvalidCharBoundary {
                index: 0,
                offset: 4,
            })
        );
        assert_eq!(buf, "café");
        assert_eq!(s.primary(), Cursor::point(2));
    }
}
