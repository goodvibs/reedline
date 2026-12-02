#[cfg(feature = "multicursor")]
use super::line_buffer::{Pick, PrimaryPolicy};
use super::{
    cursor_set::CursorSet,
    edit_stack::EditStack,
    line_buffer::{
        current_big_word_range_at, current_whitespace_range_at, expand_range_with_whitespace_at,
        find_char_left_at, find_char_right_at, range_inside_current_pair_in_group_at,
        range_inside_next_pair_in_group_at,
    },
    transaction::{Edit, OverlapPolicy, PostEditCursor},
    word, CaretGeometry, Clipboard, Cursor, LineBuffer, Movement, SelectionExtent,
};
#[cfg(feature = "system_clipboard")]
use crate::core_editor::get_system_clipboard;
use crate::core_editor::graphemes::{next_grapheme_boundary, prev_grapheme_boundary};
use crate::core_editor::resolve::resolve_selection;
use crate::core_editor::{commit, line, operator_span, resolve_motion, RestPolicy};
use crate::enums::{
    EditType, TextObject, TextObjectBracket, TextObjectQuote, TextObjectScope, TextObjectType,
    UndoBehavior,
};
use crate::prompt::PromptEditMode;
#[cfg(feature = "multicursor")]
use crate::Pattern;
use crate::{core_editor::get_local_clipboard, EditCommand};
use crate::{Direction, Granularity, MotionTarget, WordEdge, WordKind};
#[cfg(feature = "multicursor")]
use std::borrow::Cow;
use std::cmp::{max, min};
use std::ops::{DerefMut, Range};

/// Stateful editor executing changes to the underlying [`LineBuffer`]
///
/// In comparison to the state-less [`LineBuffer`] the [`Editor`] keeps track of
/// the undo/redo history and has facilities for cut/copy/yank/paste
pub struct Editor {
    line_buffer: LineBuffer,
    cut_buffer: Box<dyn Clipboard>,
    #[cfg(feature = "system_clipboard")]
    system_clipboard: Box<dyn Clipboard>,
    edit_stack: EditStack<LineBuffer>,
    last_undo_behavior: UndoBehavior,
    edit_mode: PromptEditMode,
    /// Set when [`sync_edit_mode`](Self::sync_edit_mode) adopts a new rest
    /// policy without committing the cursor; cleared at the commit boundary.
    /// Lets the pre-paint sweep settle a command-less mode transition that
    /// would otherwise never re-normalize under the new policy.
    policy_unsettled: bool,
    /// When `true`, a grapheme left/right motion under a block caret (vi normal)
    /// crosses line terminators — `l` at a line's end lands on the next line's
    /// first grapheme, `h` at column 0 on the previous line's last. When `false`
    /// the motion is clamped to the current line (vim's default `h`/`l`). Bar
    /// carets (emacs, vi insert) always cross regardless, since a bar may rest in
    /// the gap around a `\n`. Defaults to `true`.
    cross_line_cursor: bool,
}

/// Whether an [`EditCommand`] could be applied in the current editor state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditCommandStatus {
    Applied,
    Inapplicable,
}

#[derive(Clone, Copy)]
enum OperatorVerb {
    Cut,
    Copy,
    /// Cut, but a `LineWise` span keeps its line terminators so one blank line
    /// remains — vi's change operator (`cc`/`cj`/`cgg`). Identical to `Cut`
    /// for `CharWise` spans.
    Change,
    Erase,
}

/// Snapshot of the editor's motion/caret configuration, `Copy` so it can be
/// captured inside [`LineBuffer::map_cursors`] closures without borrowing `self`.
#[derive(Clone, Copy)]
struct MotionContext {
    geom: CaretGeometry,
    policy: RestPolicy,
    cross_line_cursor: bool,
}

impl MotionContext {
    fn caret(self, buf: &str, cursor: Cursor) -> usize {
        if self.policy == RestPolicy::Between {
            cursor.head()
        } else {
            cursor.caret(buf)
        }
    }

    fn resolve_head(self, buf: &str, origin: usize, target: MotionTarget) -> usize {
        let head = resolve_motion(buf, origin, target, self.geom).head;
        if let MotionTarget::Grapheme(direction) = target {
            if self.geom == CaretGeometry::Block && !self.policy.covers_terminator() {
                return self.grapheme_line_policy(buf, origin, head, direction);
            }
        }
        head
    }

    fn grapheme_line_policy(
        self,
        buf: &str,
        origin: usize,
        head: usize,
        direction: Direction,
    ) -> usize {
        if !self.cross_line_cursor {
            // vim-strict: the caret may not leave the current line.
            return match direction {
                Direction::Backward => head.max(line::start_of_line(buf, origin)),
                Direction::Forward => head.min(line::end_of_line(buf, origin)),
            };
        }
        // Cross the terminator so the caret lands on a real cell, not the `\n`.
        // Forward: skip onto the next line's first grapheme. Backward: step once
        // more onto the previous line's last grapheme — unless that line is *also*
        // a terminator (an empty line), where column 0 is the only cell.
        let is_terminator = |pos: usize| buf[pos..].starts_with(['\r', '\n']);
        if !is_terminator(head) {
            return head;
        }
        match direction {
            Direction::Forward => next_grapheme_boundary(buf, head),
            Direction::Backward => {
                let back = prev_grapheme_boundary(buf, head);
                if is_terminator(back) {
                    head // previous line is empty — rest on its column 0
                } else {
                    back
                }
            }
        }
    }
}

/// Build a word [`MotionTarget`] — the shared shape the legacy `*Word*` command
/// sugar lowers to. The emacs-flavored bindings pass [`WordKind::Unicode`]
/// (UAX-29, proven equivalent to the old `*_index` scans); the big-WORD sugar
/// passes [`WordKind::LongWord`].
fn word_target(kind: WordKind, edge: WordEdge, direction: Direction) -> MotionTarget {
    MotionTarget::Word {
        kind,
        edge,
        direction,
    }
}

impl Default for Editor {
    fn default() -> Self {
        Editor {
            line_buffer: LineBuffer::new(),
            cut_buffer: get_local_clipboard(),
            #[cfg(feature = "system_clipboard")]
            system_clipboard: get_system_clipboard(),
            edit_stack: EditStack::new(),
            last_undo_behavior: UndoBehavior::CreateUndoPoint,
            edit_mode: PromptEditMode::Default,
            policy_unsettled: false,
            cross_line_cursor: true,
        }
    }
}

/// Paint-time representation of a non-primary cursor in [`Editor`].
#[cfg(feature = "multicursor")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CursorRenderSpan {
    /// Selected byte range; empty (`start == end`) for a point cursor.
    pub(crate) selection: Range<usize>,
    /// One-grapheme byte range of the cursor's head cell, or empty (`pos..pos`
    /// at `buf.len()`) when the head sits at EOF with no grapheme beneath it.
    pub(crate) head_cell: Range<usize>,
}

impl Editor {
    /// Get the current [`LineBuffer`]
    pub const fn line_buffer(&self) -> &LineBuffer {
        &self.line_buffer
    }

    /// Mutable [`LineBuffer`] access, no undo.
    pub(crate) fn line_buffer_mut(&mut self) -> &mut LineBuffer {
        &mut self.line_buffer
    }

    /// Set the [`LineBuffer`] with undo behavior.
    pub(crate) fn set_line_buffer(&mut self, line_buffer: LineBuffer, undo_behavior: UndoBehavior) {
        self.line_buffer = line_buffer;
        self.update_undo_state(undo_behavior);
    }

    pub(crate) fn run_edit_command(&mut self, command: &EditCommand) -> EditCommandStatus {
        // `SingleCursor` is `Copy`, whereas `MultiCursor` is only `Clone`.
        #[allow(clippy::clone_on_copy)]
        let initial_cursors = self.line_buffer.cursors().clone();
        let mut status = EditCommandStatus::Applied;

        match command {
            EditCommand::MoveToStart { select } => self.move_to_start(*select),
            EditCommand::MoveToLineStart { select } => self.move_to_line_start(*select),
            EditCommand::MoveToLineNonBlankStart { select } => {
                self.move_to_line_non_blank_start(*select)
            }
            EditCommand::MoveToEnd { select } => self.move_to_end(*select),
            EditCommand::MoveToLineEnd { select } => self.move_to_line_end(*select),
            EditCommand::MoveToPosition { position, select } => {
                self.move_head_to(*position, *select)
            }
            EditCommand::MoveLineUp { select } => self.move_line_up(*select),
            EditCommand::MoveLineDown { select } => self.move_line_down(*select),
            EditCommand::MoveLeft { select } => self.move_left(*select),
            EditCommand::MoveRight { select } => self.move_right(*select),
            EditCommand::MoveWordLeft { select } => self.move_word_left(*select),
            EditCommand::MoveBigWordLeft { select } => self.move_big_word_left(*select),
            EditCommand::MoveWordRight { select } => self.move_word_right(*select),
            EditCommand::MoveWordRightStart { select } => self.move_word_right_start(*select),
            EditCommand::MoveBigWordRightStart { select } => {
                self.move_big_word_right_start(*select)
            }
            // Deprecated alias: the same word-end target as `MoveWordRight` (#766).
            #[allow(deprecated)]
            EditCommand::MoveWordRightEnd { select } => self.move_word_right(*select),
            EditCommand::MoveBigWordRightEnd { select } => self.move_big_word_right_end(*select),
            EditCommand::Move(t) => self.apply_move(*t, false),
            // A destination-shaped target has no travel direction for `Span`'s
            // `op_end` to bake inclusivity from: whether its landing grapheme is
            // covered turns on which side of the *anchor* it falls, which only
            // `put_cursor` can see. Helix lowers its own (`gs`) through
            // `put_cursor` in select mode too, so take that path either way.
            EditCommand::Extend(t) if t.direction().is_none() => self.apply_move(*t, true),
            EditCommand::Extend(t) => match self.caret_extent() {
                SelectionExtent::CoverLanding => self.apply_move(*t, true),
                // Backward travel departs from the visible caret, which under a
                // block caret already sits one grapheme inside the head.
                // `extend_span` would park the head on `op_end` and the caret is
                // rendered one grapheme back again, so that offset lands twice
                // and one press moves two cells (#1190). Only while the cursor
                // is still forward: once a press reverses it the caret *is* the
                // head and the offset cancels, which is why the doubling shows
                // up on the first press out of a forward selection and not after.
                //
                // `put_cursor` instead places the head so the caret comes to rest
                // exactly on the resolved target. That is `CoverLanding`'s head
                // placement inside a `Span` mode, which the two are otherwise
                // orthogonal to (see `SelectionExtent`): backward travel is the
                // one direction where `Span` has no inclusivity of its own to
                // encode, since `op_end` and the caret disagree about the same
                // grapheme.
                //
                // Forward keeps `extend_span`, since it departs from the head and
                // has no offset to undo.
                SelectionExtent::Span if t.direction() == Some(Direction::Backward) => {
                    self.apply_move(*t, true)
                }
                SelectionExtent::Span => {
                    // Only forward travel reaches here: the arms above take the
                    // directionless and backward targets. Forward departs from
                    // the head rather than the visible caret, since a forward
                    // block selection puts the caret on the near edge of its head
                    // grapheme and the head on the far edge. Departing from the
                    // caret would make an exclusive forward motion a no-op,
                    // landing on the boundary the previous `Extend` parked the
                    // head on.
                    let geom = self.caret_geometry();
                    self.place_cursors(|buf, c| {
                        let op_end = resolve_motion(buf, c.head(), *t, geom).op_end;
                        c.extend_span(buf, op_end, geom)
                    });
                }
            },
            EditCommand::Select(t) => match self.caret_extent() {
                SelectionExtent::CoverLanding => {
                    let ctx = self.motion_context();
                    self.place_cursors(|buf, c| {
                        let origin = ctx.caret(buf, c);
                        let head = ctx.resolve_head(buf, origin, *t);
                        Cursor::point(origin).put_cursor(
                            buf,
                            head,
                            Movement::select(true),
                            ctx.geom,
                        )
                    });
                }
                SelectionExtent::Span => {
                    let ctx = self.motion_context();
                    self.place_cursors(|buf, c| {
                        let origin = ctx.caret(buf, c);
                        let selection = resolve_selection(buf, origin, *t, ctx.geom);
                        if ctx.policy.is_block() || selection.is_empty() {
                            selection
                        } else if selection.head() >= selection.anchor() {
                            selection.move_head(prev_grapheme_boundary(buf, selection.head()))
                        } else {
                            Cursor::new(
                                prev_grapheme_boundary(buf, selection.anchor()),
                                selection.head(),
                            )
                        }
                    });
                }
            },
            EditCommand::SelectTextObject(t) => {
                self.select_text_object(*t);
            }
            EditCommand::CollapseSelection(direction) => {
                self.place_cursors(|_, c| {
                    let pos = match direction {
                        Direction::Backward => c.start(),
                        Direction::Forward => c.end(),
                    };
                    Cursor::point(pos)
                });
            }
            EditCommand::Cut {
                target,
                granularity,
            } => {
                let ctx = self.motion_context();
                self.operate_cursors(OperatorVerb::Cut, *granularity, |buf, c| {
                    Some(operator_span(buf, ctx.caret(buf, c), *target, ctx.geom))
                });
            }
            EditCommand::Copy {
                target,
                granularity,
            } => {
                let ctx = self.motion_context();
                self.operate_cursors(OperatorVerb::Copy, *granularity, |buf, c| {
                    Some(operator_span(buf, ctx.caret(buf, c), *target, ctx.geom))
                });
            }
            EditCommand::Change {
                target,
                granularity,
            } => {
                let ctx = self.motion_context();
                self.operate_cursors(OperatorVerb::Change, *granularity, |buf, c| {
                    Some(operator_span(buf, ctx.caret(buf, c), *target, ctx.geom))
                });
            }
            EditCommand::Erase(t) => {
                let ctx = self.motion_context();
                self.operate_cursors(OperatorVerb::Erase, Granularity::CharWise, |buf, c| {
                    Some(operator_span(buf, ctx.caret(buf, c), *t, ctx.geom))
                });
            }
            EditCommand::InsertChar(c) => self.insert_char(*c),
            EditCommand::Complete => {}
            EditCommand::InsertString(str) => self.insert_str(str),
            EditCommand::InsertPair { open, close } => self.insert_pair(*open, *close),
            EditCommand::InsertNewline => self.insert_newline(),
            EditCommand::InsertNewlineAbove => self.insert_newline_above(),
            EditCommand::InsertNewlineBelow => self.insert_newline_below(),
            EditCommand::ReplaceChar(chr) => self.replace_char(*chr),
            EditCommand::ReplaceChars(n_chars, str) => self.replace_chars(*n_chars, str),
            EditCommand::Backspace => self.backspace(),
            EditCommand::BackspacePair { open, close } => self.backspace_pair(*open, *close),
            EditCommand::Delete => self.delete(),
            EditCommand::CutChar => self.cut_char(),
            EditCommand::CutCharLeft => self.cut_char_left(),
            EditCommand::BackspaceWord => self.line_buffer.delete_word_left(),
            EditCommand::DeleteWord => self.line_buffer.delete_word_right(),
            EditCommand::Clear => self.line_buffer.clear(),
            EditCommand::ClearToLineEnd => self.line_buffer.clear_to_line_end(),
            EditCommand::CutCurrentLine => self.cut_current_line(),
            EditCommand::CutFromStart => self.cut_from_start(),
            EditCommand::CutFromStartLinewise { leave_blank_line } => {
                self.cut_from_start_linewise(*leave_blank_line)
            }
            EditCommand::CutFromLineStart => self.cut_from_line_start(),
            EditCommand::CutFromLineNonBlankStart => self.cut_from_line_non_blank_start(),
            EditCommand::CutToEnd => self.cut_from_end(),
            EditCommand::CutToEndLinewise { leave_blank_line } => {
                self.cut_from_end_linewise(*leave_blank_line)
            }
            EditCommand::CutToLineEnd => self.cut_to_line_end(),
            EditCommand::KillLine => self.kill_line(),
            EditCommand::CutWordLeft => self.cut_word_left(),
            EditCommand::CutBigWordLeft => self.cut_big_word_left(),
            EditCommand::CutWordRight => self.cut_word_right(),
            EditCommand::CutBigWordRight => self.cut_big_word_right(),
            EditCommand::CutWordRightToNext => self.cut_word_right_to_next(),
            EditCommand::CutBigWordRightToNext => self.cut_big_word_right_to_next(),
            EditCommand::PasteCutBufferBefore => self.paste_cut_buffer_before(),
            EditCommand::PasteCutBufferAfter => self.paste_cut_buffer_after(),
            EditCommand::PasteAtSelectionEdge { direction, count } => {
                self.paste_at_selection_edge(*direction, *count)
            }
            EditCommand::UppercaseWord => self.line_buffer.uppercase_word(),
            EditCommand::LowercaseWord => self.line_buffer.lowercase_word(),
            EditCommand::CapitalizeWord => self.line_buffer.capitalize_word(),
            EditCommand::SwitchcaseChar => self.line_buffer.switchcase_char(),
            EditCommand::CapitalizeChar => self.line_buffer.capitalize_char(),
            EditCommand::SwapWords => self.line_buffer.swap_words(),
            EditCommand::SwapGraphemes => self.line_buffer.swap_graphemes(),
            EditCommand::Undo => self.undo(),
            EditCommand::Redo => self.redo(),
            EditCommand::CutRightUntil(c) => self.cut_right_until_char(*c, false, true),
            EditCommand::CutRightBefore(c) => self.cut_right_until_char(*c, true, true),
            EditCommand::MoveRightUntil { c, select } => {
                self.move_right_until_char(*c, false, true, *select)
            }
            EditCommand::MoveRightBefore { c, select } => {
                self.move_right_until_char(*c, true, true, *select)
            }
            EditCommand::CutLeftUntil(c) => self.cut_left_until_char(*c, false, true),
            EditCommand::CutLeftBefore(c) => self.cut_left_until_char(*c, true, true),
            EditCommand::MoveLeftUntil { c, select } => {
                self.move_left_until_char(*c, false, true, *select)
            }
            EditCommand::MoveLeftBefore { c, select } => {
                self.move_left_until_char(*c, true, true, *select)
            }
            EditCommand::SelectAll => self.select_all(),
            EditCommand::SelectLine => self.select_line(),
            EditCommand::CutSelection { granularity } => {
                self.cut_selection_to_cut_buffer(*granularity)
            }
            EditCommand::EraseSelection => self.erase_selection(),
            EditCommand::CopySelection => {
                status = self.copy_selection_to_cut_buffer();
            }
            EditCommand::LowercaseSelection => self.lowercase_selection(),
            EditCommand::UppercaseSelection => self.uppercase_selection(),
            EditCommand::SwitchcaseSelection => self.switchcase_selection(),
            // Same command as `PasteCutBufferBefore`, both names are public
            EditCommand::Paste => self.paste_cut_buffer_before(),
            EditCommand::CopyFromStart => self.copy_from_start(),
            EditCommand::CopyFromStartLinewise => self.copy_from_start_linewise(),
            EditCommand::CopyFromLineStart => self.copy_from_line_start(),
            EditCommand::CopyFromLineNonBlankStart => self.copy_from_line_non_blank_start(),
            EditCommand::CopyToEnd => self.copy_from_end(),
            EditCommand::CopyToEndLinewise => self.copy_from_end_linewise(),
            EditCommand::CopyToLineEnd => self.copy_to_line_end(),
            EditCommand::CopyWordLeft => self.copy_word_left(),
            EditCommand::CopyBigWordLeft => self.copy_big_word_left(),
            EditCommand::CopyWordRight => self.copy_word_right(),
            EditCommand::CopyBigWordRight => self.copy_big_word_right(),
            EditCommand::CopyWordRightToNext => self.copy_word_right_to_next(),
            EditCommand::CopyBigWordRightToNext => self.copy_big_word_right_to_next(),
            EditCommand::CopyRightUntil(c) => self.copy_right_until_char(*c, false, true),
            EditCommand::CopyRightBefore(c) => self.copy_right_until_char(*c, true, true),
            EditCommand::CopyLeftUntil(c) => self.copy_left_until_char(*c, false, true),
            EditCommand::CopyLeftBefore(c) => self.copy_left_until_char(*c, true, true),
            EditCommand::CopyCurrentLine => {
                self.copy_ranges(Granularity::LineWise, |buf, c| {
                    Some(line::line_range(buf, c.head()))
                });
            }
            EditCommand::CopyLeft => {
                let ctx = self.motion_context();
                self.copy_ranges(Granularity::CharWise, |buf, c| {
                    let pos = ctx.caret(buf, c);
                    (pos > 0).then(|| prev_grapheme_boundary(buf, c.head())..pos)
                });
            }
            EditCommand::CopyRight => {
                let ctx = self.motion_context();
                self.copy_ranges(Granularity::CharWise, |buf, c| {
                    let pos = ctx.caret(buf, c);
                    let right = next_grapheme_boundary(buf, c.head());
                    (right > pos).then_some(pos..right)
                });
            }
            EditCommand::SwapCursorAndAnchor => self.line_buffer.map_cursors(|_, c| c.flip()),
            #[cfg(feature = "system_clipboard")]
            EditCommand::CutSelectionSystem => self.cut_selection_to_system(),
            #[cfg(feature = "system_clipboard")]
            EditCommand::CopySelectionSystem => {
                status = self.copy_selection_to_system();
            }
            #[cfg(feature = "system_clipboard")]
            EditCommand::PasteSystem => self.paste_from_system(),
            EditCommand::CutTextObject { text_object } => self.cut_text_object(*text_object),
            EditCommand::CopyTextObject { text_object } => self.copy_text_object(*text_object),
            EditCommand::AddTextObject { text_object } => self.add_text_object(*text_object),
            EditCommand::RemoveTextObject { text_object } => self.remove_text_object(*text_object),
            EditCommand::ReplaceTextObject { old, new } => self.replace_text_object(*old, *new),
            #[cfg(feature = "multicursor")]
            EditCommand::CopyCursorToLine(direction) => self.copy_cursor_to_line(*direction),
            #[cfg(feature = "multicursor")]
            EditCommand::KeepPrimaryCursor => self.keep_primary_cursor(),
            #[cfg(feature = "multicursor")]
            EditCommand::RemovePrimaryCursor => self.remove_primary_cursor(),
            #[cfg(feature = "multicursor")]
            EditCommand::RotatePrimaryCursor(direction) => self.rotate_primary_cursor(*direction),
            #[cfg(feature = "multicursor")]
            EditCommand::SplitSelectionOnNewlines => self.split_selection_on_newlines(),
            #[cfg(feature = "multicursor")]
            EditCommand::TrimSelectionWhitespace => self.trim_selection_whitespace(),
            #[cfg(feature = "multicursor")]
            EditCommand::RotateSelectionContents(direction) => {
                status = self.rotate_selection_contents(*direction);
            }
            #[cfg(feature = "multicursor")]
            EditCommand::SelectMatches(pattern) => self.select_matches(pattern),
            #[cfg(feature = "multicursor")]
            EditCommand::SplitSelections(pattern) => self.split_selections(pattern),
            #[cfg(feature = "multicursor")]
            EditCommand::FilterSelections { pattern, keep } => {
                self.filter_selections(pattern, *keep)
            }
        }
        let leaves_selection = matches!(command.edit_type(), EditType::MoveCursor { select: true })
            || matches!(command, EditCommand::PasteAtSelectionEdge { .. })
            || {
                #[cfg(feature = "multicursor")]
                {
                    matches!(command, EditCommand::RotateSelectionContents(_))
                }
                #[cfg(not(feature = "multicursor"))]
                {
                    false
                }
            }
            || (matches!(
                command,
                EditCommand::CopySelection
                    | EditCommand::LowercaseSelection
                    | EditCommand::UppercaseSelection
                    | EditCommand::SwitchcaseSelection
            ) && self.edit_mode.retains_selection_after_edit())
            || matches!(
                command,
                EditCommand::ReplaceTextObject { .. }
                    | EditCommand::AddTextObject { .. }
                    | EditCommand::RemoveTextObject { .. }
                    | EditCommand::CutTextObject { .. }
                    | EditCommand::CopyTextObject { .. }
            );
        if !leaves_selection {
            self.clear_selection();
        }

        self.commit_cursor();

        if status == EditCommandStatus::Inapplicable {
            return EditCommandStatus::Inapplicable;
        }

        if matches!(command.edit_type(), EditType::MoveCursor { .. })
            && *self.line_buffer.cursors() == initial_cursors
        {
            return EditCommandStatus::Inapplicable;
        }

        let new_undo_behavior = match (command, command.edit_type()) {
            (_, EditType::MoveCursor { .. }) => UndoBehavior::MoveCursor,
            (EditCommand::InsertChar(c), EditType::EditText) => UndoBehavior::InsertCharacter(*c),
            (EditCommand::Delete, EditType::EditText) => {
                let deleted_char = self.edit_stack.current().grapheme_right().chars().next();
                UndoBehavior::Delete(deleted_char)
            }
            (EditCommand::Backspace, EditType::EditText) => {
                let deleted_char = self.edit_stack.current().grapheme_left().chars().next();
                UndoBehavior::Backspace(deleted_char)
            }
            (_, EditType::UndoRedo | EditType::NoOp) => UndoBehavior::NoOp,
            (_, _) => UndoBehavior::CreateUndoPoint,
        };

        self.update_undo_state(new_undo_behavior);
        status
    }

    pub(crate) fn clear_selection(&mut self) {
        // Collapse every cursor to its caret (the visible position), not merely
        // drop the anchor: under `Block` the stored head sits on the far edge,
        // so dropping the anchor alone would strand the cursor one grapheme past
        // where it shows. Collapsing to `point(caret)` keeps it put; the commit
        // boundary re-widens it under the active policy. The caret is the
        // editor's policy-aware one: `LineBuffer::collapse_to_caret` always
        // reads block geometry, which under a bar steps a forward head back a
        // grapheme.
        let ctx = self.motion_context();
        self.line_buffer
            .map_cursors(|buf, c| Cursor::point(ctx.caret(buf, c)));
    }

    /// Compute per-cursor `(register_range, delete_range)` spans and apply
    /// `verb` atomically across all cursors.
    fn operate_cursors(
        &mut self,
        verb: OperatorVerb,
        granularity: Granularity,
        mut make_selection: impl FnMut(&str, Cursor) -> Option<Cursor>,
    ) {
        self.operate_ranges(verb, granularity, |buf, c| {
            let selection = make_selection(buf, c)?;
            // `register` is the span the cut buffer keeps; `delete` is the span
            // that leaves the buffer. They coincide except for a linewise
            // Cut/Copy of the *last* line: the deletion eats the preceding
            // terminator so no blank line is stranded, but the register must
            // hold only the line's content — otherwise a later linewise paste
            // re-introduces that newline as a spurious leading blank line.
            let pair = match granularity {
                Granularity::CharWise => {
                    let r = selection.start()..selection.end().min(buf.len());
                    (r.clone(), r)
                }
                Granularity::LineWise => {
                    let s = line::start_of_line(buf, selection.start());
                    match verb {
                        // Change keeps the line terminators: only the lines'
                        // content is consumed, so one blank line remains for
                        // the re-entered insert mode. Register and deletion
                        // coincide.
                        OperatorVerb::Change => {
                            let r = s..line::end_of_line(buf, selection.end());
                            (r.clone(), r)
                        }
                        // Cut/Copy/Erase consume whole lines including the
                        // trailing `\n`. On the last line (no trailing `\n`)
                        // the *deletion* eats the whole preceding terminator
                        // instead so no stray blank line is left — 2 bytes for
                        // a `\r\n`, so the `\r` is not orphaned. The *register*
                        // keeps just `s..e` so a later linewise paste does not
                        // gain a leading blank line.
                        _ => {
                            let e =
                                line::start_of_next_line(buf, selection.end()).unwrap_or(buf.len());
                            let delete_start = if e == buf.len() && s > 0 {
                                if buf[..s].ends_with("\r\n") {
                                    s - 2
                                } else {
                                    s - 1
                                }
                            } else {
                                s
                            };
                            (s..e, delete_start..e)
                        }
                    }
                }
            };
            Some(pair)
        });
    }

    /// Low-level multi-cursor operator engine taking explicit
    /// `(register_range, delete_range)` pairs per cursor.
    fn operate_ranges(
        &mut self,
        verb: OperatorVerb,
        granularity: Granularity,
        mut make_ranges: impl FnMut(&str, Cursor) -> Option<(Range<usize>, Range<usize>)>,
    ) {
        let (ops, entries): (Vec<Option<Range<usize>>>, Vec<String>) = {
            let buf = self.line_buffer.get_buffer();
            let cursors = self.line_buffer.cursors().cursors();
            let mut ops = Vec::with_capacity(cursors.len());
            let mut entries = Vec::with_capacity(cursors.len());
            for &c in cursors {
                match make_ranges(buf, c) {
                    Some((reg, del)) => {
                        let slice = if reg.start < reg.end {
                            buf[reg].to_owned()
                        } else {
                            String::new()
                        };
                        entries.push(slice);
                        ops.push(Some(del));
                    }
                    None => {
                        entries.push(String::new());
                        ops.push(None);
                    }
                }
            }
            (ops, entries)
        };

        if matches!(
            verb,
            OperatorVerb::Cut | OperatorVerb::Change | OperatorVerb::Copy
        ) {
            write_clipboard_entries(self.cut_buffer.deref_mut(), entries, granularity);
        }

        if matches!(
            verb,
            OperatorVerb::Cut | OperatorVerb::Change | OperatorVerb::Erase
        ) {
            let mut ops = ops;
            if ops.len() > 1 {
                merge_overlapping_delete_ops(&mut ops, self.line_buffer.cursors().cursors());
            }
            self.line_buffer
                .edit_cursors_indexed(OverlapPolicy::Coalesce, |i, _, c| match &ops[i] {
                    Some(del) if del.start <= del.end => Edit::delete(del.clone()),
                    _ => Edit::noop(c.head()),
                });
        }
    }

    /// Cut one explicit range per cursor into `cut_buffer` with `granularity`.
    fn cut_ranges(
        &mut self,
        granularity: Granularity,
        mut make_range: impl FnMut(&str, Cursor) -> Option<Range<usize>>,
    ) {
        self.operate_ranges(OperatorVerb::Cut, granularity, |buf, c| {
            let r = make_range(buf, c)?;
            Some((r.clone(), r))
        });
    }

    /// Copy one explicit range per cursor into `cut_buffer` with `granularity`.
    fn copy_ranges(
        &mut self,
        granularity: Granularity,
        mut make_range: impl FnMut(&str, Cursor) -> Option<Range<usize>>,
    ) {
        self.operate_ranges(OperatorVerb::Copy, granularity, |buf, c| {
            let r = make_range(buf, c)?;
            Some((r.clone(), r))
        });
    }

    /// Plant or clear a selection anchor explicitly — retained only for test
    /// setup. Production selections open through [`move_head_to`](Self::move_head_to)
    /// (`put_cursor`) or the `Block` min-width-1 commit, neither of which needs
    /// this.
    #[cfg(test)]
    fn update_selection_anchor(&mut self, select: bool) {
        if select {
            if self.line_buffer.selection_anchor().is_none() {
                self.line_buffer
                    .set_selection_anchor(Some(self.insertion_point()));
            }
        } else {
            self.clear_selection();
        }
    }

    /// Set the current edit mode
    pub fn set_edit_mode(&mut self, mode: PromptEditMode) {
        // Called on every repaint, so skip the work when nothing relevant moved.
        // `commit_cursor` depends only on the rest policy, and the cursor is
        // already committed under the old one; re-normalize only when the policy
        // actually changes (e.g. Vi insert → normal tightens to `OnGrapheme`).
        let policy_changed = mode.rest_policy() != self.edit_mode.rest_policy();
        self.edit_mode = mode;
        // `sync_edit_mode` may have already adopted this policy without
        // committing (a command-less transition), so `policy_changed` can read
        // false here even though the cursor still owes a settle.
        if policy_changed || self.policy_unsettled {
            self.commit_cursor();
        }
    }

    /// Whether a rest-policy change is awaiting a commit (see
    /// [`policy_unsettled`](Self::policy_unsettled) field).
    pub(crate) fn policy_unsettled(&self) -> bool {
        self.policy_unsettled
    }

    /// Set whether a block-caret left/right motion crosses line terminators (see
    /// the [`cross_line_cursor`](Self::cross_line_cursor) field).
    pub(crate) fn set_cross_line_cursor(&mut self, cross: bool) {
        self.cross_line_cursor = cross;
    }

    /// Adopt `mode`'s rest policy *without* committing the cursor.
    ///
    /// Called at the parse seam, before the events a mode transition emitted
    /// are run, so those commands resolve under the new `RestPolicy` (e.g.
    /// the Esc→normal grapheme step-back reads `OnGrapheme`). The cursor is
    /// deliberately left where insert mode put it: the emitted commands move
    /// and commit it under the new policy, and any no-command transition is
    /// settled by the pre-paint `set_edit_mode`. Committing here would pull a
    /// caret at the line end back a grapheme, double-stepping the Esc move.
    pub fn sync_edit_mode(&mut self, mode: PromptEditMode) {
        if mode.rest_policy() != self.edit_mode.rest_policy() {
            self.policy_unsettled = true;
        }
        self.edit_mode = mode;
    }

    /// Normalize all cursors at the single commit boundary: clamp + grapheme-snap
    /// (universal), then apply the active mode's [`RestPolicy`]. Total and
    /// idempotent, so it is safe to call after any state change — including ones
    /// that move the cursor outside the command path (e.g. history navigation),
    /// which must still settle a vi-normal caret off the line end.
    pub(crate) fn commit_cursor(&mut self) {
        let policy = self.edit_mode.rest_policy();
        self.line_buffer
            .map_cursors(|buf, c| commit(buf, c, policy));
        self.policy_unsettled = false;
    }

    /// Plain head move with no `put_cursor` geometry — retained only for test
    /// setup. Production motions route through [`move_head_to`](Self::move_head_to)
    /// so selections get the inclusive anchor-flip.
    #[cfg(test)]
    fn move_to_position(&mut self, position: usize, select: bool) {
        self.line_buffer.move_head(position, select);
    }

    /// Snapshot of the editor's current motion/caret configuration.
    fn motion_context(&self) -> MotionContext {
        MotionContext {
            geom: self.caret_geometry(),
            policy: self.edit_mode.rest_policy(),
            cross_line_cursor: self.cross_line_cursor,
        }
    }

    /// Caret geometry of the active mode: [`CaretGeometry::Block`] for vi normal
    /// / visual (an inclusive motion lands *on* a grapheme and the operator eats
    /// it), [`CaretGeometry::Bar`] for emacs / vi insert (`Between`, resting on
    /// the trailing boundary). Drives the forward word-end landing and operator
    /// inclusivity in [`resolve_motion`] and the selection extension in
    /// [`Cursor::put_cursor`].
    fn caret_geometry(&self) -> CaretGeometry {
        if self.edit_mode.rest_policy() == RestPolicy::Between {
            CaretGeometry::Bar
        } else {
            CaretGeometry::Block
        }
    }

    /// Place every cursor's caret on the grapheme at `target` via
    /// [`Cursor::put_cursor`] (Helix's central op), collapsing the selection
    /// unless `select` keeps the anchor, then normalize at the commit boundary.
    fn move_head_to(&mut self, target: usize, select: bool) {
        let geom = self.caret_geometry();
        self.place_cursors(|buf, c| c.put_cursor(buf, target, Movement::select(select), geom));
    }

    /// Map every cursor in the cursor set and normalize at the commit boundary —
    /// the shared tail of every placement strategy.
    fn place_cursors(&mut self, f: impl FnMut(&str, Cursor) -> Cursor) {
        self.line_buffer.map_cursors(f);
        self.commit_cursor();
    }

    /// Install an already-placed [`Cursor`] and normalize it at the commit
    /// boundary.
    #[allow(dead_code)]
    fn place(&mut self, next: Cursor) {
        self.line_buffer.set_cursor(next);
        self.commit_cursor();
    }

    /// The active mode's selection model: how `Extend` places the head (vi-visual
    /// `CoverLanding` vs bar/helix `Span`). Orthogonal to [`caret_geometry`](Self::caret_geometry).
    fn caret_extent(&self) -> SelectionExtent {
        self.edit_mode.selection_extent()
    }

    /// Lower a [`MotionTarget`] onto every cursor (the `Move`/`Extend` path):
    /// resolve each head per the active policy, then place it — collapsing the
    /// selection unless `select` keeps the anchor. The shared sink the legacy
    /// `MoveWord*` sugar funnels through, so they behave identically to an
    /// equivalent `Move`/`Extend` command.
    fn apply_move(&mut self, target: MotionTarget, select: bool) {
        let ctx = self.motion_context();
        self.place_cursors(|buf, c| {
            let origin = ctx.caret(buf, c);
            let head = ctx.resolve_head(buf, origin, target);
            c.put_cursor(buf, head, Movement::select(select), ctx.geom)
        });
    }

    /// Lower an operator over a [`MotionTarget`] onto the buffer (the
    /// `Cut`/`Copy` path) at char-wise granularity. The shared sink the legacy
    /// `CutWord*`/`CopyWord*` sugar funnels through: `operator_span`'s `op_end`
    /// already encodes inclusivity, so the consumed range matches the old
    /// hand-built `insertion_point..*_index` ranges.
    fn apply_operator(&mut self, target: MotionTarget, verb: OperatorVerb) {
        let ctx = self.motion_context();
        self.operate_cursors(verb, Granularity::CharWise, |buf, c| {
            Some(operator_span(buf, ctx.caret(buf, c), target, ctx.geom))
        });
    }

    pub(crate) fn move_line_up(&mut self, select: bool) {
        let ctx = self.motion_context();
        self.place_cursors(
            |buf, c| match line::line_up_target(buf, ctx.caret(buf, c)) {
                Some(target) => c.put_cursor(buf, target, Movement::select(select), ctx.geom),
                None => c,
            },
        );
    }

    pub(crate) fn move_line_down(&mut self, select: bool) {
        let ctx = self.motion_context();
        self.place_cursors(
            |buf, c| match line::line_down_target(buf, ctx.caret(buf, c)) {
                Some(target) => c.put_cursor(buf, target, Movement::select(select), ctx.geom),
                None => c,
            },
        );
    }

    /// Get the text of the current [`LineBuffer`]
    pub fn get_buffer(&self) -> &str {
        self.line_buffer.get_buffer()
    }

    /// Edit the [`LineBuffer`] in an undo-safe manner.
    pub fn edit_buffer<F>(&mut self, func: F, undo_behavior: UndoBehavior)
    where
        F: FnOnce(&mut LineBuffer),
    {
        self.update_undo_state(undo_behavior);
        func(&mut self.line_buffer);
    }

    /// Set the text of the current [`LineBuffer`] given the specified [`UndoBehavior`]
    /// Insertion point update to the end of the buffer.
    pub(crate) fn set_buffer(&mut self, buffer: String, undo_behavior: UndoBehavior) {
        self.line_buffer.set_buffer(buffer);
        // History navigation replaces the buffer outside the command path, so
        // normalize the cursor here too (e.g. Vi normal must not sit past the end).
        self.commit_cursor();
        self.update_undo_state(undo_behavior);
    }

    pub(crate) fn insertion_point(&self) -> usize {
        // The visible / edit position is policy-dependent: a `Between` (bar)
        // cursor sits at the head; a `Block` cursor sits at the caret (its left
        // edge). This is the one place that distinction lives — motions, edits
        // and callers all read it from here.
        self.motion_context()
            .caret(self.line_buffer.get_buffer(), self.line_buffer.cursor())
    }

    /// Where completion treats the cursor: the *end* of the word under it.
    ///
    /// A caret cursor rests *on* a grapheme and [`Self::insertion_point`]
    /// reports that grapheme's start, so completing there strands it
    /// (`foo` -> `foobaro`). Complete at its far edge instead — where insert
    /// mode sits, since leaving insert steps one grapheme back.
    pub(crate) fn completion_point(&self) -> usize {
        let pos = self.insertion_point();
        if self.edit_mode.rest_policy() == RestPolicy::Between {
            return pos;
        }
        let buf = self.line_buffer.get_buffer();
        // Grapheme-aware: `pos + 1` would split a multi-byte grapheme.
        // Yields `buf.len()` at the end, so no separate guard.
        let next = next_grapheme_boundary(buf, pos);
        // No current policy rests the caret *on* a line terminator (`Block`
        // widens backward off it), but a Helix-faithful policy that does would
        // otherwise pull the newline into the completed span and join the two
        // lines. The word ends at the caret there.
        if buf[pos..next].starts_with(['\n', '\r']) {
            pos
        } else {
            next
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.line_buffer.is_empty()
    }

    pub(crate) fn is_cursor_at_first_line(&self) -> bool {
        self.line_buffer.is_cursor_at_first_line()
    }

    pub(crate) fn is_cursor_at_last_line(&self) -> bool {
        self.line_buffer.is_cursor_at_last_line()
    }

    /// Whether the cursor holds a selection rather than resting as a caret.
    ///
    /// Under a bar caret the resting cursor is an empty point, so any
    /// non-empty cursor is a selection and shape settles it. A block caret
    /// rests as a min-width-1 range, so shape alone cannot tell a resting
    /// caret from a `v`-started one-grapheme selection; only the mode can.
    /// Asking the mode under a bar caret too would miss the shift-selections
    /// emacs and vi insert can hold.
    pub(crate) fn cursor_is_a_selection(&self) -> bool {
        let cursor = self.line_buffer.cursor();
        if self.caret_geometry() == CaretGeometry::Block {
            next_grapheme_boundary(self.get_buffer(), cursor.start()) < cursor.end()
                || (!cursor.is_empty() && self.edit_mode.is_selection_mode())
        } else {
            !cursor.is_empty()
        }
    }

    pub(crate) fn is_cursor_at_buffer_end(&self) -> bool {
        let buf = self.get_buffer();
        // A selection is never a clean end-of-buffer point: accepting a hint
        // here would run through `prepare_append_at_buffer_end` and silently
        // drop it.
        if self.cursor_is_a_selection() {
            return false;
        }
        // Measure from the visible caret: `insertion_point` already resolves
        // the covered grapheme for Block and the trailing gap for Bar, whether
        // the cursor is a point or a min-width-1 block.
        let caret = self.insertion_point();
        if self.caret_geometry() == CaretGeometry::Block {
            next_grapheme_boundary(buf, caret) == buf.len()
        } else {
            caret == buf.len()
        }
    }

    pub(crate) fn reset_undo_stack(&mut self) {
        self.edit_stack.reset();
    }

    pub(crate) fn move_to_start(&mut self, select: bool) {
        self.move_head_to(0, select);
    }

    pub(crate) fn move_to_end(&mut self, select: bool) {
        self.move_head_to(self.line_buffer.len(), select);
    }

    /// Place the edit point *past the last grapheme* (at `len`) so the next
    /// insert appends rather than splitting. A block caret rests one grapheme
    /// inward from the end, so a plain insert there lands *before* the final
    /// character — accepting a trailing history hint must append instead. Does
    /// not commit, so the following `InsertString` reads this position.
    pub(crate) fn prepare_append_at_buffer_end(&mut self) {
        // Collapse to a bare point, don't just move the head: a resting block
        // caret is anchored (a helix "cursor" is a 1-wide selection), and
        // `set_insertion_point` would keep that anchor. The append then runs
        // through `insert_str`'s `delete_selection` and eats the covered
        // grapheme -- accepting the hint "-add" on "ssh" gave "ss-add".
        let end = self.line_buffer.len();
        self.line_buffer.map_cursors(|_, _| Cursor::point(end));
    }

    pub(crate) fn move_to_line_start(&mut self, select: bool) {
        let geom = self.caret_geometry();
        self.place_cursors(|buf, c| {
            let target = line::start_of_line(buf, c.head());
            c.put_cursor(buf, target, Movement::select(select), geom)
        });
    }

    pub(crate) fn move_to_line_non_blank_start(&mut self, select: bool) {
        let geom = self.caret_geometry();
        self.place_cursors(|buf, c| {
            let target = line::non_blank_start_or_eol(buf, c.head());
            c.put_cursor(buf, target, Movement::select(select), geom)
        });
    }

    pub(crate) fn move_to_line_end(&mut self, select: bool) {
        let geom = self.caret_geometry();
        self.place_cursors(|buf, c| {
            let target = line::end_of_line(buf, c.head());
            c.put_cursor(buf, target, Movement::select(select), geom)
        });
    }

    fn undo(&mut self) {
        let val = self.edit_stack.undo();
        self.line_buffer = val.clone();
    }

    fn redo(&mut self) {
        let val = self.edit_stack.redo();
        self.line_buffer = val.clone();
    }

    pub(crate) fn update_undo_state(&mut self, undo_behavior: UndoBehavior) {
        if matches!(undo_behavior, UndoBehavior::NoOp) {
            self.last_undo_behavior = UndoBehavior::NoOp;
            return;
        }
        if !undo_behavior.create_undo_point_after(&self.last_undo_behavior) {
            self.edit_stack.undo();
        }
        self.edit_stack.insert(self.line_buffer.clone());
        self.last_undo_behavior = undo_behavior;
    }

    // The dedicated `*Linewise` cut/copy methods below back the legacy public
    // `EditCommand` variants only — every builtin binding now lowers through
    // `operate` + `Granularity::LineWise` (with the `Change` verb covering the
    // `leave_blank_line` flavor). Linewise span fixes belong in `operate` /
    // `core_editor::line`, not here.

    fn cut_current_line(&mut self) {
        self.cut_ranges(Granularity::LineWise, |buf, c| {
            let r = line::line_range(buf, c.head());
            (!r.is_empty()).then_some(r)
        });
    }

    fn cut_from_start(&mut self) {
        let ctx = self.motion_context();
        self.cut_ranges(Granularity::CharWise, |buf, c| {
            let pos = ctx.caret(buf, c);
            (pos > 0).then_some(0..pos)
        });
    }

    fn cut_from_start_linewise(&mut self, leave_blank_line: bool) {
        let ctx = self.motion_context();
        self.cut_ranges(Granularity::LineWise, |buf, c| {
            let insertion_offset = ctx.caret(buf, c);
            let end_offset = buf[insertion_offset..]
                .find('\n')
                .map_or(buf.len(), |offset| {
                    // When leave_blank_line is true, we do **not** add 1 to the offset
                    // So there will remain an empty line after the operation
                    if leave_blank_line {
                        insertion_offset + offset
                    } else {
                        insertion_offset + offset + 1
                    }
                });
            (end_offset > 0).then_some(0..end_offset)
        });
    }

    fn cut_from_line_start(&mut self) {
        let ctx = self.motion_context();
        self.cut_ranges(Granularity::CharWise, |buf, c| {
            let pos = ctx.caret(buf, c);
            let start = line::start_of_line(buf, c.head());
            (start < pos).then_some(start..pos)
        });
    }

    fn cut_from_line_non_blank_start(&mut self) {
        let ctx = self.motion_context();
        self.cut_ranges(Granularity::CharWise, |buf, c| {
            let pos = ctx.caret(buf, c);
            let other = line::non_blank_start_or_eol(buf, c.head());
            Some(min(pos, other)..max(pos, other))
        });
    }

    fn cut_from_end(&mut self) {
        let ctx = self.motion_context();
        self.cut_ranges(Granularity::CharWise, |buf, c| {
            let pos = ctx.caret(buf, c);
            (pos < buf.len()).then_some(pos..buf.len())
        });
    }

    fn cut_from_end_linewise(&mut self, leave_blank_line: bool) {
        let ctx = self.motion_context();
        self.operate_ranges(OperatorVerb::Cut, Granularity::LineWise, |buf, c| {
            let len = buf.len();
            let nl = buf[..ctx.caret(buf, c)].rfind('\n');
            // The register keeps content from the line start only (no leading
            // terminator) so a later linewise paste gains no blank line. The
            // deletion eats the preceding terminator when not leaving a blank
            // line — the whole `\r\n` for CRLF (see `LineBuffer`'s line-ending
            // contract). Same register/delete split as `operate_cursors`.
            let register_start = nl.map_or(0, |offset| offset + 1);
            let delete_start = nl.map_or(0, |offset| {
                if leave_blank_line {
                    offset + 1
                } else if buf[..offset].ends_with('\r') {
                    offset - 1
                } else {
                    offset
                }
            });
            (delete_start < len).then_some((register_start..len, delete_start..len))
        });
    }

    fn cut_to_line_end(&mut self) {
        let ctx = self.motion_context();
        self.cut_ranges(Granularity::CharWise, |buf, c| {
            let pos = ctx.caret(buf, c);
            let eol = line::end_of_line(buf, c.head());
            (pos < eol).then_some(pos..eol)
        });
    }

    fn kill_line(&mut self) {
        let ctx = self.motion_context();
        self.cut_ranges(Granularity::CharWise, |buf, c| {
            let pos = ctx.caret(buf, c);
            let eol = line::end_of_line(buf, c.head());
            if pos == eol {
                if !c.is_empty() {
                    Some(c.to_range())
                } else {
                    let next = next_grapheme_boundary(buf, c.head());
                    (pos < next).then_some(pos..next)
                }
            } else {
                Some(pos..eol)
            }
        });
    }

    fn cut_word_left(&mut self) {
        self.apply_operator(
            word_target(WordKind::Unicode, WordEdge::Start, Direction::Backward),
            OperatorVerb::Cut,
        );
    }

    fn cut_big_word_left(&mut self) {
        self.apply_operator(
            word_target(WordKind::LongWord, WordEdge::Start, Direction::Backward),
            OperatorVerb::Cut,
        );
    }

    fn cut_word_right(&mut self) {
        // emacs `M-d`: consume to the current word's trailing boundary (no skip).
        // Under a bar caret the operator span runs `origin..trailing`, matching
        // the old `insertion_point..word_right_index`.
        self.apply_operator(
            word_target(WordKind::Unicode, WordEdge::End, Direction::Forward),
            OperatorVerb::Cut,
        );
    }

    fn cut_big_word_right(&mut self) {
        self.apply_operator(
            word_target(WordKind::LongWord, WordEdge::End, Direction::Forward),
            OperatorVerb::Cut,
        );
    }

    fn cut_word_right_to_next(&mut self) {
        self.apply_operator(
            word_target(WordKind::Unicode, WordEdge::Start, Direction::Forward),
            OperatorVerb::Cut,
        );
    }

    fn cut_big_word_right_to_next(&mut self) {
        self.apply_operator(
            word_target(WordKind::LongWord, WordEdge::Start, Direction::Forward),
            OperatorVerb::Cut,
        );
    }

    fn cut_char(&mut self) {
        let ctx = self.motion_context();
        self.cut_ranges(Granularity::CharWise, |buf, c| {
            if !c.is_empty() {
                Some(c.to_range())
            } else {
                let pos = ctx.caret(buf, c);
                let next = next_grapheme_boundary(buf, c.head());
                Some(pos..next)
            }
        });
    }

    fn paste_at_selection_edge(&mut self, direction: Direction, count: usize) {
        let cursor_count = self.line_buffer.cursors().len();
        let (entries, granularity) =
            resolve_clipboard_entries(self.cut_buffer.deref_mut(), cursor_count);
        if granularity != Granularity::CharWise || entries.iter().all(String::is_empty) {
            return;
        }
        let to_paste: Vec<String> = entries.into_iter().map(|e| e.repeat(count)).collect();
        self.line_buffer
            .edit_cursors_indexed(OverlapPolicy::Coalesce, |i, _, c| {
                let at = match direction {
                    Direction::Forward => c.end(),
                    Direction::Backward => c.start(),
                };
                Edit::replace(at..at, to_paste[i].as_str(), PostEditCursor::Select)
            });
    }

    fn move_right_until_char(
        &mut self,
        c: char,
        before_char: bool,
        current_line: bool,
        select: bool,
    ) {
        let ctx = self.motion_context();
        self.place_cursors(|buf, cursor| {
            let Some(found) = find_char_right_at(buf, cursor.head(), c, current_line) else {
                // Miss: no movement; only settle the selection per `select`.
                return if select {
                    cursor
                } else {
                    Cursor::point(ctx.caret(buf, cursor))
                };
            };
            let target = if before_char {
                prev_grapheme_boundary(buf, found)
            } else {
                found
            };
            cursor.put_cursor(buf, target, Movement::select(select), ctx.geom)
        });
    }

    fn move_left_until_char(
        &mut self,
        c: char,
        before_char: bool,
        current_line: bool,
        select: bool,
    ) {
        let ctx = self.motion_context();
        self.place_cursors(|buf, cursor| {
            let Some(found) = find_char_left_at(buf, cursor, c, current_line) else {
                return if select {
                    cursor
                } else {
                    Cursor::point(ctx.caret(buf, cursor))
                };
            };
            let target = if before_char {
                found + c.len_utf8()
            } else {
                found
            };
            cursor.put_cursor(buf, target, Movement::select(select), ctx.geom)
        });
    }

    fn cut_right_until_char(&mut self, c: char, before_char: bool, current_line: bool) {
        let ctx = self.motion_context();
        self.cut_ranges(Granularity::CharWise, |buf, cursor| {
            let index = find_char_right_at(buf, cursor.head(), c, current_line)?;
            let extra = if before_char { 0 } else { c.len_utf8() };
            let start = ctx.caret(buf, cursor);
            let end = index + extra;
            (start < end).then_some(start..end)
        });
    }

    fn cut_left_until_char(&mut self, c: char, before_char: bool, current_line: bool) {
        let ctx = self.motion_context();
        self.cut_ranges(Granularity::CharWise, |buf, cursor| {
            let index = find_char_left_at(buf, cursor, c, current_line)?;
            let extra = if before_char { c.len_utf8() } else { 0 };
            let start = index + extra;
            let end = ctx.caret(buf, cursor);
            (start < end).then_some(start..end)
        });
    }

    fn replace_char(&mut self, character: char) {
        use unicode_segmentation::UnicodeSegmentation;
        let replacements: Vec<(Range<usize>, String)> = {
            let buf = self.line_buffer.get_buffer();
            self.line_buffer
                .cursors()
                .cursors()
                .iter()
                .map(|c| {
                    if !c.is_empty() {
                        // Visual `r`: replace every grapheme in the selection with
                        // `character`, preserving line terminators — vim's `r`
                        // over a selection.
                        let range = c.to_range();
                        let replacement: String = buf[range.clone()]
                            .graphemes(true)
                            .map(|g| {
                                if g == "\n" || g == "\r\n" || g == "\r" {
                                    g.to_string()
                                } else {
                                    character.to_string()
                                }
                            })
                            .collect();
                        (range, replacement)
                    } else {
                        let start = c.caret(buf);
                        let end = next_grapheme_boundary(buf, start);
                        (start..end, character.to_string())
                    }
                })
                .collect()
        };
        self.line_buffer
            .edit_cursors_indexed(OverlapPolicy::Coalesce, |i, _, _| {
                let (range, replacement) = &replacements[i];
                Edit::replace(range.clone(), replacement.as_str(), PostEditCursor::Start)
            });
    }

    fn replace_chars(&mut self, n_chars: usize, string: &str) {
        self.line_buffer
            .edit_cursors(OverlapPolicy::Coalesce, |buf, c| {
                let start = c.caret(buf);
                let mut end = start;
                for _ in 0..n_chars {
                    end = next_grapheme_boundary(buf, end);
                }
                Edit::replace(start..end, string, PostEditCursor::End)
            });
    }

    fn move_left(&mut self, select: bool) {
        self.apply_move(MotionTarget::Grapheme(Direction::Backward), select);
    }

    fn move_right(&mut self, select: bool) {
        self.apply_move(MotionTarget::Grapheme(Direction::Forward), select);
    }

    fn select_all(&mut self) {
        let end = self.line_buffer.len();
        self.line_buffer.map_cursors(|_, _| Cursor::new(0, end));
    }

    /// Helix `x`: snap out to whole lines, or take one more when already there.
    ///
    /// The "already there" test is what no composition of existing commands can
    /// express: [`Select`](EditCommand::Select) re-anchors at the origin and
    /// [`Extend`](EditCommand::Extend) keeps its anchor, so neither can move
    /// both edges to line boundaries *and* notice they were there already.
    fn select_line(&mut self) {
        self.place_cursors(|buf, cursor| {
            let (start, end) = (cursor.start(), cursor.end());
            let first = line::start_of_line(buf, start);
            // The last byte covered, which for a point is the position itself. Taken
            // off `end` since that is the exclusive edge and may already be the next
            // line's first byte.
            let last = if end > start {
                prev_grapheme_boundary(buf, end)
            } else {
                start
            };
            // `None` at an unterminated last line, where the buffer end is the edge.
            let after = line::start_of_next_line(buf, last).unwrap_or(buf.len());
            let head = if start == first && end == after {
                line::start_of_next_line(buf, after).unwrap_or(buf.len())
            } else {
                after
            };
            Cursor::new(first, head)
        });
    }

    #[cfg(feature = "system_clipboard")]
    fn cut_selection_to_system(&mut self) {
        if self
            .line_buffer
            .cursors()
            .cursors()
            .iter()
            .all(Cursor::is_empty)
        {
            return;
        }
        let entries = self.selected_entries();
        write_clipboard_entries(
            self.system_clipboard.deref_mut(),
            entries,
            Granularity::CharWise,
        );
        self.cut_selection_to_cut_buffer(Granularity::CharWise);
    }

    fn cut_selection_to_cut_buffer(&mut self, granularity: Granularity) {
        if self
            .line_buffer
            .cursors()
            .cursors()
            .iter()
            .all(Cursor::is_empty)
        {
            return;
        }
        self.operate_cursors(OperatorVerb::Cut, granularity, |_, c| {
            (!c.is_empty()).then_some(c)
        });
        self.clear_selection();
    }

    /// Helix `Alt-d`: drop the selection without touching the cut buffer.
    ///
    /// `OperatorVerb::Erase` is the register-free deletion the motion-shaped
    /// `Erase` already uses; only the span differs.
    fn erase_selection(&mut self) {
        if self
            .line_buffer
            .cursors()
            .cursors()
            .iter()
            .all(Cursor::is_empty)
        {
            return;
        }
        self.operate_cursors(OperatorVerb::Erase, Granularity::CharWise, |_, c| {
            (!c.is_empty()).then_some(c)
        });
        self.clear_selection();
    }

    fn selected_entries(&self) -> Vec<String> {
        let buf = self.line_buffer.get_buffer();
        self.line_buffer
            .cursors()
            .cursors()
            .iter()
            .map(|c| {
                if c.is_empty() {
                    String::new()
                } else {
                    buf[c.to_range()].to_owned()
                }
            })
            .collect()
    }

    #[cfg(feature = "system_clipboard")]
    fn copy_selection_to_system(&mut self) -> EditCommandStatus {
        if self
            .line_buffer
            .cursors()
            .cursors()
            .iter()
            .all(Cursor::is_empty)
        {
            return EditCommandStatus::Inapplicable;
        }
        let entries = self.selected_entries();
        self.system_clipboard
            .set_entries(entries, Granularity::CharWise);
        EditCommandStatus::Applied
    }

    fn copy_selection_to_cut_buffer(&mut self) -> EditCommandStatus {
        if self
            .line_buffer
            .cursors()
            .cursors()
            .iter()
            .all(Cursor::is_empty)
        {
            return EditCommandStatus::Inapplicable;
        }
        let entries = self.selected_entries();
        self.cut_buffer.set_entries(entries, Granularity::CharWise);
        EditCommandStatus::Applied
    }

    fn transform_selections(&mut self, mut f: impl FnMut(&str) -> String) {
        let replacements: Vec<Option<(Range<usize>, String, PostEditCursor)>> = {
            let buf = self.line_buffer.get_buffer();
            self.line_buffer
                .cursors()
                .cursors()
                .iter()
                .map(|c| {
                    if c.is_empty() {
                        None
                    } else {
                        let range = c.to_range();
                        let post = if c.head() >= c.anchor() {
                            PostEditCursor::Select
                        } else {
                            PostEditCursor::SelectBackward
                        };
                        Some((range.clone(), f(&buf[range]), post))
                    }
                })
                .collect()
        };
        self.line_buffer
            .edit_cursors_indexed(OverlapPolicy::Reject, |i, _, c| {
                if let Some((range, replacement, post)) = &replacements[i] {
                    Edit::replace(range.clone(), replacement.as_str(), *post)
                } else {
                    Edit::noop(c.head())
                }
            });
    }

    fn lowercase_selection(&mut self) {
        self.transform_selections(str::to_ascii_lowercase);
    }

    fn uppercase_selection(&mut self) {
        self.transform_selections(str::to_ascii_uppercase);
    }

    fn switchcase_selection(&mut self) {
        self.transform_selections(|s| {
            s.chars()
                .map(|ch| {
                    if ch.is_ascii_lowercase() {
                        ch.to_ascii_uppercase()
                    } else {
                        ch.to_ascii_lowercase()
                    }
                })
                .collect()
        });
    }

    pub(crate) fn has_multiple_cursors(&self) -> bool {
        self.line_buffer.cursors().len() > 1
    }

    #[cfg(feature = "multicursor")]
    pub(crate) fn collapse_to_primary_cursor(&mut self) {
        self.line_buffer.collapse_to_primary();
    }

    /// Render spans for all non-primary cursors in ascending buffer order.
    #[cfg(feature = "multicursor")]
    pub(crate) fn secondary_cursor_spans(&self) -> Vec<CursorRenderSpan> {
        let buf = self.get_buffer();
        let ctx = self.motion_context();
        let primary_idx = self.line_buffer.cursors().primary_index();
        let cursors = self.line_buffer.cursors().cursors();
        cursors[..primary_idx]
            .iter()
            .chain(&cursors[primary_idx + 1..])
            .map(|&c| {
                let pos = ctx.caret(buf, c);
                let head_cell = if pos < buf.len() {
                    pos..next_grapheme_boundary(buf, pos)
                } else {
                    pos..pos
                };
                CursorRenderSpan {
                    selection: c.to_range(),
                    head_cell,
                }
            })
            .collect()
    }

    /// If a selection is active returns the selected range, otherwise None.
    /// The range is guaranteed to be ascending.
    pub fn get_selection(&self) -> Option<(usize, usize)> {
        self.line_buffer.get_selection()
    }

    /// The one-grapheme cell the caret rests on inside the active selection,
    /// or `None` when there is no selection, the cell falls outside the
    /// selected range, or the caret geometry is a bar (emacs / vi insert rest
    /// *between* graphemes, so no cell belongs to the cursor).
    ///
    /// This is the cell a distinct cursor style may claim: helix renders its
    /// primary cursor with an own style *inside* the selection, and a flat
    /// selection style (e.g. reverse video) painted over the whole range can
    /// otherwise swallow the terminal cursor entirely.
    pub(crate) fn selection_head_cell(&self) -> Option<(usize, usize)> {
        let (from, to) = self.get_selection()?;
        if self.caret_geometry() != CaretGeometry::Block {
            return None;
        }
        let cell_start = self.insertion_point();
        let cell_end = next_grapheme_boundary(self.get_buffer(), cell_start);
        (cell_start < to && cell_end > from).then_some((cell_start, cell_end))
    }

    fn backspace(&mut self) {
        self.line_buffer.delete_cursors(|buf, c| {
            if !c.is_empty() {
                c.to_range()
            } else {
                let pos = c.caret(buf);
                prev_grapheme_boundary(buf, c.head()).min(pos)..pos
            }
        });
    }

    /// Cut the grapheme left of the caret into the cut buffer (vi `X`).
    ///
    /// Intended for vi normal mode only, where there is no selection, since
    /// visual `X` is dispatched as a linewise `CutSelection`. Bound directly
    /// elsewhere, a selection could exist, so clear it first: `X` always means
    /// "delete the grapheme before the caret," and clearing avoids leaving a
    /// stale anchor pointing into the mutated buffer. The cut is clamped to
    /// the current line so `X` never crosses a terminator (unconditional,
    /// unlike the `cross_line_cursor`-gated clamp in `resolve_head`).
    fn cut_char_left(&mut self) {
        self.clear_selection();
        let ctx = self.motion_context();
        self.cut_ranges(Granularity::CharWise, |buf, c| {
            let cur_pos = ctx.caret(buf, c);
            let left_index = prev_grapheme_boundary(buf, c.head());
            let line_start = line::line_range(buf, c.head()).start;
            (left_index < cur_pos && left_index >= line_start).then_some(left_index..cur_pos)
        });
    }

    fn delete(&mut self) {
        self.line_buffer.delete_cursors(|buf, c| {
            if !c.is_empty() {
                c.to_range()
            } else {
                let pos = c.caret(buf);
                pos..next_grapheme_boundary(buf, c.head()).max(pos)
            }
        });
    }

    fn move_word_left(&mut self, select: bool) {
        self.apply_move(
            word_target(WordKind::Unicode, WordEdge::Start, Direction::Backward),
            select,
        );
    }

    fn move_big_word_left(&mut self, select: bool) {
        self.apply_move(
            word_target(WordKind::LongWord, WordEdge::Start, Direction::Backward),
            select,
        );
    }

    fn move_word_right(&mut self, select: bool) {
        // emacs M-f: end of current word, no skip.
        self.apply_move(
            word_target(WordKind::Unicode, WordEdge::End, Direction::Forward),
            select,
        );
    }

    fn move_word_right_start(&mut self, select: bool) {
        self.apply_move(
            word_target(WordKind::Unicode, WordEdge::Start, Direction::Forward),
            select,
        );
    }

    fn move_big_word_right_start(&mut self, select: bool) {
        self.apply_move(
            word_target(WordKind::LongWord, WordEdge::Start, Direction::Forward),
            select,
        );
    }

    fn move_big_word_right_end(&mut self, select: bool) {
        self.apply_move(
            word_target(WordKind::LongWord, WordEdge::End, Direction::Forward),
            select,
        );
    }

    fn insert_pair(&mut self, open: char, close: char) {
        let edits: Vec<(Range<usize>, String, bool)> = {
            let buf = self.line_buffer.get_buffer();
            self.line_buffer
                .cursors()
                .cursors()
                .iter()
                .map(|c| {
                    if !c.is_empty() {
                        let range = c.to_range();
                        (
                            range.clone(),
                            format!("{open}{}{close}", &buf[range]),
                            false,
                        )
                    } else {
                        let pos = c.caret(buf);
                        (pos..pos, format!("{open}{close}"), true)
                    }
                })
                .collect()
        };
        let close_len = close.len_utf8();
        self.line_buffer
            .edit_cursors_indexed(OverlapPolicy::Reject, |i, _, _| {
                let (range, replacement, _) = &edits[i];
                Edit::replace(range.clone(), replacement.as_str(), PostEditCursor::End)
            });
        // Point cursors land between `open` and `close`; selections land after `close`.
        let mut idx = 0;
        self.line_buffer.map_cursors(|_, c| {
            let was_empty = edits.get(idx).is_some_and(|(_, _, empty)| *empty);
            idx += 1;
            if was_empty {
                Cursor::point(c.head().saturating_sub(close_len))
            } else {
                c
            }
        });
    }

    /// Replace the text from the caret to the end of its line with
    /// `before_caret` followed by `after_caret`, leaving the caret between
    /// them, as one undo step.
    pub(crate) fn replace_to_line_end(&mut self, before_caret: &str, after_caret: &str) {
        let start = self.insertion_point();
        let end = self.line_buffer.find_current_line_end();
        self.line_buffer
            .replace_range(start..end, &format!("{before_caret}{after_caret}"));
        self.line_buffer
            .set_cursor(Cursor::point(start + before_caret.len()));
        self.commit_cursor();
        self.update_undo_state(UndoBehavior::CreateUndoPoint);
    }

    pub(crate) fn is_auto_pair_closer_at_cursor(&self, close: char) -> bool {
        self.line_buffer.selection_anchor().is_none()
            && self.line_buffer.grapheme_right().starts_with(close)
    }

    pub(crate) fn is_empty_auto_pair_at_cursor(&self, open: char, close: char) -> bool {
        self.line_buffer.selection_anchor().is_none()
            && self.line_buffer.grapheme_left().starts_with(open)
            && self.line_buffer.grapheme_right().starts_with(close)
    }

    fn backspace_pair(&mut self, open: char, close: char) {
        if !self.is_empty_auto_pair_at_cursor(open, close) {
            return;
        }

        self.line_buffer.delete_right_grapheme();
        self.line_buffer.delete_left_grapheme();
    }

    fn insert_char(&mut self, c: char) {
        self.line_buffer.delete_selection();
        self.line_buffer.insert_char(c);
    }

    fn insert_str(&mut self, str: &str) {
        self.line_buffer.delete_selection();
        self.line_buffer.insert_str(str);
    }

    fn insert_newline(&mut self) {
        self.line_buffer.delete_selection();
        self.line_buffer.insert_newline();
    }

    /// Collapse first: `set_insertion_point` is `set_head`, so on an anchored
    /// cursor (every helix one) the stale anchor dragged the caret back onto
    /// the old line.
    fn insert_newline_above(&mut self) {
        self.clear_selection();
        self.line_buffer
            .edit_cursors(OverlapPolicy::Coalesce, |buf, c| {
                let index = find_char_left_at(buf, c, '\n', false).unwrap_or(0);
                Edit::insert(index, "\n")
            });
    }

    fn insert_newline_below(&mut self) {
        self.clear_selection();
        self.line_buffer
            .edit_cursors(OverlapPolicy::Coalesce, |buf, c| {
                let index = find_char_right_at(buf, c.head(), '\n', false).unwrap_or(buf.len());
                Edit::insert(index, "\n")
            });
    }

    #[cfg(feature = "system_clipboard")]
    fn paste_from_system(&mut self) {
        insert_clipboard_content_before(&mut self.line_buffer, self.system_clipboard.deref_mut());
    }

    fn paste_cut_buffer_before(&mut self) {
        insert_clipboard_content_before(&mut self.line_buffer, self.cut_buffer.deref_mut());
    }

    fn paste_cut_buffer_after(&mut self) {
        insert_clipboard_content_after(&mut self.line_buffer, self.cut_buffer.deref_mut());
    }

    fn cut_text_object(&mut self, text_object: TextObject) {
        self.cut_ranges(Granularity::CharWise, |buf, c| {
            text_object_range_at(buf, c.head(), text_object)
        });
    }

    fn copy_text_object(&mut self, text_object: TextObject) {
        self.copy_ranges(Granularity::CharWise, |buf, c| {
            text_object_range_at(buf, c.head(), text_object)
        });
    }

    fn add_text_object(&mut self, text_object: TextObjectType) {
        let Some((open, close)) = text_object.to_chars() else {
            return;
        };
        let open_len = open.len_utf8();
        let close_len = close.len_utf8();
        let edits: Vec<(Range<usize>, String, PostEditCursor)> = {
            let buf = self.line_buffer.get_buffer();
            self.line_buffer
                .cursors()
                .cursors()
                .iter()
                .map(|c| {
                    let range = c.to_range();
                    let post = if c.head() >= c.anchor() {
                        PostEditCursor::Select
                    } else {
                        PostEditCursor::SelectBackward
                    };
                    (range.clone(), format!("{open}{}{close}", &buf[range]), post)
                })
                .collect()
        };
        self.line_buffer
            .edit_cursors_indexed(OverlapPolicy::Reject, |i, _, _| {
                let (range, replacement, post) = &edits[i];
                Edit::replace(range.clone(), replacement.as_str(), *post)
            });
        // Shrink each wrapped cursor inward past `open` and `close` so every
        // cursor keeps its original interior span and direction.
        self.place_cursors(|_, c| {
            if c.head() >= c.anchor() {
                Cursor::new(c.anchor() + open_len, c.head().saturating_sub(close_len))
            } else {
                Cursor::new(c.anchor().saturating_sub(close_len), c.head() + open_len)
            }
        });
    }

    fn remove_text_object(&mut self, text_object: TextObjectType) {
        self.rewrite_surrounding_pairs(text_object, None);
    }

    fn replace_text_object(&mut self, old: TextObjectType, new: TextObjectType) {
        self.rewrite_surrounding_pairs(old, Some(new));
    }

    /// Remove (`new == None`) or replace (`new == Some(...)`) the surrounding
    /// pair of type `old` for every cursor that sits inside one.
    fn rewrite_surrounding_pairs(&mut self, old: TextObjectType, new: Option<TextObjectType>) {
        let Some((old_left_len, old_right_len)) =
            old.to_chars().map(|(l, r)| (l.len_utf8(), r.len_utf8()))
        else {
            return;
        };
        let new_chars = match new {
            Some(new_type) => {
                let Some(chars) = new_type.to_chars() else {
                    return;
                };
                Some(chars)
            }
            None => None,
        };

        let (new_buf, applied_pairs): (String, Vec<Range<usize>>) = {
            let buf = self.line_buffer.get_buffer();
            let mut inner_ranges: Vec<Range<usize>> = self
                .line_buffer
                .cursors()
                .cursors()
                .iter()
                .filter_map(|c| {
                    text_object_range_at(
                        buf,
                        c.head(),
                        TextObject {
                            scope: TextObjectScope::Inner,
                            object_type: old,
                            check_next: false,
                        },
                    )
                })
                .collect();
            if inner_ranges.is_empty() {
                return;
            }
            // Sort by outer start (and widest outer end first) and keep
            // disjoint pairs so shared or nested pairs are only rewritten once.
            inner_ranges.sort_by(|a, b| {
                (a.start - old_left_len)
                    .cmp(&(b.start - old_left_len))
                    .then_with(|| b.end.cmp(&a.end))
            });
            let mut disjoint: Vec<Range<usize>> = Vec::with_capacity(inner_ranges.len());
            for inner in inner_ranges {
                let outer_start = inner.start - old_left_len;
                if let Some(prev) = disjoint.last() {
                    let prev_outer_end = prev.end + old_right_len;
                    if outer_start < prev_outer_end {
                        continue;
                    }
                }
                disjoint.push(inner);
            }

            let mut out = String::with_capacity(buf.len());
            let mut last = 0;
            for inner in &disjoint {
                let outer_start = inner.start - old_left_len;
                let outer_end = inner.end + old_right_len;
                out.push_str(&buf[last..outer_start]);
                if let Some((nl, nr)) = new_chars {
                    out.push(nl);
                    out.push_str(&buf[inner.clone()]);
                    out.push(nr);
                } else {
                    out.push_str(&buf[inner.clone()]);
                }
                last = outer_end;
            }
            out.push_str(&buf[last..]);
            (out, disjoint)
        };

        self.line_buffer
            .replace_buffer_and_map_cursors(new_buf, |cursor| {
                let orig_anchor = cursor.anchor();
                let orig_head = cursor.head();
                match new_chars {
                    None => {
                        let mut anchor = orig_anchor;
                        let mut head = orig_head;
                        for inner in &applied_pairs {
                            let outer_start = inner.start - old_left_len;
                            let is_empty = inner.is_empty();
                            if orig_anchor > outer_start || (orig_anchor == outer_start && is_empty)
                            {
                                anchor = anchor.saturating_sub(old_left_len);
                            }
                            if orig_anchor > inner.end {
                                anchor = anchor.saturating_sub(old_right_len);
                            }
                            if orig_head > outer_start || (is_empty && orig_head >= outer_start) {
                                head = head.saturating_sub(old_left_len);
                            }
                            if orig_head > inner.end || (orig_head == inner.end && is_empty) {
                                head = head.saturating_sub(old_right_len);
                            }
                        }
                        Cursor::new(anchor, head)
                    }
                    Some((nl, nr)) => {
                        let left_diff = old_left_len as isize - nl.len_utf8() as isize;
                        let right_diff = old_right_len as isize - nr.len_utf8() as isize;
                        if left_diff == 0 && right_diff == 0 {
                            return cursor;
                        }
                        let mut anchor = orig_anchor;
                        let mut head = orig_head;
                        for inner in &applied_pairs {
                            if orig_anchor >= inner.start {
                                anchor = anchor.saturating_sub_signed(left_diff);
                            }
                            if orig_anchor > inner.end {
                                anchor = anchor.saturating_sub_signed(right_diff);
                            }
                            if orig_head >= inner.start {
                                head = head.saturating_sub_signed(left_diff);
                            }
                            if orig_head > inner.end {
                                head = head.saturating_sub_signed(right_diff);
                            }
                        }
                        Cursor::new(anchor, head)
                    }
                }
            });
        self.commit_cursor();
    }

    fn select_text_object(&mut self, text_object: TextObject) {
        self.place_cursors(
            |buf, c| match text_object_range_at(buf, c.head(), text_object) {
                Some(range) => Cursor::new(range.start, range.end),
                None => c,
            },
        );
    }

    pub(crate) fn copy_from_start(&mut self) {
        let ctx = self.motion_context();
        self.copy_ranges(Granularity::CharWise, |buf, c| {
            let pos = ctx.caret(buf, c);
            (pos > 0).then_some(0..pos)
        });
    }

    pub(crate) fn copy_from_start_linewise(&mut self) {
        let ctx = self.motion_context();
        self.copy_ranges(Granularity::LineWise, |buf, c| {
            let insertion_point = ctx.caret(buf, c);
            let end_offset = buf[insertion_point..]
                .find('\n')
                .map_or(buf.len(), |offset| insertion_point + offset);
            (end_offset > 0).then_some(0..end_offset)
        });
        self.line_buffer.move_to_start();
    }

    pub(crate) fn copy_from_line_start(&mut self) {
        let ctx = self.motion_context();
        self.copy_ranges(Granularity::CharWise, |buf, c| {
            let pos = ctx.caret(buf, c);
            let start = line::start_of_line(buf, c.head());
            (start < pos).then_some(start..pos)
        });
    }

    pub(crate) fn copy_from_line_non_blank_start(&mut self) {
        let ctx = self.motion_context();
        self.copy_ranges(Granularity::CharWise, |buf, c| {
            let pos = ctx.caret(buf, c);
            let other = line::non_blank_start_or_eol(buf, c.head());
            Some(min(pos, other)..max(pos, other))
        });
    }

    pub(crate) fn copy_from_end(&mut self) {
        let ctx = self.motion_context();
        self.copy_ranges(Granularity::CharWise, |buf, c| {
            Some(ctx.caret(buf, c)..buf.len())
        });
    }

    pub(crate) fn copy_from_end_linewise(&mut self) {
        self.line_buffer.move_to_line_start();
        let ctx = self.motion_context();
        self.copy_ranges(Granularity::LineWise, |buf, c| {
            let start = ctx.caret(buf, c);
            (start < buf.len()).then_some(start..buf.len())
        });
    }

    pub(crate) fn copy_to_line_end(&mut self) {
        let ctx = self.motion_context();
        self.copy_ranges(Granularity::CharWise, |buf, c| {
            let pos = ctx.caret(buf, c);
            let eol = line::end_of_line(buf, c.head());
            (pos < eol).then_some(pos..eol)
        });
    }

    pub(crate) fn copy_word_left(&mut self) {
        self.apply_operator(
            word_target(WordKind::Unicode, WordEdge::Start, Direction::Backward),
            OperatorVerb::Copy,
        );
    }

    pub(crate) fn copy_big_word_left(&mut self) {
        self.apply_operator(
            word_target(WordKind::LongWord, WordEdge::Start, Direction::Backward),
            OperatorVerb::Copy,
        );
    }

    pub(crate) fn copy_word_right(&mut self) {
        // emacs forward-word end (no skip) — mirrors `cut_word_right`.
        self.apply_operator(
            word_target(WordKind::Unicode, WordEdge::End, Direction::Forward),
            OperatorVerb::Copy,
        );
    }

    pub(crate) fn copy_big_word_right(&mut self) {
        self.apply_operator(
            word_target(WordKind::LongWord, WordEdge::End, Direction::Forward),
            OperatorVerb::Copy,
        );
    }

    pub(crate) fn copy_word_right_to_next(&mut self) {
        self.apply_operator(
            word_target(WordKind::Unicode, WordEdge::Start, Direction::Forward),
            OperatorVerb::Copy,
        );
    }

    pub(crate) fn copy_big_word_right_to_next(&mut self) {
        self.apply_operator(
            word_target(WordKind::LongWord, WordEdge::Start, Direction::Forward),
            OperatorVerb::Copy,
        );
    }

    pub(crate) fn copy_right_until_char(&mut self, c: char, before_char: bool, current_line: bool) {
        let ctx = self.motion_context();
        self.copy_ranges(Granularity::CharWise, |buf, cursor| {
            let index = find_char_right_at(buf, cursor.head(), c, current_line)?;
            let extra = if before_char { 0 } else { c.len_utf8() };
            let start = ctx.caret(buf, cursor);
            let end = index + extra;
            (start < end).then_some(start..end)
        });
    }

    pub(crate) fn copy_left_until_char(&mut self, c: char, before_char: bool, current_line: bool) {
        let ctx = self.motion_context();
        self.copy_ranges(Granularity::CharWise, |buf, cursor| {
            let index = find_char_left_at(buf, cursor, c, current_line)?;
            let extra = if before_char { c.len_utf8() } else { 0 };
            let start = index + extra;
            let end = ctx.caret(buf, cursor);
            (start < end).then_some(start..end)
        });
    }

    #[cfg(feature = "multicursor")]
    fn copy_cursor_to_line(&mut self, direction: Direction) {
        self.line_buffer
            .flat_map_cursors(PrimaryPolicy::relative(Pick::Last), |buf, c, out| {
                out.push(c);
                if let Some(new_c) = line::copy_cursor_to_line(buf, c, direction) {
                    out.push(new_c);
                }
            });
    }

    #[cfg(feature = "multicursor")]
    fn keep_primary_cursor(&mut self) {
        self.line_buffer.collapse_to_primary();
    }

    #[cfg(feature = "multicursor")]
    fn remove_primary_cursor(&mut self) {
        let idx = self.line_buffer.cursors().primary_index();
        let _ = self.line_buffer.remove_cursor(idx);
    }

    #[cfg(feature = "multicursor")]
    fn rotate_primary_cursor(&mut self, direction: Direction) {
        self.line_buffer.cycle_primary(direction);
    }

    #[cfg(feature = "multicursor")]
    fn split_selection_on_newlines(&mut self) {
        self.line_buffer
            .flat_map_cursors(PrimaryPolicy::relative(Pick::First), |buf, c, out| {
                let dir = c.direction();
                let slice = &buf[c.to_range()];
                if !slice.contains('\n') {
                    out.push(c);
                    return;
                }
                let mut seg_start = 0usize;
                for (nl_pos, _) in slice.match_indices('\n') {
                    let seg_end = if nl_pos > seg_start && slice.as_bytes()[nl_pos - 1] == b'\r' {
                        nl_pos - 1
                    } else {
                        nl_pos
                    };
                    out.push(
                        Cursor::new(c.start() + seg_start, c.start() + seg_end).with_direction(dir),
                    );
                    seg_start = nl_pos + 1;
                }
                if seg_start < slice.len() {
                    out.push(Cursor::new(c.start() + seg_start, c.end()).with_direction(dir));
                }
            });
    }

    #[cfg(feature = "multicursor")]
    fn trim_selection_whitespace(&mut self) {
        self.line_buffer.map_cursors(|buf, c| {
            let slice = &buf[c.start()..c.end()];
            let trimmed_start = slice.trim_start();
            if trimmed_start.is_empty() {
                Cursor::point(c.start())
            } else {
                let leading = slice.len() - trimmed_start.len();
                let trimmed = trimmed_start.trim_end();
                let new_start = c.start() + leading;
                let new_end = new_start + trimmed.len();
                Cursor::new(new_start, new_end).with_direction(c.direction())
            }
        });
    }

    #[cfg(feature = "multicursor")]
    fn rotate_selection_contents(&mut self, direction: Direction) -> EditCommandStatus {
        if self.line_buffer.cursors().len() <= 1 {
            return EditCommandStatus::Inapplicable;
        }
        let (mut contents, directions): (Vec<String>, Vec<_>) = {
            let buf = self.line_buffer.get_buffer();
            self.line_buffer
                .cursors()
                .cursors()
                .iter()
                .map(|&c| (buf[c.start()..c.end()].to_owned(), c.direction()))
                .unzip()
        };
        match direction {
            Direction::Forward => contents.rotate_right(1),
            Direction::Backward => contents.rotate_left(1),
        }
        self.line_buffer
            .edit_cursors_indexed(OverlapPolicy::Reject, |i, _, c| Edit {
                range: c.to_range(),
                replacement: Cow::Borrowed(contents[i].as_str()),
                cursor: PostEditCursor::Select,
            });
        let mut idx = 0;
        self.line_buffer.map_cursors(|_, c| {
            let directed = directions.get(idx).map_or(c, |&dir| c.with_direction(dir));
            idx += 1;
            directed
        });
        EditCommandStatus::Applied
    }

    #[cfg(feature = "multicursor")]
    fn select_matches(&mut self, pattern: &Pattern) {
        let Some(compiled) = CompiledPattern::compile(pattern) else {
            return;
        };
        self.line_buffer
            .flat_map_cursors(PrimaryPolicy::relative(Pick::First), |buf, c, out| {
                let dir = c.direction();
                for range in compiled.find_ranges(&buf[c.to_range()]) {
                    out.push(
                        Cursor::new(c.start() + range.start, c.start() + range.end)
                            .with_direction(dir),
                    );
                }
            });
    }

    #[cfg(feature = "multicursor")]
    fn split_selections(&mut self, pattern: &Pattern) {
        let Some(compiled) = CompiledPattern::compile(pattern) else {
            return;
        };
        self.line_buffer
            .flat_map_cursors(PrimaryPolicy::relative(Pick::First), |buf, c, out| {
                let dir = c.direction();
                let matches = compiled.find_ranges(&buf[c.to_range()]);
                if matches.is_empty() {
                    out.push(c);
                    return;
                }
                let mut seg_start = 0usize;
                for m in matches {
                    out.push(
                        Cursor::new(c.start() + seg_start, c.start() + m.start).with_direction(dir),
                    );
                    seg_start = m.end;
                }
                out.push(Cursor::new(c.start() + seg_start, c.end()).with_direction(dir));
            });
    }

    #[cfg(feature = "multicursor")]
    fn filter_selections(&mut self, pattern: &Pattern, keep: bool) {
        let Some(compiled) = CompiledPattern::compile(pattern) else {
            return;
        };
        self.line_buffer
            .flat_map_cursors(PrimaryPolicy::relative(Pick::First), |buf, c, out| {
                if compiled.is_match(&buf[c.to_range()]) == keep {
                    out.push(c);
                }
            });
    }

    #[cfg(test)]
    fn operate(&mut self, selection: Cursor, verb: OperatorVerb, granularity: Granularity) {
        self.operate_cursors(verb, granularity, |_, _| Some(selection));
    }

    #[cfg(test)]
    fn cut_range(&mut self, range: Range<usize>) {
        self.cut_ranges(Granularity::CharWise, |_, _| Some(range.clone()));
    }

    #[cfg(test)]
    fn bracket_text_object_range(
        &self,
        scope: TextObjectScope,
        brackets_type: TextObjectBracket,
        check_next: bool,
    ) -> Option<Range<usize>> {
        text_object_range_at(
            self.get_buffer(),
            self.line_buffer.cursor().head(),
            TextObject {
                scope,
                object_type: TextObjectType::Brackets(brackets_type),
                check_next,
            },
        )
    }

    #[cfg(test)]
    fn quote_text_object_range(
        &self,
        scope: TextObjectScope,
        quote_type: TextObjectQuote,
        check_next: bool,
    ) -> Option<Range<usize>> {
        text_object_range_at(
            self.get_buffer(),
            self.line_buffer.cursor().head(),
            TextObject {
                scope,
                object_type: TextObjectType::Quotes(quote_type),
                check_next,
            },
        )
    }
}

#[cfg(feature = "multicursor")]
enum CompiledPattern<'a> {
    Literal(&'a str),
    #[cfg(feature = "regex")]
    Regex(regex::Regex),
}

#[cfg(feature = "multicursor")]
impl<'a> CompiledPattern<'a> {
    fn compile(pattern: &'a Pattern) -> Option<Self> {
        match pattern {
            Pattern::Literal(s) => (!s.is_empty()).then_some(Self::Literal(s.as_str())),
            #[cfg(feature = "regex")]
            Pattern::Regex(pat) => {
                if pat.is_empty() {
                    None
                } else {
                    regex::Regex::new(pat).ok().map(Self::Regex)
                }
            }
        }
    }

    fn is_match(&self, haystack: &str) -> bool {
        match self {
            Self::Literal(needle) => haystack.contains(needle),
            #[cfg(feature = "regex")]
            Self::Regex(re) => re.is_match(haystack),
        }
    }

    fn find_ranges(&self, haystack: &str) -> Vec<Range<usize>> {
        match self {
            Self::Literal(needle) => haystack
                .match_indices(needle)
                .map(|(start, m)| start..start + m.len())
                .collect(),
            #[cfg(feature = "regex")]
            Self::Regex(re) => re.find_iter(haystack).map(|m| m.range()).collect(),
        }
    }
}

/// Pure text object lookup at byte offset `pos` in `buf`.
fn text_object_range_at(buf: &str, pos: usize, text_object: TextObject) -> Option<Range<usize>> {
    match text_object.object_type {
        TextObjectType::Word => Some(word_text_object_range_at(buf, pos, text_object.scope)),
        TextObjectType::BigWord => Some(big_word_text_object_range_at(buf, pos, text_object.scope)),
        TextObjectType::Brackets(brackets_type) => {
            const BRACKET_PAIRS: &[(char, char)] =
                &[('(', ')'), ('[', ']'), ('{', '}'), ('<', '>')];
            let pairs = match brackets_type {
                TextObjectBracket::Parenthesis => &BRACKET_PAIRS[0..1],
                TextObjectBracket::SquareBracket => &BRACKET_PAIRS[1..2],
                TextObjectBracket::CurlyBracket => &BRACKET_PAIRS[2..3],
                TextObjectBracket::AngleBracket => &BRACKET_PAIRS[3..4],
                TextObjectBracket::All => BRACKET_PAIRS,
            };
            matching_pair_group_text_object_range_at(
                buf,
                pos,
                text_object.scope,
                pairs,
                text_object.check_next,
            )
        }
        TextObjectType::Quotes(quote_type) => {
            const QUOTE_PAIRS: &[(char, char)] = &[('\'', '\''), ('"', '"'), ('`', '`')];
            let pairs = match quote_type {
                TextObjectQuote::SingleQuote => &QUOTE_PAIRS[0..1],
                TextObjectQuote::DoubleQuote => &QUOTE_PAIRS[1..2],
                TextObjectQuote::Tick => &QUOTE_PAIRS[2..3],
                TextObjectQuote::All => QUOTE_PAIRS,
            };
            matching_pair_group_text_object_range_at(
                buf,
                pos,
                text_object.scope,
                pairs,
                text_object.check_next,
            )
        }
        TextObjectType::Pair { left, right } => matching_pair_group_text_object_range_at(
            buf,
            pos,
            text_object.scope,
            &[(left, right)],
            text_object.check_next,
        ),
    }
}

fn word_text_object_range_at(buf: &str, pos: usize, scope: TextObjectScope) -> Range<usize> {
    current_whitespace_range_at(buf, pos).unwrap_or_else(|| {
        let word_range = word::current_word_range(buf, pos);
        match scope {
            TextObjectScope::Inner => word_range,
            TextObjectScope::Around => expand_range_with_whitespace_at(buf, word_range),
        }
    })
}

fn big_word_text_object_range_at(buf: &str, pos: usize, scope: TextObjectScope) -> Range<usize> {
    current_whitespace_range_at(buf, pos).unwrap_or_else(|| {
        let big_word_range = current_big_word_range_at(buf, pos);
        match scope {
            TextObjectScope::Inner => big_word_range,
            TextObjectScope::Around => expand_range_with_whitespace_at(buf, big_word_range),
        }
    })
}

fn matching_pair_group_text_object_range_at(
    buf: &str,
    pos: usize,
    scope: TextObjectScope,
    matching_pair_group: &[(char, char)],
    check_next: bool,
) -> Option<Range<usize>> {
    range_inside_current_pair_in_group_at(buf, pos, matching_pair_group)
        .or_else(|| {
            if check_next {
                range_inside_next_pair_in_group_at(buf, pos, matching_pair_group)
            } else {
                None
            }
        })
        .map(|pair_range| match scope {
            TextObjectScope::Inner => pair_range,
            TextObjectScope::Around => {
                prev_grapheme_boundary(buf, pair_range.start)
                    ..next_grapheme_boundary(buf, pair_range.end)
            }
        })
}

/// Ensure per-cursor deletion ranges are sorted by `start` before passing them
/// to `LineBuffer::edit_cursors_indexed(OverlapPolicy::Coalesce, ...)`.
///
/// Handles nested text objects where a later cursor resolves to an outer range
/// that encloses an earlier cursor's inner range (or a `None` cursor's head):
/// overlapping ranges are unified to their shared hull so `Coalesce` merges
/// them cleanly into a single deletion.
fn merge_overlapping_delete_ops(ops: &mut [Option<Range<usize>>], cursors: &[Cursor]) {
    let mut active: Vec<Range<usize>> = ops
        .iter()
        .filter_map(|op| op.as_ref().filter(|r| r.start <= r.end).cloned())
        .collect();
    if active.is_empty() {
        return;
    }
    active.sort_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(active.len());
    for r in active {
        if let Some(last) = merged.last_mut() {
            if r.start < last.end || (r.start == last.start && r.end == last.end) {
                last.end = last.end.max(r.end);
                continue;
            }
        }
        merged.push(r);
    }
    for (op, cursor) in ops.iter_mut().zip(cursors.iter()) {
        if let Some(r) = op {
            if let Some(m) = merged.iter().find(|m| r.start >= m.start && r.end <= m.end) {
                *r = m.clone();
            }
        } else if let Some(m) = merged
            .iter()
            .find(|m| cursor.head() >= m.start && cursor.head() < m.end)
        {
            *op = Some(m.clone());
        }
    }
}

/// Write per-cursor clipboard entries if at least one entry is non-empty.
fn write_clipboard_entries(
    clipboard: &mut dyn Clipboard,
    entries: Vec<String>,
    granularity: Granularity,
) {
    if entries.iter().any(|s| !s.is_empty()) {
        clipboard.set_entries(entries, granularity);
    }
}

/// Resolve clipboard entries for `cursor_count` cursors:
/// 1-to-1 when `entries.len() == cursor_count`, otherwise broadcast
/// `entries.join("\n")` to every cursor.
fn resolve_clipboard_entries(
    clipboard: &mut dyn Clipboard,
    cursor_count: usize,
) -> (Vec<String>, Granularity) {
    let (entries, granularity) = clipboard.get_entries();
    if entries.len() == cursor_count {
        (entries, granularity)
    } else {
        let joined = entries.join("\n");
        (vec![joined; cursor_count], granularity)
    }
}

/// Replaces the selection, if any, then inserts the clipboard content before
/// the caret. Linewise content lands above the current line (vi `P`).
fn insert_clipboard_content_before(line_buffer: &mut LineBuffer, clipboard: &mut dyn Clipboard) {
    line_buffer.delete_selection();
    let cursor_count = line_buffer.cursors().len();
    let (entries, granularity) = resolve_clipboard_entries(clipboard, cursor_count);
    match granularity {
        Granularity::CharWise => {
            line_buffer.edit_cursors_indexed(OverlapPolicy::Reject, |i, buf, c| {
                Edit::insert(c.caret(buf), entries[i].as_str())
            });
        }
        Granularity::LineWise => {
            let to_paste: Vec<String> = entries
                .into_iter()
                .map(|mut content| {
                    if !content.ends_with('\n') {
                        content.push('\n');
                    }
                    content
                })
                .collect();
            line_buffer.edit_cursors_indexed(OverlapPolicy::Coalesce, |i, buf, c| {
                Edit::insert(line::start_of_line(buf, c.head()), to_paste[i].as_str())
            });
        }
    }
}

/// Replaces the selection, if any, then inserts the clipboard content after
/// the caret. Linewise content lands below the current line (vi `p`).
fn insert_clipboard_content_after(line_buffer: &mut LineBuffer, clipboard: &mut dyn Clipboard) {
    let cursor_count = line_buffer.cursors().len();
    let (entries, granularity) = resolve_clipboard_entries(clipboard, cursor_count);
    match granularity {
        Granularity::CharWise => {
            // After replacing a selection the cursor already sits at the
            // deletion point, so it must NOT skip a grapheme; only a plain
            // point cursor steps past the grapheme under the cursor before
            // inserting.
            line_buffer.edit_cursors_indexed(OverlapPolicy::Coalesce, |i, buf, c| {
                if !c.is_empty() {
                    Edit::replace(c.to_range(), entries[i].as_str(), PostEditCursor::End)
                } else {
                    let pos = next_grapheme_boundary(buf, c.head());
                    Edit::insert(pos, entries[i].as_str())
                }
            });
        }
        Granularity::LineWise => {
            line_buffer.delete_selection();
            // Re-resolve if deleting overlapping selections merged cursors.
            let cursor_count = line_buffer.cursors().len();
            let entries = if entries.len() == cursor_count {
                entries
            } else {
                vec![entries.join("\n"); cursor_count]
            };
            let specs: Vec<(usize, String)> = {
                let buf = line_buffer.get_buffer();
                line_buffer
                    .cursors()
                    .cursors()
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let mut content = entries[i].clone();
                        if !content.ends_with('\n') {
                            content.push('\n');
                        }
                        let ip = c.caret(buf);
                        match line::start_of_next_line(buf, ip) {
                            // A line exists below: insert at its start so the
                            // pasted lines land between current and next.
                            Some(next) => (next, content),
                            // Last line: no line below, so append after the
                            // current line's terminator. Drop the trailing `\n`
                            // so no blank line is added.
                            None => {
                                let trimmed = content.strip_suffix('\n').unwrap_or(&content);
                                if buf.is_empty() {
                                    (0, trimmed.to_owned())
                                } else {
                                    (buf.len(), format!("\n{trimmed}"))
                                }
                            }
                        }
                    })
                    .collect()
            };
            line_buffer.edit_cursors_indexed(OverlapPolicy::Coalesce, |i, _, _| {
                let (pos, text) = &specs[i];
                Edit::insert(*pos, text.as_str())
            });
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::prompt::PromptViMode;
    use crate::{Direction, FindStop, WordEdge, WordKind};
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    fn editor_with(buffer: &str) -> Editor {
        let mut editor = Editor::default();
        editor.set_buffer(buffer.to_string(), UndoBehavior::CreateUndoPoint);
        editor
    }

    fn vi_editor(buffer: &str, vi_mode: PromptViMode) -> Editor {
        let mut editor = editor_with(buffer);
        editor.set_edit_mode(PromptEditMode::Vi(vi_mode));
        editor
    }

    // The Vi-normal cursor invariant ("cursor never rests past the last
    // grapheme") is enforced by the `RestPolicy` commit boundary in
    // `run_edit_command`, not by a per-command clamp. These cover the
    // behavioural scenarios from nushell/reedline#1069 by driving real
    // `EditCommand`s through that boundary.

    #[test]
    fn vi_normal_clamps_cursor_off_the_end() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        // rests on the last grapheme 'o' (byte 4), not past it (byte 5)
        assert_eq!(editor.insertion_point(), 4);
    }

    #[test]
    fn vi_normal_clamps_to_line_end() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
        assert_eq!(editor.insertion_point(), 4);
    }

    #[test]
    fn vi_insert_does_not_clamp_off_the_end() {
        let mut editor = vi_editor("hello", PromptViMode::Insert);
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        // insert mode's caret may sit past the last grapheme
        assert_eq!(editor.insertion_point(), 5);
    }

    #[test]
    fn vi_normal_empty_buffer_stays_at_zero() {
        let mut editor = vi_editor("", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        assert_eq!(editor.insertion_point(), 0);
    }

    #[test]
    fn vi_normal_within_bounds_is_unchanged() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 2,
            select: false,
        });
        assert_eq!(editor.insertion_point(), 2);
    }

    #[test]
    fn vi_normal_clamps_onto_multibyte_grapheme() {
        let mut editor = vi_editor("café", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        // 'é' is 2 bytes, so the last grapheme starts at byte 3, not 4
        assert_eq!(editor.insertion_point(), "caf".len());
    }

    // ======================================================================
    // FLIP SAFETY NET — gates the cursor-as-truth flip (storage follows Helix)
    //
    // INVARIANT masters (`net_*`): pin `insertion_point()` / `get_selection()`
    // values the storage swap must preserve byte-for-byte. These MUST stay
    // green through the flip — they are the proof the swap was faithful.
    // (#694/#893 and the inclusive-cut cases are already pinned by the tests
    // above; these cover the gaps: Between-mode resting, no-anchor/backward
    // selection, and the bare-block-vs-deliberate-selection distinction.)
    // ======================================================================

    #[rstest]
    #[case(PromptViMode::Insert, "hello", 5)] // Between: caret may rest at len
    #[case(PromptViMode::Normal, "hello", 4)] // OnGrapheme: onto the last grapheme
    #[case(PromptViMode::Insert, "café", 5)] // multibyte, insert rests at len
    #[case(PromptViMode::Normal, "café", 3)] // multibyte, normal on last grapheme
    #[case(PromptViMode::Insert, "", 0)]
    #[case(PromptViMode::Normal, "", 0)]
    fn net_insertion_point_at_end(
        #[case] mode: PromptViMode,
        #[case] buf: &str,
        #[case] expect: usize,
    ) {
        let mut editor = vi_editor(buf, mode);
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        assert_eq!(editor.insertion_point(), expect);
    }

    #[test]
    fn net_insertion_point_emacs_rests_at_len() {
        // Default/Emacs is `Between`: the caret may sit past the last grapheme.
        let mut editor = editor_with("hello");
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        assert_eq!(editor.insertion_point(), 5);
    }

    #[test]
    fn net_get_selection_none_without_anchor() {
        // A bare cursor (no anchor planted) is not a selection.
        let editor = vi_editor("hello", PromptViMode::Normal);
        assert_eq!(editor.get_selection(), None);
    }

    #[test]
    fn net_get_selection_backward_is_ordered() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.move_to_position(3, false);
        editor.run_edit_command(&EditCommand::MoveLeft { select: true });
        editor.run_edit_command(&EditCommand::MoveLeft { select: true });
        // head left of anchor; get_selection returns an ordered (start, end).
        assert_eq!(editor.get_selection(), Some((1, 4)));
    }

    // --- selection_head_cell: the cell a cursor style may claim -------------

    #[test]
    fn head_cell_is_the_last_grapheme_of_a_forward_selection() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.move_to_position(1, false);
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        assert_eq!(editor.get_selection(), Some((1, 3)), "setup");
        assert_eq!(editor.selection_head_cell(), Some((2, 3)));
    }

    #[test]
    fn head_cell_is_the_first_grapheme_of_a_backward_selection() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.move_to_position(2, false);
        editor.run_edit_command(&EditCommand::MoveLeft { select: true });
        assert_eq!(editor.get_selection(), Some((1, 3)), "setup");
        assert_eq!(editor.selection_head_cell(), Some((1, 2)));
    }

    #[test]
    fn head_cell_is_grapheme_wide() {
        let mut editor = vi_editor("a\u{1f44d}b", PromptViMode::Normal);
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        assert_eq!(editor.get_selection(), Some((0, 5)), "setup");
        assert_eq!(editor.selection_head_cell(), Some((1, 5)));
    }

    #[test]
    fn no_head_cell_without_a_selection() {
        let editor = vi_editor("hello", PromptViMode::Normal);
        assert_eq!(editor.selection_head_cell(), None);
    }

    #[test]
    fn no_head_cell_under_a_bar_caret() {
        // Vi insert rests *between* graphemes: a backward selection has the
        // caret boundary touching the range, but no cell belongs to the
        // cursor, so the whole range keeps the selection style.
        let mut editor = vi_editor("hello", PromptViMode::Insert);
        editor.move_to_position(2, false);
        editor.run_edit_command(&EditCommand::MoveLeft { select: true });
        assert!(editor.get_selection().is_some(), "setup");
        assert_eq!(editor.selection_head_cell(), None);
    }

    // BEHAVIOR(E): we follow helix — a bare cursor and a 1-grapheme selection
    // render the SAME (the 1-wide block IS the cursor), so we deliberately do
    // NOT distinguish them. The editor-level invariant kept here is only that a
    // deliberate selection reports a range. "A bare cursor is not highlighted"
    // is a *painter* invariant (helix rule: highlight = range minus the 1-wide
    // cursor cell), pinned when we touch the render side of the flip.
    //
    // NOTE: the exact range value is BEHAVIOR the flip may shift — the inclusive
    // `+1` goes away with `selection_inclusive`. The stable selection invariants
    // are the cut-result tests above (buffer + cut content), not raw ranges.
    #[test]
    fn net_deliberate_selection_reports_a_range() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.move_to_position(1, false);
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        assert_eq!(editor.get_selection(), Some((1, 3)));
    }

    // Esc-from-insert is lowered (in the Vi machine) to a backward grapheme
    // step, and the engine relays the new rest policy via `sync_edit_mode`
    // *before* that step runs. These replicate that seam sequence — insert
    // caret, `sync_edit_mode` (no commit), then the step — to pin the timing:
    // the step must read `OnGrapheme`, must not double-step a caret sitting at
    // the line end, and must not cross the line under the cell-caret policy.

    /// Helper: caret in insert at `at`, then the Esc seam (policy relayed
    /// without committing) followed by the backward grapheme step.
    ///
    /// Pins the line-clamped path (`cross_line_cursor = false`): these tests
    /// observe the seam timing through the at-line-edge behavior, which is only
    /// stable when the cell caret can't cross the newline. Cross-line wrapping
    /// (now the default) is covered by its own tests.
    fn esc_back_from_insert(buffer: &str, at: usize) -> Editor {
        let mut editor = vi_editor(buffer, PromptViMode::Insert);
        editor.set_cross_line_cursor(false);
        editor.line_buffer.set_insertion_point(at);
        editor.sync_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.run_edit_command(&EditCommand::Move(MotionTarget::Grapheme(
            Direction::Backward,
        )));
        editor
    }

    #[test]
    fn esc_back_steps_one_within_line() {
        // caret on the last 'c' (as after `i`): steps back onto the first 'c'
        let editor = esc_back_from_insert("aa bb cc", 7);
        assert_eq!(editor.insertion_point(), 6);
    }

    #[test]
    fn esc_back_at_line_end_does_not_double_step() {
        // caret appended past the end (as after `A`): the relay must NOT commit
        // and pull it back, or the step would land on 6 instead of the last 'c'
        let editor = esc_back_from_insert("aa bb cc", 8);
        assert_eq!(editor.insertion_point(), 7);
    }

    #[test]
    fn esc_back_at_line_start_stays_in_line() {
        // caret at column 0 of the second line: the cell-caret can't cross the
        // newline, so it stays put rather than jumping onto the line above
        let editor = esc_back_from_insert("ab\ncd", 3);
        assert_eq!(editor.insertion_point(), 3);
    }

    #[test]
    fn esc_back_on_trailing_empty_line_stays() {
        // the `cc`/`S`-then-Esc shape: caret on a blank last line stays there
        let editor = esc_back_from_insert("a\n\n", 3);
        assert_eq!(editor.insertion_point(), 3);
    }

    // The commit boundary also fires on the two state changes that bypass
    // `run_edit_command`: buffer replacement (history navigation) and edit-mode
    // transitions (e.g. Esc into Vi normal). Both were clamped by #1069 too.

    #[test]
    fn vi_normal_set_buffer_clamps_cursor() {
        // history navigation replaces the buffer (cursor lands at the end)
        let mut editor = vi_editor("", PromptViMode::Normal);
        editor.set_buffer("hello".to_string(), UndoBehavior::CreateUndoPoint);
        assert_eq!(editor.insertion_point(), 4);
    }

    #[test]
    fn vi_normal_set_buffer_clamps_multibyte() {
        let mut editor = vi_editor("", PromptViMode::Normal);
        editor.set_buffer("café".to_string(), UndoBehavior::CreateUndoPoint);
        assert_eq!(editor.insertion_point(), "caf".len());
    }

    #[test]
    fn entering_vi_normal_clamps_cursor() {
        // simulates Esc: the cursor sits past the end in insert mode, then the
        // mode flips to normal and the commit-on-mode-change pulls it back
        let mut editor = vi_editor("hello", PromptViMode::Insert);
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        assert_eq!(editor.insertion_point(), 5);
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        assert_eq!(editor.insertion_point(), 4);
    }

    #[test]
    fn entering_vi_insert_does_not_move_cursor() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 4,
            select: false,
        });
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Insert));
        assert_eq!(editor.insertion_point(), 4);
    }

    // Selections built by selecting motions still cut the right bytes after the
    // commit boundary runs on every move — including across a multibyte grapheme.

    #[test]
    fn vi_normal_selection_cut_is_inclusive() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 0,
            select: false,
        });
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        // head on 'l' (byte 2); Vi-normal selection is inclusive → covers [0,3)
        assert_eq!(editor.get_selection(), Some((0, 3)));
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "lo");
        assert_eq!(editor.cut_buffer.get().0, "hel");
    }

    #[test]
    fn vi_normal_selection_cut_spans_multibyte_grapheme() {
        let mut editor = vi_editor("caféx", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 0,
            select: false,
        });
        for _ in 0..3 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        // head on 'é' (byte 3); inclusive end extends over both bytes of é → 5
        assert_eq!(editor.get_selection(), Some((0, 5)));
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "x");
        assert_eq!(editor.cut_buffer.get().0, "café");
    }

    // Regression for #893: a single selecting move must extend the selection by
    // exactly one grapheme, not two. The default (exclusive) policy means the
    // selection end is the head — the cursor-as-range model has no place for the
    // off-by-one that produced the two-char grab.
    #[test]
    fn shift_select_grabs_one_grapheme_per_step() {
        let mut editor = editor_with("hello");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        assert_eq!(editor.get_selection(), Some((0, 1)));
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        assert_eq!(editor.get_selection(), Some((0, 2)));
    }

    #[test]
    fn shift_select_one_grapheme_over_multibyte() {
        let mut editor = editor_with("café"); // 'é' is 2 bytes at [3,5)
        editor.move_to_position(3, false);
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        assert_eq!(editor.get_selection(), Some((3, 5))); // one grapheme, not two
    }

    #[test]
    fn select_all_captures_inclusivity_at_plant_time() {
        // `select_all` plants its anchor outside the motion path; it must still
        // capture inclusivity, so a later mode switch (vi normal → insert here)
        // can't shrink the selection by the final grapheme.
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::SelectAll);
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Insert));
        assert_eq!(editor.get_selection(), Some((0, 5)));
    }

    // --- granularity gate -------------------------------------------------
    //
    // dd/dgg/dG/yy (and the cgg/cG blank-line variant) currently lower to
    // dedicated linewise commands. The granularity axis will re-lower them
    // through the operator verbs; these golden masters pin the exact buffer,
    // cursor, cut content, and — crucially — the `Granularity::LineWise` register
    // tag (what makes paste linewise) so the re-lowering stays behavior-preserving.
    // Buffer "aaa\nbbb\nccc": a@0..3, \n@3, b@4..7, \n@7, c@8..11; cursor in "bbb".

    fn linewise_editor() -> Editor {
        let mut editor = editor_with("aaa\nbbb\nccc");
        editor.move_to_position(5, false);
        editor
    }

    #[test]
    fn cut_current_line_is_linewise() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::CutCurrentLine);
        assert_eq!(editor.get_buffer(), "aaa\nccc");
        assert_eq!(editor.insertion_point(), 4);
        let (content, mode) = editor.cut_buffer.get();
        assert_eq!(content, "bbb\n");
        assert!(matches!(mode, Granularity::LineWise));
    }

    // --- explicit-granularity target (Phase 2 step 3 makes these pass) ----
    //
    // The new vocab: `dd` = `Cut(LineEdge, LineWise)`, `dgg` = `Cut(BufferEdge(Bwd),
    // LineWise)`, `dG` = `Cut(BufferEdge(Fwd), LineWise)`. `operate` must snap a
    // LineWise span out to whole lines (incl. the `dG` leading-\n fixup) and tag
    // the register `LineWise`. These mirror the dedicated-command golden masters
    // above. (`operate` ignores granularity until step 3, so they start red.)

    #[test]
    fn cut_lineedge_linewise_matches_current_line() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::LineEdge(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\nccc");
        assert_eq!(editor.insertion_point(), 4);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bbb\n");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn cut_bufferedge_back_linewise_cuts_through_current_line() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::BufferEdge(Direction::Backward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "ccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\nbbb\n");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn cut_bufferedge_fwd_linewise_eats_leading_newline() {
        // the `dG` fixup: reaching buffer end consumes the *preceding* \n so no
        // stray blank line is left.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::BufferEdge(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa");
        assert_eq!(editor.insertion_point(), 3);
        let (content, gran) = editor.cut_buffer.get();
        // The buffer-end fixup eats the *preceding* `\n` from the deletion only;
        // the register keeps content (no leading `\n`) so paste stays blank-safe.
        assert_eq!(content, "bbb\nccc");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn copy_lineedge_linewise_tags_register_nondestructively() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Copy {
            target: MotionTarget::LineEdge(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\nbbb\nccc"); // unchanged
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bbb\n");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn cut_lineedge_charwise_stays_charwise() {
        // CharWise must NOT snap: `d$` from mid-line cuts to the line end only.
        let mut editor = linewise_editor(); // cursor 5, inside "bbb"
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::LineEdge(Direction::Forward),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\nb\nccc"); // removed "bb"
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bb");
        assert_eq!(gran, Granularity::CharWise);
    }

    #[test]
    fn cut_line_down_linewise_deletes_current_and_next() {
        // `dj` from "bbb" deletes bbb + ccc, linewise.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Line(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa");
        let (content, gran) = editor.cut_buffer.get();
        // Register keeps the line content only — no leading `\n` — so a linewise
        // paste does not gain a spurious blank line.
        assert_eq!(content, "bbb\nccc");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn cut_line_up_linewise_deletes_current_and_prev() {
        // `dk` from "bbb" deletes aaa + bbb, linewise.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Line(Direction::Backward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "ccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\nbbb\n");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn cut_line_down_on_last_line_cuts_only_that_line() {
        // `dj` on the last line: the motion stays put (no line below), so the
        // linewise snap consumes just the current line — including its
        // *leading* `\n` (the buffer-end fixup), leaving no stray blank line.
        let mut editor = editor_with("aaa\nbbb\nccc");
        editor.move_to_position(9, false); // inside "ccc"
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Line(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\nbbb");
        let (content, gran) = editor.cut_buffer.get();
        // Register keeps content only; the leading `\n` is eaten from the
        // deletion alone, keeping a later linewise paste blank-safe.
        assert_eq!(content, "ccc");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn dd_on_last_line_then_paste_leaves_no_blank_line() {
        // Regression: a linewise cut of the last line stored the deletion span
        // (with its eaten leading `\n`) in the register, so a later linewise
        // paste re-introduced that newline as a spurious blank line.
        let mut editor = vi_editor("ab\ncd", PromptViMode::Normal);
        editor.line_buffer.set_insertion_point(3); // on "cd"
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::LineEdge(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "ab");
        assert_eq!(editor.cut_buffer.get().0, "cd"); // content only
        editor.run_edit_command(&EditCommand::PasteCutBufferBefore);
        assert_eq!(editor.get_buffer(), "cd\nab"); // no leading blank line
    }

    #[test]
    fn word_operator_never_splits_a_combining_grapheme() {
        // Regression: NFD "aé" = 'a' + 'e' + U+0301 (combining acute). The
        // combining mark classifies differently, so the word-start boundary lands
        // mid-grapheme; `dw` must floor to a grapheme boundary rather than cut
        // mid-cluster and strand the combining mark at the buffer start.
        let mut editor = vi_editor("ae\u{0301}", PromptViMode::Normal);
        editor.line_buffer.set_insertion_point(0);
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Word {
                kind: WordKind::Word,
                edge: WordEdge::Start,
                direction: Direction::Forward,
            },
            granularity: Granularity::CharWise,
        });
        let buf = editor.get_buffer();
        assert!(
            !buf.starts_with('\u{0301}'),
            "word operator orphaned a combining mark: {buf:?}"
        );
    }

    #[test]
    fn paste_after_over_selection_does_not_skip_a_grapheme() {
        // Regression: paste-after replaced the selection then `move_right`,
        // skipping the first remaining grapheme, so the register landed one
        // grapheme too late ("hello" + select "hel" + register "xyz" → "lxyzo").
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.cut_buffer.set("xyz", Granularity::CharWise);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 0,
            select: false,
        });
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        assert_eq!(editor.get_selection(), Some((0, 3))); // "hel"
        editor.run_edit_command(&EditCommand::PasteCutBufferAfter);
        assert_eq!(editor.get_buffer(), "xyzlo");
    }

    #[test]
    fn paste_before_over_selection_replaces_it() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.cut_buffer.set("xyz", Granularity::CharWise);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 0,
            select: false,
        });
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        assert_eq!(editor.get_selection(), Some((0, 3))); // "hel"
        editor.run_edit_command(&EditCommand::PasteCutBufferBefore);
        assert_eq!(editor.get_buffer(), "xyzlo");
        assert_eq!(editor.get_selection(), None);
    }

    #[test]
    fn paste_after_linewise_on_last_line_lands_below() {
        // Regression: `p` on the last line fell back to the line start (no line
        // below), pasting *above* like `P`.
        let mut editor = editor_with("ab");
        editor.cut_buffer.set("cd", Granularity::LineWise);
        editor.line_buffer.set_insertion_point(0);
        editor.run_edit_command(&EditCommand::PasteCutBufferAfter);
        assert_eq!(editor.get_buffer(), "ab\ncd"); // below, not "cd\nab"
    }

    #[test]
    fn paste_after_linewise_into_empty_buffer_has_no_blank_line() {
        // Regression (introduced by the last-line paste fix): `dd` on the only
        // line empties the buffer, and `p` must not prepend a blank line.
        let mut editor = editor_with("");
        editor.cut_buffer.set("ab", Granularity::LineWise);
        editor.run_edit_command(&EditCommand::PasteCutBufferAfter);
        assert_eq!(editor.get_buffer(), "ab");
    }

    #[test]
    fn paste_after_linewise_middle_line_lands_below() {
        let mut editor = editor_with("a\nb");
        editor.cut_buffer.set("X", Granularity::LineWise);
        editor.line_buffer.set_insertion_point(0); // on line "a"
        editor.run_edit_command(&EditCommand::PasteCutBufferAfter);
        assert_eq!(editor.get_buffer(), "a\nX\nb");
    }

    #[test]
    fn paste_before_linewise_on_first_line_lands_above() {
        let mut editor = editor_with("a\nb\nc");
        editor.cut_buffer.set("x\n", Granularity::LineWise);
        editor.line_buffer.set_insertion_point(0); // on line "a"
        editor.run_edit_command(&EditCommand::PasteCutBufferBefore);
        assert_eq!(editor.get_buffer(), "x\na\nb\nc");
    }

    #[test]
    fn paste_before_linewise_middle_line_lands_above() {
        let mut editor = editor_with("a\nb\nc");
        editor.cut_buffer.set("x\n", Granularity::LineWise);
        editor.line_buffer.set_insertion_point(2); // on line "b"
        editor.run_edit_command(&EditCommand::PasteCutBufferBefore);
        assert_eq!(editor.get_buffer(), "a\nx\nb\nc");
    }

    #[test]
    fn visual_replace_char_replaces_whole_selection() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 0,
            select: false,
        });
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        assert_eq!(editor.get_selection(), Some((0, 3))); // "hel"
        editor.run_edit_command(&EditCommand::ReplaceChar('x'));
        assert_eq!(editor.get_buffer(), "xxxlo");
    }

    #[test]
    fn cut_line_up_on_first_line_cuts_only_that_line() {
        // `dk` on the first line: no line above, so only the current line goes.
        let mut editor = editor_with("aaa\nbbb\nccc");
        editor.move_to_position(1, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Line(Direction::Backward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "bbb\nccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\n");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn cut_line_down_on_single_line_buffer_empties_it() {
        let mut editor = editor_with("aaa");
        editor.move_to_position(1, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Line(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "");
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "aaa");
        assert_eq!(gran, Granularity::LineWise);
    }

    // --- the Change verb (vi linewise change: `cc`/`cj`/`cgg`/`cG`) ---------
    //
    // Change is Cut with the LineWise snap keeping the line terminators: the
    // spanned lines' *content* is consumed and one blank line remains for the
    // re-entered insert mode. The register is tagged LineWise like vim's.

    #[test]
    fn change_lineedge_linewise_blanks_current_line() {
        // `cc` from "bbb": content gone, blank line kept, cursor at its start.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Change {
            target: MotionTarget::LineEdge(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\n\nccc");
        assert_eq!(editor.insertion_point(), 4);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bbb");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn change_line_down_blanks_current_and_next() {
        // `cj` from "bbb": bbb + ccc collapse into one blank line.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Change {
            target: MotionTarget::Line(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\n");
        assert_eq!(editor.insertion_point(), 4);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bbb\nccc");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn change_line_up_blanks_current_and_prev() {
        // `ck` from "bbb": aaa + bbb collapse into one blank line.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Change {
            target: MotionTarget::Line(Direction::Backward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "\nccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\nbbb");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn change_bufferedge_back_matches_legacy_leave_blank_command() {
        // `cgg` — must reproduce `CutFromStartLinewise { leave_blank_line: true }`
        // (the golden master above) exactly.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Change {
            target: MotionTarget::BufferEdge(Direction::Backward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "\nccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\nbbb");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn change_bufferedge_fwd_matches_legacy_leave_blank_command() {
        // `cG` — must reproduce `CutToEndLinewise { leave_blank_line: true }`:
        // no buffer-end fixup; the preceding `\n` stays so a blank line remains.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Change {
            target: MotionTarget::BufferEdge(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\n");
        assert_eq!(editor.insertion_point(), 4);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bbb\nccc");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn change_charwise_behaves_like_cut() {
        // For CharWise spans Change and Cut are the same operator.
        let mut editor = linewise_editor(); // cursor 5, inside "bbb"
        editor.run_edit_command(&EditCommand::Change {
            target: MotionTarget::LineEdge(Direction::Forward),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\nb\nccc"); // removed "bb"
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bb");
        assert_eq!(gran, Granularity::CharWise);
    }

    #[test]
    fn cut_from_start_linewise_cuts_through_current_line() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::CutFromStartLinewise {
            leave_blank_line: false,
        });
        assert_eq!(editor.get_buffer(), "ccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, mode) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\nbbb\n");
        assert!(matches!(mode, Granularity::LineWise));
    }

    #[test]
    fn cut_from_start_linewise_leave_blank_keeps_empty_line() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::CutFromStartLinewise {
            leave_blank_line: true,
        });
        assert_eq!(editor.get_buffer(), "\nccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, mode) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\nbbb");
        assert!(matches!(mode, Granularity::LineWise));
    }

    #[test]
    fn cut_to_end_linewise_cuts_from_current_line() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::CutToEndLinewise {
            leave_blank_line: false,
        });
        assert_eq!(editor.get_buffer(), "aaa");
        assert_eq!(editor.insertion_point(), 3);
        let (content, mode) = editor.cut_buffer.get();
        // Register holds content only (no leading `\n`); the deletion alone eats
        // the preceding terminator, so a later linewise paste stays blank-safe.
        assert_eq!(content, "bbb\nccc");
        assert!(matches!(mode, Granularity::LineWise));
    }

    #[test]
    fn copy_current_line_is_linewise_and_nondestructive() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::CopyCurrentLine);
        assert_eq!(editor.get_buffer(), "aaa\nbbb\nccc"); // unchanged
        let (content, mode) = editor.cut_buffer.get();
        assert_eq!(content, "bbb\n");
        assert!(matches!(mode, Granularity::LineWise));
    }

    #[rstest]
    #[case("abc def ghi", 11, "abc def ")]
    #[case("abc def-ghi", 11, "abc def-")]
    #[case("abc def.ghi", 11, "abc ")]
    fn test_cut_word_left(#[case] input: &str, #[case] position: usize, #[case] expected: &str) {
        let mut editor = editor_with(input);
        editor.line_buffer.set_insertion_point(position);

        editor.cut_word_left();

        assert_eq!(editor.get_buffer(), expected);
    }

    #[rstest]
    #[case("abc def ghi", 11, "abc def ")]
    #[case("abc def-ghi", 11, "abc ")]
    #[case("abc def.ghi", 11, "abc ")]
    #[case("abc def gh ", 11, "abc def ")]
    fn test_cut_big_word_left(
        #[case] input: &str,
        #[case] position: usize,
        #[case] expected: &str,
    ) {
        let mut editor = editor_with(input);
        editor.line_buffer.set_insertion_point(position);

        editor.cut_big_word_left();

        assert_eq!(editor.get_buffer(), expected);
    }

    #[rstest]
    #[case("hello world", 0, 'l', 1, false, "lo world")]
    #[case("hello world", 0, 'l', 1, true, "llo world")]
    #[ignore = "Deleting two consecutive chars is not implemented correctly and needs the multiplier explicitly."]
    #[case("hello world", 0, 'l', 2, false, "o world")]
    #[case("hello world", 0, 'h', 1, false, "hello world")]
    #[case("hello world", 0, 'l', 3, true, "ld")]
    #[case("hello world", 4, 'o', 1, true, "hellorld")]
    #[case("hello world", 4, 'w', 1, false, "hellorld")]
    #[case("hello world", 4, 'o', 1, false, "hellrld")]
    fn test_cut_right_until_char(
        #[case] input: &str,
        #[case] position: usize,
        #[case] search_char: char,
        #[case] repeat: usize,
        #[case] before_char: bool,
        #[case] expected: &str,
    ) {
        let mut editor = editor_with(input);
        editor.line_buffer.set_insertion_point(position);
        for _ in 0..repeat {
            editor.cut_right_until_char(search_char, before_char, true);
        }
        assert_eq!(editor.get_buffer(), expected);
    }

    #[rstest]
    #[case("abc", 1, 'X', "aXc")]
    #[case("abc", 1, '🔄', "a🔄c")]
    #[case("a🔄c", 1, 'X', "aXc")]
    #[case("a🔄c", 1, '🔀', "a🔀c")]
    fn test_replace_char(
        #[case] input: &str,
        #[case] position: usize,
        #[case] replacement: char,
        #[case] expected: &str,
    ) {
        let mut editor = editor_with(input);
        editor.line_buffer.set_insertion_point(position);

        editor.replace_char(replacement);

        assert_eq!(editor.get_buffer(), expected);
    }

    #[test]
    fn visual_replace_char_replaces_only_the_caret_grapheme() {
        // Regression: under a Block/visual cursor head sits one grapheme past
        // the caret. `replace_char` paired the caret-based insertion point with
        // a head-based delete, clearing two graphemes ("hello" -> "lxlo").
        // Collapsing to the caret first keeps it a single-grapheme replace.
        let mut editor = vi_editor("hello", PromptViMode::Visual);
        editor.run_edit_command(&EditCommand::MoveToStart { select: false });
        editor.update_selection_anchor(true); // Block covers 'h': caret 0, head 1
        editor.replace_char('x');
        assert_eq!(editor.get_buffer(), "xello");
    }

    #[test]
    fn visual_move_line_does_not_panic_across_line_boundary() {
        // Regression: `move_line_*` measured the grapheme column from the caret
        // while `current_line_range` used the head; a selection straddling a
        // line boundary made `range.start > caret` and panicked on the slice.
        let mut editor = vi_editor("a\nbc", PromptViMode::Visual);
        editor.run_edit_command(&EditCommand::MoveToStart { select: false });
        editor.update_selection_anchor(true);
        // Drive vertical moves with the selection active — must not panic.
        editor.run_edit_command(&EditCommand::MoveLineDown { select: true });
        editor.run_edit_command(&EditCommand::MoveLineDown { select: true });
        editor.run_edit_command(&EditCommand::MoveLineUp { select: true });
    }

    #[test]
    fn linewise_cut_last_line_eats_whole_crlf_terminator() {
        // Regression (#10): cutting the last line must consume the whole
        // *preceding* terminator. On a CRLF buffer — reachable via a recalled
        // Windows history entry or `EditCommand::InsertString` — stepping back a
        // single byte left an orphan `\r` ("ab\r\ncd" + linewise cut → "ab\r").
        let mut editor = editor_with("ab\r\ncd");
        editor.operate(
            Cursor::point(5), // on 'd', the last line
            OperatorVerb::Cut,
            Granularity::LineWise,
        );
        assert_eq!(editor.get_buffer(), "ab");

        // The lone-LF case is unchanged.
        let mut editor = editor_with("ab\ncd");
        editor.operate(Cursor::point(4), OperatorVerb::Cut, Granularity::LineWise);
        assert_eq!(editor.get_buffer(), "ab");
    }

    #[test]
    fn cut_to_end_linewise_eats_whole_crlf_terminator() {
        // Sibling of #10 on the CutToEndLinewise path (a public EditCommand):
        // stepping back to the `\n` would orphan the `\r` of a CRLF terminator.
        let mut editor = editor_with("x\r\ncd");
        editor.line_buffer.set_insertion_point(3); // on 'c', the second line
        editor.cut_from_end_linewise(false);
        assert_eq!(editor.get_buffer(), "x");
        assert!(!editor.get_buffer().contains('\r'));
    }

    fn selected_text(editor: &Editor) -> String {
        let c = editor.line_buffer().cursor();
        editor.get_buffer()[c.start()..c.end()].to_string()
    }

    /// #766: a word-end move follows the caret, landing behind the word under
    /// a bar and on its last grapheme under a block.
    #[rstest]
    #[case::insert_word(PromptViMode::Insert, false, 12)]
    #[case::insert_big_word(PromptViMode::Insert, true, 16)]
    #[case::normal_word(PromptViMode::Normal, false, 11)]
    #[case::normal_big_word(PromptViMode::Normal, true, 15)]
    fn word_right_end_follows_the_caret(
        #[case] mode: PromptViMode,
        #[case] big: bool,
        #[case] expected: usize,
    ) {
        #[allow(deprecated)] // `MoveWordRightEnd` keeps working until it is removed
        let command = if big {
            EditCommand::MoveBigWordRightEnd { select: false }
        } else {
            EditCommand::MoveWordRightEnd { select: false }
        };
        let mut editor = vi_editor("this is some/cmd", mode);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 8, // on 's' of "some"
            select: false,
        });
        editor.run_edit_command(&command);
        assert_eq!(editor.insertion_point(), expected);
    }

    #[test]
    #[allow(deprecated)]
    fn visual_move_word_right_end_select_covers_last_grapheme() {
        // #9: a selecting word-end motion must cover the word's last grapheme
        // (inclusive block geometry), not stop one grapheme short.
        let mut editor = vi_editor("foo bar", PromptViMode::Visual);
        editor.run_edit_command(&EditCommand::MoveToStart { select: false });
        editor.run_edit_command(&EditCommand::MoveWordRightEnd { select: true });
        assert_eq!(selected_text(&editor), "foo");
    }

    #[test]
    fn visual_move_to_line_start_after_end_keeps_anchor_grapheme() {
        // #12: extend from 'd' to the line end, then back to the line start. The
        // grapheme the selection started on ('d') must stay covered on reversal
        // (vim keeps "abc d"), which needs the put_cursor anchor-flip.
        let mut editor = vi_editor("abc def", PromptViMode::Visual);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 4, // on 'd'
            select: false,
        });
        editor.run_edit_command(&EditCommand::MoveToLineEnd { select: true });
        editor.run_edit_command(&EditCommand::MoveToLineStart { select: true });
        assert_eq!(selected_text(&editor), "abc d");
    }

    #[test]
    fn visual_line_jk_keeps_anchor_grapheme_covered() {
        // #13: vertical visual motion must keep the grapheme the selection
        // started on covered, even across a direction reversal. "x\ny\nz",
        // select 'y' (byte 2), then j/k/k. The old raw `set_head` path dropped
        // the anchor; routing through put_cursor keeps it.
        let mut editor = vi_editor("x\ny\nz", PromptViMode::Visual);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 2, // 'y'
            select: false,
        });
        editor.update_selection_anchor(true);
        editor.run_edit_command(&EditCommand::MoveLineDown { select: true });
        editor.run_edit_command(&EditCommand::MoveLineUp { select: true });
        editor.run_edit_command(&EditCommand::MoveLineUp { select: true });

        let c = editor.line_buffer().cursor();
        assert!(
            c.start() <= 2 && 2 < c.end(),
            "byte 2 ('y', the anchor) must stay covered; selection was {:?}",
            c.start()..c.end()
        );
    }

    #[test]
    fn visual_line_jk_preserves_caret_column() {
        // Starting visual at a word end (caret one grapheme before the trailing
        // space), j then k must return the caret to its column — the column is
        // the caret's, not the head's, which under a Block cursor sits one
        // grapheme further on (onto the space) and drifts the selection by a
        // grapheme on every vertical move. "ab cd\nef gh": 'b' is byte 1.
        let mut editor = vi_editor("ab cd\nef gh", PromptViMode::Visual);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 1, // 'b', the end of "ab"
            select: false,
        });
        editor.update_selection_anchor(true);
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveLineDown { select: true });
            editor.run_edit_command(&EditCommand::MoveLineUp { select: true });
            assert_eq!(
                editor.insertion_point(),
                1,
                "caret drifted off 'b' after a j/k round-trip"
            );
        }
    }

    #[test]
    fn select_until_char_in_bar_mode_opens_selection() {
        // Regression: `MoveRightUntil { select: true }` from a point in a
        // bar-caret mode (emacs / vi-insert) must open a selection. The old
        // `update_selection_anchor` + raw `set_head` path anchored on a point
        // (empty cursor) and the move then collapsed it, dropping the anchor.
        let mut editor = editor_with("This is a test!"); // default = Between (bar)
        editor.line_buffer.set_insertion_point(0);
        editor.run_edit_command(&EditCommand::MoveRightUntil {
            c: 's',
            select: true,
        });
        // 's' is byte 3; a bar selection is exclusive, covering bytes [0, 3).
        assert_eq!(editor.get_selection(), Some((0, 3)));

        // The backward form likewise opens a selection.
        let mut editor = editor_with("This is a test!");
        editor
            .line_buffer
            .set_insertion_point(editor.line_buffer.len());
        editor.run_edit_command(&EditCommand::MoveLeftUntil {
            c: 'T',
            select: true,
        });
        assert!(editor.get_selection().is_some());
    }

    fn str_to_edit_commands(s: &str) -> Vec<EditCommand> {
        s.chars().map(EditCommand::InsertChar).collect()
    }

    #[test]
    fn test_undo_insert_works_on_work_boundaries() {
        let mut editor = editor_with("This is  a");
        for cmd in str_to_edit_commands(" test") {
            editor.run_edit_command(&cmd);
        }
        assert_eq!(editor.get_buffer(), "This is  a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is  a");
        editor.run_edit_command(&EditCommand::Redo);
        assert_eq!(editor.get_buffer(), "This is  a test");
    }

    #[test]
    fn test_undo_backspace_works_on_word_boundaries() {
        let mut editor = editor_with("This is  a test");
        for _ in 0..6 {
            editor.run_edit_command(&EditCommand::Backspace);
        }
        assert_eq!(editor.get_buffer(), "This is  ");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is  a");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is  a test");
    }

    #[test]
    fn test_undo_delete_works_on_word_boundaries() {
        let mut editor = editor_with("This  is a test");
        editor.line_buffer.set_insertion_point(0);
        for _ in 0..7 {
            editor.run_edit_command(&EditCommand::Delete);
        }
        assert_eq!(editor.get_buffer(), "s a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "is a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This  is a test");
    }

    #[test]
    fn test_undo_insert_with_newline() {
        let mut editor = editor_with("This is a");
        for cmd in str_to_edit_commands(" \n test") {
            editor.run_edit_command(&cmd);
        }
        assert_eq!(editor.get_buffer(), "This is a \n test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a \n");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a");
    }

    #[test]
    fn test_undo_backspace_with_newline() {
        let mut editor = editor_with("This is a \n test");
        for _ in 0..8 {
            editor.run_edit_command(&EditCommand::Backspace);
        }
        assert_eq!(editor.get_buffer(), "This is ");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a \n");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a \n test");
    }

    #[test]
    fn test_undo_backspace_with_crlf() {
        let mut editor = editor_with("This is a \r\n test");
        for _ in 0..8 {
            editor.run_edit_command(&EditCommand::Backspace);
        }
        assert_eq!(editor.get_buffer(), "This is ");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a \r\n");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a \r\n test");
    }

    #[test]
    fn test_cut_char_left_cuts_char_and_puts_in_buffer() {
        let mut editor = editor_with("hello");
        editor.line_buffer.set_insertion_point(3);
        editor.run_edit_command(&EditCommand::CutCharLeft);
        assert_eq!(editor.get_buffer(), "helo");
        assert_eq!(editor.cut_buffer.get().0, "l");
    }

    #[test]
    fn test_cut_char_left_at_beginning_of_line() {
        let starting_line = "This is a single line test";
        let mut editor = editor_with(starting_line);
        editor.line_buffer.set_insertion_point(0);
        editor.run_edit_command(&EditCommand::CutCharLeft);
        assert_eq!(editor.get_buffer(), starting_line);
    }

    #[test]
    fn test_cut_char_left_at_beginning_of_2nd_line() {
        let starting_line = "This is a \r\nmulti-line test";
        let mut editor = editor_with(starting_line);
        editor.line_buffer.set_insertion_point(12);
        editor.run_edit_command(&EditCommand::CutCharLeft);
        assert_eq!(editor.get_buffer(), starting_line);
    }

    #[test]
    fn test_cut_char_left_clears_stale_selection() {
        let mut editor = editor_with("hello");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.line_buffer.set_insertion_point(2);
        editor.update_selection_anchor(true);
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        // stale selection present
        editor.run_edit_command(&EditCommand::CutCharLeft);
        assert_eq!(editor.get_buffer(), "helo");
        assert_eq!(editor.cut_buffer.get().0, "l");
        assert!(editor.get_selection().is_none());
    }

    #[test]
    fn test_cut_selection_linewise_single_line() {
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.line_buffer.set_insertion_point(2);
        editor.update_selection_anchor(true);
        // Select "llo" (positions 2..5 inclusive in normal mode)
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::LineWise,
        });
        // X in visual mode should cut the entire line
        assert_eq!(editor.get_buffer(), "");
    }

    #[test]
    fn test_cut_selection_linewise_multi_line() {
        let mut editor = editor_with("first\nsecond\nthird");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        // Place cursor in "second", select a portion
        editor.line_buffer.set_insertion_point(8); // 's' of "second"
        editor.update_selection_anchor(true);
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::LineWise,
        });
        // X in visual mode should cut the entire line(s) covered by the selection
        assert_eq!(editor.get_buffer(), "first\nthird");
    }

    #[test]
    fn test_cut_selection_linewise_spanning_two_lines() {
        let mut editor = editor_with("first\nsecond\nthird");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        // Select from end of "first" to beginning of "second"
        editor.line_buffer.set_insertion_point(3); // in "first"
        editor.update_selection_anchor(true);
        for _ in 0..6 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::LineWise,
        });
        // Should cut both "first\n" and "second\n"
        assert_eq!(editor.get_buffer(), "third");
    }

    #[test]
    fn test_undo_delete_with_newline() {
        let mut editor = editor_with("This \n is a test");
        editor.line_buffer.set_insertion_point(0);
        for _ in 0..8 {
            editor.run_edit_command(&EditCommand::Delete);
        }
        assert_eq!(editor.get_buffer(), "s a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "is a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "\n is a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This \n is a test");
    }

    #[test]
    fn test_undo_delete_with_crlf() {
        // CLRF delete is a special case, since the first character of the
        // grapheme is \r rather than \n
        let mut editor = editor_with("This \r\n is a test");
        editor.line_buffer.set_insertion_point(0);
        for _ in 0..8 {
            editor.run_edit_command(&EditCommand::Delete);
        }
        assert_eq!(editor.get_buffer(), "s a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "is a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "\r\n is a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This \r\n is a test");
    }

    #[test]
    fn test_swap_cursor_and_anchor() {
        let mut editor = editor_with("This is some test content");
        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        for _ in 0..3 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        assert_eq!(editor.line_buffer().selection_anchor(), Some(0));
        assert_eq!(editor.insertion_point(), 3);
        assert_eq!(editor.get_selection(), Some((0, 3)));

        editor.run_edit_command(&EditCommand::SwapCursorAndAnchor);
        assert_eq!(editor.line_buffer().selection_anchor(), Some(3));
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.get_selection(), Some((0, 3)));

        editor.run_edit_command(&EditCommand::SwapCursorAndAnchor);
        assert_eq!(editor.line_buffer().selection_anchor(), Some(0));
        assert_eq!(editor.insertion_point(), 3);
        assert_eq!(editor.get_selection(), Some((0, 3)));
    }

    /// Drive a single block-caret grapheme motion from `start` in vi normal mode
    /// and return the resulting insertion point.
    #[cfg(test)]
    fn normal_mode_step(buf: &str, start: usize, cross: bool, cmd: &EditCommand) -> usize {
        let mut e = editor_with(buf);
        e.set_cross_line_cursor(cross);
        e.line_buffer.set_insertion_point(start);
        e.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        e.run_edit_command(cmd);
        e.insertion_point()
    }

    #[test]
    fn cross_line_cursor_on_crosses_newline() {
        let r = &EditCommand::MoveRight { select: false };
        let l = &EditCommand::MoveLeft { select: false };
        // "ab\ncd": l at end of line 1 ('b'=1) lands on line 2's first char ('c'=3);
        // h at line 2's start ('c'=3) lands on line 1's last char ('b'=1).
        assert_eq!(normal_mode_step("ab\ncd", 1, true, r), 3);
        assert_eq!(normal_mode_step("ab\ncd", 3, true, l), 1);
        // `\r\n` is one grapheme: crossing skips the whole terminator.
        // "ab\r\ncd": 'b'=1, 'c'=4.
        assert_eq!(normal_mode_step("ab\r\ncd", 1, true, r), 4);
        assert_eq!(normal_mode_step("ab\r\ncd", 4, true, l), 1);
    }

    #[test]
    fn cross_line_cursor_off_clamps_to_line() {
        let r = &EditCommand::MoveRight { select: false };
        let l = &EditCommand::MoveLeft { select: false };
        // Opt-out (vim default): the motion stops at the line edge instead of
        // crossing — `l` from 'b' does not reach line 2's 'c' (3), `h` from 'c'
        // does not reach line 1's 'b' (1).
        assert_ne!(normal_mode_step("ab\ncd", 1, false, r), 3);
        assert_ne!(normal_mode_step("ab\ncd", 3, false, l), 1);
    }

    #[test]
    fn append_at_buffer_end_appends_past_block_caret() {
        // Regression: accepting a history hint in vi normal mode must append
        // *after* the last char. The block caret rests on the last grapheme, so
        // a plain insert would split it ("abc" + "def" -> "abdefc").
        let mut editor = editor_with("abc");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
        editor.prepare_append_at_buffer_end();
        editor.run_edit_command(&EditCommand::InsertString("def".into()));
        assert_eq!(editor.get_buffer(), "abcdef");
        // Multibyte last grapheme must not be split either.
        let mut editor = editor_with("caf\u{e9}");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
        editor.prepare_append_at_buffer_end();
        editor.run_edit_command(&EditCommand::InsertString("X".into()));
        assert_eq!(editor.get_buffer(), "caf\u{e9}X");
    }

    #[test]
    fn cursor_at_buffer_end_holds_on_last_grapheme_in_normal_mode() {
        // Regression: in vi normal mode the resting cursor sits *on* the last
        // grapheme (OnGrapheme pulls the head back), so `caret()` is one inward
        // from `len`. "At buffer end" must still hold there, or a history hint
        // never completes in normal mode (it did before the cursor refactor).
        let mut editor = editor_with("abc");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
        assert!(editor.is_cursor_at_buffer_end());
        // Multibyte: resting on `é` (a 2-byte grapheme) must report end too.
        let mut editor = editor_with("caf\u{e9}");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
        assert!(editor.is_cursor_at_buffer_end());
        // Not at the end: resting on the first char of a multi-char buffer.
        let mut editor = editor_with("abc");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.run_edit_command(&EditCommand::MoveToLineStart { select: false });
        assert!(!editor.is_cursor_at_buffer_end());
        // An active selection reaching the end is NOT a clean end point: a hint
        // completing here would delete the selection. (vi visual extending to len.)
        let mut editor = editor_with("abc");
        editor.line_buffer.set_insertion_point(0);
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.update_selection_anchor(true);
        for _ in 0..3 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        assert!(!editor.is_cursor_at_buffer_end());
    }

    #[test]
    fn cursor_at_buffer_end_fails_on_a_bar_caret_selection() {
        // A bar caret rests as an empty point, so any non-empty cursor is a
        // real selection however narrow: a one-grapheme shift-selection covering
        // the last grapheme is not `multi_grapheme` and emacs is not a selection
        // mode, so shape and mode each miss it on their own. Completing a hint
        // here would collapse the cursor and drop the selection.
        for mode in [
            PromptEditMode::Emacs,
            PromptEditMode::Default,
            PromptEditMode::Vi(PromptViMode::Insert),
        ] {
            let mut editor = editor_with("abc");
            editor.set_edit_mode(mode.clone());
            editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
            editor.run_edit_command(&EditCommand::MoveLeft { select: false });
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
            assert_eq!(editor.get_selection(), Some((2, 3)), "{mode:?}");
            assert!(!editor.is_cursor_at_buffer_end(), "{mode:?}");
        }
    }

    #[test]
    fn test_vi_normal_mode_inclusive_selection() {
        let mut editor = editor_with("This is some test content");
        editor.line_buffer.set_insertion_point(0);
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.update_selection_anchor(true);

        for _ in 0..3 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        assert_eq!(editor.line_buffer().selection_anchor(), Some(0));
        assert_eq!(editor.insertion_point(), 3);
        // In Vi normal mode, selection should be inclusive (include character at position 3)
        assert_eq!(editor.get_selection(), Some((0, 4)));
    }

    #[test]
    fn test_vi_normal_mode_inclusive_selection_backward() {
        let mut editor = editor_with("This is some test content");
        editor.line_buffer.set_insertion_point(4); // Start at position 4 ('i')
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.update_selection_anchor(true);

        for _ in 0..3 {
            editor.run_edit_command(&EditCommand::MoveLeft { select: true });
        }
        // Inclusivity is geometric now: the anchor flips onto the far edge of
        // its grapheme (4 → 5) so the char at 4 stays covered, instead of an
        // anchor-stays-at-4 + query-time `+1`. The selected span is unchanged.
        assert_eq!(editor.line_buffer().selection_anchor(), Some(5));
        assert_eq!(editor.insertion_point(), 1); // cursor at position 1 ('h')
                                                 // In Vi normal mode, selection should be inclusive from cursor to anchor+1
                                                 // So it should select from position 1 to 5 (inclusive of char at position 4)
        assert_eq!(editor.get_selection(), Some((1, 5)));
    }

    #[test]
    fn test_vi_normal_mode_cut_selection_backward() {
        let mut editor = editor_with("This is some test content");

        editor.line_buffer.set_insertion_point(4); // Start at position 4 (' ')
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.update_selection_anchor(true);

        for _ in 0..3 {
            editor.run_edit_command(&EditCommand::MoveLeft { select: true });
        }

        // Should select "his " (from position 1 to 5, inclusive of char at position 4)
        assert_eq!(editor.get_selection(), Some((1, 5)));

        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });

        // After cutting, should have "Tis some test content" (removed "his ")
        assert_eq!(editor.get_buffer(), "Tis some test content");
        assert_eq!(editor.insertion_point(), 1); // cursor should be at start of cut
    }

    #[test]
    fn test_vi_visual_mode_c_command() {
        // Test the exact scenario: select in visual mode, then press 'c'
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));

        // Start at position 0, enter visual mode by selecting
        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        // Move right 4 characters to select "hello" (from pos 0 to pos 4)
        for _ in 0..4 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }

        // In vi normal mode, this should be inclusive selection
        // So we should select "hello" (positions 0-4, inclusive of position 4)
        assert_eq!(editor.get_selection(), Some((0, 5))); // should include character at position 4

        // Now simulate pressing 'c' - this should cut the selection
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });

        // Should have " world" left (removed "hello")
        assert_eq!(editor.get_buffer(), " world");
        assert_eq!(editor.insertion_point(), 0);
    }

    #[test]
    fn test_vi_normal_mode_c_command_with_selection() {
        // Test the exact issue: c command in vi normal mode with selection
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));

        // Start at position 0, create selection by moving cursor
        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        // Move right to select "hello" (positions 0-4, should be inclusive of pos 4)
        for _ in 0..4 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }

        // In vi normal mode, selection should include character at cursor position
        assert_eq!(editor.get_selection(), Some((0, 5))); // inclusive selection

        // Now simulate pressing 'c' - this should cut the selection
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });

        // Should have " world" left (removed "hello" including the 'o')
        assert_eq!(editor.get_buffer(), " world");
        assert_eq!(editor.insertion_point(), 0);
    }

    #[cfg(feature = "system_clipboard")]
    mod without_system_clipboard {
        use super::*;
        #[test]
        fn test_cut_selection_system() {
            let mut editor = editor_with("This is a test!");
            // Build the whole-buffer selection head-first: under the unified
            // Cursor model, anchoring where the head already sits makes an empty
            // cursor that the next head move would collapse, so move the head to
            // the start first, then drop the anchor at the end.
            editor.line_buffer.set_insertion_point(0);
            editor
                .line_buffer
                .set_selection_anchor(Some(editor.line_buffer.len()));
            editor.run_edit_command(&EditCommand::CutSelectionSystem);
            assert!(editor.line_buffer.get_buffer().is_empty());
        }
        #[test]
        fn test_copypaste_selection_system() {
            let s = "This is a test!";
            let mut editor = editor_with(s);
            // Head-first selection build; see `test_cut_selection_system`.
            editor.line_buffer.set_insertion_point(0);
            editor
                .line_buffer
                .set_selection_anchor(Some(editor.line_buffer.len()));
            editor.run_edit_command(&EditCommand::CopySelectionSystem);
            editor.run_edit_command(&EditCommand::PasteSystem);
            pretty_assertions::assert_eq!(editor.line_buffer.len(), s.len() * 2);
        }
    }

    #[test]
    fn test_kill_line() {
        let mut editor = editor_with("foo\nbar");
        editor.move_to_position(1, false);
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "f\nbar"); // Just cut until the end of line
        assert_eq!(editor.insertion_point(), 1); // Cursor should return to original position
        assert_eq!(editor.cut_buffer.get().0, "oo");
        // continue kill line at current position.
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "fbar"); // Just cut the new line character
        assert_eq!(editor.insertion_point(), 1);
        assert_eq!(editor.cut_buffer.get().0, "\n");

        // Test when editor start with newline character point.
        let mut editor = editor_with("foo\nbar");
        editor.move_to_position(3, false);
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "foobar"); // Just cut the new line character
        assert_eq!(editor.insertion_point(), 3); // Cursor should return to original position
        assert_eq!(editor.cut_buffer.get().0, "\n");
        // continue kill line at current position.
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "foo"); // Just cut until line end.
        assert_eq!(editor.insertion_point(), 3);
        assert_eq!(editor.cut_buffer.get().0, "bar");
        // continue kill line, all remains the same.
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "foo");
        assert_eq!(editor.insertion_point(), 3);
        assert_eq!(editor.cut_buffer.get().0, "bar");
    }

    #[test]
    fn test_kill_line_with_windows_newline() {
        let mut editor = editor_with("foo\r\nbar");
        editor.move_to_position(1, false);
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "f\r\nbar"); // Just cut until the end of line
        assert_eq!(editor.insertion_point(), 1); // Cursor should return to original position
        assert_eq!(editor.cut_buffer.get().0, "oo");
        // continue kill line at current position.
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "fbar"); // Just cut the new line character
        assert_eq!(editor.insertion_point(), 1);
        assert_eq!(editor.cut_buffer.get().0, "\r\n");

        let mut editor = editor_with("foo\r\nbar");
        editor.move_to_position(3, false);
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "foobar"); // Just cut the newline
        assert_eq!(editor.insertion_point(), 3); // Cursor should return to original position
        assert_eq!(editor.cut_buffer.get().0, "\r\n");
    }

    #[test]
    fn test_vi_normal_mode_shift_select_right_c_command() {
        // Test vi normal mode inclusive selection with cut operation
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));

        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        for _ in 0..4 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }

        assert_eq!(editor.insertion_point(), 4);
        assert_eq!(editor.line_buffer().selection_anchor(), Some(0));
        assert_eq!(editor.get_selection(), Some((0, 5))); // inclusive selection

        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });

        assert_eq!(editor.get_buffer(), " world");
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.cut_buffer.get().0, "hello");
    }

    #[test]
    fn test_vi_mode_selection_calculation_bug() {
        // Test selection calculation preserves original mode after mode switch
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));

        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        for _ in 0..4 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }

        assert_eq!(editor.get_selection(), Some((0, 5))); // inclusive in normal mode

        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Insert));

        assert_eq!(editor.get_selection(), Some((0, 5))); // still inclusive after mode switch
    }

    #[test]
    fn test_vi_c_command_mode_switch_bug_fix() {
        // Test vi 'c' command selection behavior with mode switching
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));

        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        for _ in 0..4 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }

        assert_eq!(editor.get_selection(), Some((0, 5))); // inclusive selection

        // Simulate vi 'c' command: mode switches to insert then cuts selection
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Insert));
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });

        assert_eq!(editor.get_buffer(), " world");
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.cut_buffer.get().0, "hello");
    }

    #[test]
    fn test_vi_x_command_with_shift_selection() {
        // Test that 'x' (cut char) works with shift+selection in vi normal mode
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));

        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        for _ in 0..4 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }

        assert_eq!(editor.get_selection(), Some((0, 5))); // inclusive selection

        // Simulate vi 'x' command - should cut the selection, not just one character
        editor.run_edit_command(&EditCommand::CutChar);

        assert_eq!(editor.get_buffer(), " world");
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.cut_buffer.get().0, "hello");
    }

    #[rstest]
    #[case("hello world test", 7, "hello  test", 6, "world")] // cursor inside word
    #[case("hello world test", 6, "hello  test", 6, "world")] // cursor at start of word
    #[case("hello world test", 10, "hello  test", 6, "world")] // cursor at end of word
    fn test_cut_inside_word(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Inner,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.insertion_point(), expected_cursor);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    #[case("hello world test", 7, "world")] // cursor inside word
    #[case("hello world test", 6, "world")] // cursor at start of word
    #[case("hello world test", 10, "world")] // cursor at end of word
    fn test_yank_inside_word(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_yank: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.copy_text_object(TextObject {
            scope: TextObjectScope::Inner,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.get_buffer(), input); // Buffer shouldn't change
        assert_eq!(editor.insertion_point(), cursor_pos); // Cursor should return to original position
        assert_eq!(editor.cut_buffer.get().0, expected_yank);
    }

    #[rstest]
    #[case("hello world test", 7, "hello test", 6, "world ")] // word with following space
    #[case("hello world", 7, "hello", 5, " world")] // word at end, gets preceding space
    #[case("word test", 2, "test", 0, "word ")] // first word with following space
    #[case("hello word", 7, "hello", 5, " word")] // last word gets preceding space
    // Edge cases at end of string
    #[case("word", 2, "", 0, "word")] // single word, no whitespace
    #[case(" word", 2, "", 0, " word")] // word with only leading space
    // Edge cases with punctuation boundaries
    #[case("word.", 2, ".", 0, "word")] // word followed by punctuation
    #[case(".word", 2, ".", 1, "word")] // word preceded by punctuation
    #[case("(word)", 2, "()", 1, "word")] // word surrounded by punctuation
    #[case("hello,world", 2, ",world", 0, "hello")] // word followed by punct+word
    #[case("hello,world", 7, "hello,", 6, "world")] // word preceded by word+punct
    fn test_cut_around_word(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Around,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.insertion_point(), expected_cursor);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    #[case("hello world test", 7, "world ")] // word with following space
    #[case("hello world", 7, " world")] // word at end, gets preceding space
    #[case("word test", 2, "word ")] // first word with following space
    fn test_yank_around_word(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_yank: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.copy_text_object(TextObject {
            scope: TextObjectScope::Around,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.get_buffer(), input); // Buffer shouldn't change
        assert_eq!(editor.insertion_point(), cursor_pos); // Cursor should return to original position
        assert_eq!(editor.cut_buffer.get().0, expected_yank);
    }

    #[rstest]
    #[case("hello big-word test", 10, "hello  test", 6, "big-word")] // big word with punctuation
    #[case("hello BIGWORD test", 10, "hello  test", 6, "BIGWORD")] // simple big word
    #[case("test@example.com file", 8, " file", 0, "test@example.com")] //cursor on email address
    #[case("test@example.com file", 17, "test@example.com ", 17, "file")] // cursor at end of "file"
    fn test_cut_inside_big_word(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Inner,
            object_type: TextObjectType::BigWord,
            ..Default::default()
        });

        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.insertion_point(), expected_cursor);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    #[case("hello-world test", 2, "-world test", 0, "hello")] // cursor on "hello"
    #[case("hello-world test", 5, "helloworld test", 5, "-")] // cursor on "-"
    #[case("hello-world test", 8, "hello- test", 6, "world")] // cursor on "world"
    #[case("a-b-c test", 0, "-b-c test", 0, "a")] // single char "a"
    #[case("a-b-c test", 2, "a--c test", 2, "b")] // single char "b"
    fn test_cut_inside_word_with_punctuation(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Inner,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.insertion_point(), expected_cursor);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    #[case("foo bar baz", 0, 3, EditCommand::LowercaseSelection, "foo bar baz")]
    #[case("Foo Bar Baz", 0, 7, EditCommand::LowercaseSelection, "foo bar Baz")]
    #[case("FOO BAR BAZ", 0, 11, EditCommand::LowercaseSelection, "foo bar baz")]
    #[case("foo bar baz", 0, 3, EditCommand::UppercaseSelection, "FOO bar baz")]
    #[case("Foo Bar Baz", 0, 7, EditCommand::UppercaseSelection, "FOO BAR Baz")]
    #[case("FOO BAR BAZ", 0, 11, EditCommand::UppercaseSelection, "FOO BAR BAZ")]
    #[case("foo bar baz", 0, 3, EditCommand::SwitchcaseSelection, "FOO bar baz")]
    #[case("Foo Bar Baz", 0, 7, EditCommand::SwitchcaseSelection, "fOO bAR Baz")]
    #[case("FOO BAR BAZ", 0, 11, EditCommand::SwitchcaseSelection, "foo bar baz")]
    fn test_lower_upper_switchcase_selection(
        #[case] input: &str,
        #[case] selection_start: usize,
        #[case] selection_end: usize,
        #[case] command: EditCommand,
        #[case] expected_buffer: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(selection_start, false);
        editor.move_to_position(selection_end, true);
        editor.run_edit_command(&command);
        assert_eq!(editor.get_buffer(), expected_buffer);
    }

    #[rstest]
    #[case("hello-world test", 2, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "-world test", "hello")] // small word gets just "hello"
    #[case("hello-world test", 2, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::BigWord, ..Default::default() }, " test", "hello-world")] // big word gets "hello-word"
    #[case("test@example.com", 6, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "test@", "example.com")] // small word in email (UAX#29 extends across punct)
    #[case("test@example.com", 6, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::BigWord, ..Default::default() }, "", "test@example.com")] // big word gets entire email
    fn test_word_vs_big_word_comparison(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] text_object: TextObject,
        #[case] expected_buffer: &str,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(text_object);
        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    // Test inside operations (iw) at word boundaries
    #[case("hello world", 0, "hello")] // start of first word
    #[case("hello world", 4, "hello")] // end of first word
    #[case("hello world", 6, "world")] // start of second word
    #[case("hello world", 10, "world")] // end of second word
    // Test at exact word boundaries with punctuation
    #[case("hello-world", 4, "hello")] // just before punctuation
    #[case("hello-world", 5, "-")] // on punctuation
    #[case("hello-world", 6, "world")] // just after punctuation
    fn test_cut_inside_word_boundaries(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Inner,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    // Test around operations (aw) at word boundaries
    #[case("hello world", 0, "hello ")] // start of first word
    #[case("hello world", 4, "hello ")] // end of first word
    #[case("hello world", 6, " world")] // start of second word (gets preceding space)
    #[case("hello world", 10, " world")] // end of second word
    #[case("word", 0, "word")] // single word, no whitespace
    #[case("word ", 0, "word ")] // word with trailing space
    #[case(" word", 1, " word")] // word with leading space
    fn test_cut_around_word_boundaries(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Around,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    fn test_cut_text_object_unicode_safety() {
        let mut editor = editor_with("hello 🦀end");
        editor.move_to_position(10, false); // Position after the emoji
        editor.move_to_position(6, false); // Move to the emoji

        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Inner,
            object_type: TextObjectType::Word,
            ..Default::default()
        }); // Cut the emoji

        assert!(editor.line_buffer.is_valid()); // Should not panic or be invalid
    }

    #[rstest]
    // Test operations when cursor is IN WHITESPACE (middle of spaces)
    #[case("hello world test", 5, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "helloworld test", 5, " ")] // single space
    #[case("hello  world", 6, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "helloworld", 5, "  ")] // multiple spaces, cursor on second
    #[case("hello   world", 7, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "helloworld", 5, "   ")] // multiple spaces, cursor on middle
    #[case("   hello", 1, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "hello", 0, "   ")] // leading spaces, cursor on middle
    #[case("hello   ", 7, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "hello", 5, "   ")] // trailing spaces, cursor on middle
    #[case("hello\tworld", 5, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "helloworld", 5, "\t")] // tab character
    #[case("hello\nworld", 5, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "helloworld", 5, "\n")] // newline character
    #[case("hello world test", 5, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::BigWord, ..Default::default() }, "helloworld test", 5, " ")] // single space (big word)
    #[case("hello  world", 6, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::BigWord, ..Default::default() }, "helloworld", 5, "  ")] // multiple spaces (big word)
    #[case("  ", 0, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "", 0, "  ")] // only whitespace at start
    #[case("  ", 1, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "", 0, "  ")] // only whitespace at end
    #[case("hello  ", 5, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "hello", 5, "  ")] // trailing whitespace at string end
    #[case("  hello", 0, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "hello", 0, "  ")] // leading whitespace at string start
    fn test_text_object_in_whitespace(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] text_object: TextObject,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(text_object);
        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.insertion_point(), expected_cursor);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    // Test text object jumping behavior in various scenarios
    // Cursor inside empty pairs should operate on current pair (cursor stays, nothing cut)
    #[case(r#"foo()bar"#, 4, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Brackets(TextObjectBracket::All), ..Default::default() }, "foo()bar", 4, "")] // inside empty brackets
    #[case(r#"foo""bar"#, 4, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Quotes(TextObjectQuote::All), ..Default::default() }, "foo\"\"bar", 4, "")] // inside empty quotes
    // Cursor outside pairs should jump to next pair (even if empty)
    #[case(r#"foo ()bar"#, 2, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Brackets(TextObjectBracket::All), ..Default::default() }, "foo ()bar", 5, "")] // jump to empty brackets
    #[case(r#"foo ""bar"#, 2, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Quotes(TextObjectQuote::All), ..Default::default() }, "foo \"\"bar", 5, "")] // jump to empty quote
    #[case(r#"foo (content)bar"#, 2, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Brackets(TextObjectBracket::All), ..Default::default() }, "foo ()bar", 5, "content")] // jump to non-empty brackets
    #[case(r#"foo "content"bar"#, 2, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Quotes(TextObjectQuote::All), ..Default::default() }, "foo \"\"bar", 5, "content")] // jump to non-empty quotes
    // Cursor between pairs should jump to next pair
    #[case(r#"(first) (second)"#, 8, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Brackets(TextObjectBracket::All), ..Default::default() }, "(first) ()", 9, "second")] // between brackets
    #[case(r#""first" "second""#, 8, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Quotes(TextObjectQuote::All), ..Default::default() }, "\"first\"\"second\"", 7, " ")] // between quotes
    // Around scope should include the pair characters
    #[case(r#"foo (bar)"#, 2, TextObject { scope: TextObjectScope::Around, object_type: TextObjectType::Brackets(TextObjectBracket::All), ..Default::default() }, "foo ", 4, "(bar)")] // around includes parentheses
    #[case(r#"foo "bar""#, 2, TextObject { scope: TextObjectScope::Around, object_type: TextObjectType::Quotes(TextObjectQuote::All), ..Default::default() }, "foo ", 4, "\"bar\"")] // around includes quotes
    fn test_text_object_jumping_behavior(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] text_object: TextObject,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(text_object);
        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.insertion_point(), expected_cursor);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    // Test bracket_text_object_range with Inner scope - just the content inside brackets
    #[case("foo(bar)baz", 5, TextObjectScope::Inner, TextObjectBracket::All, Some(4..7))] // cursor inside brackets
    #[case("foo[bar]baz", 5, TextObjectScope::Inner, TextObjectBracket::All, Some(4..7))] // square brackets
    #[case("foo{bar}baz", 5, TextObjectScope::Inner, TextObjectBracket::All, Some(4..7))] // curly brackets
    #[case("foo<bar>baz", 5, TextObjectScope::Inner, TextObjectBracket::All, Some(4..7))] // angle brackets
    #[case("foo(bar)baz", 5, TextObjectScope::Inner, TextObjectBracket::Parenthesis, Some(4..7))] // cursor inside brackets
    #[case("foo[bar]baz", 5, TextObjectScope::Inner, TextObjectBracket::SquareBracket, Some(4..7))] // square brackets
    #[case("foo{bar}baz", 5, TextObjectScope::Inner, TextObjectBracket::CurlyBracket, Some(4..7))] // curly brackets
    #[case("foo<bar>baz", 5, TextObjectScope::Inner, TextObjectBracket::AngleBracket, Some(4..7))] // angle brackets
    #[case("foo()bar", 4, TextObjectScope::Inner, TextObjectBracket::All, Some(4..4))] // empty brackets
    #[case("(nested[inner]outer)", 8, TextObjectScope::Inner, TextObjectBracket::All, Some(8..13))] // nested, innermost
    #[case("(nested[mixed{inner}brackets]outer)", 8, TextObjectScope::Inner, TextObjectBracket::All, Some(8..28))] // nested, innermost
    #[case("next(nested[mixed{inner}brackets]outer)", 0, TextObjectScope::Inner, TextObjectBracket::All, Some(5..38))] // next nested mixed
    #[case("foo (bar)baz", 0, TextObjectScope::Inner, TextObjectBracket::All, Some(5..8))] // next pair from line start
    #[case("    (bar)baz", 1, TextObjectScope::Inner, TextObjectBracket::All, Some(5..8))] // next pair from whitespace
    #[case("foo(bar)baz", 2, TextObjectScope::Inner, TextObjectBracket::All, Some(4..7))] // next pair from word
    #[case("foo(bar\nbaz)qux", 8, TextObjectScope::Inner, TextObjectBracket::All, Some(4..11))] // multi-line brackets
    #[case("foo\n(bar\nbaz)qux", 0, TextObjectScope::Inner, TextObjectBracket::All, Some(5..12))] // next multi-line brackets
    #[case("foo\n(bar\nbaz)qux", 3, TextObjectScope::Around, TextObjectBracket::All, Some(4..13))] // next multi-line brackets
    #[case("{hello}", 3, TextObjectScope::Around, TextObjectBracket::All, Some(0..7))] // includes curly brackets
    #[case("foo()bar", 4, TextObjectScope::Around, TextObjectBracket::All, Some(3..5))] // around empty brackets
    #[case("(nested(inner)outer)", 8, TextObjectScope::Around, TextObjectBracket::All, Some(7..14))] // nested around includes delimiters
    #[case("start(nested(inner)outer)", 2, TextObjectScope::Around, TextObjectBracket::All, Some(5..25))] // Next outer nested pair
    #[case("(mixed{nested)brackets", 1, TextObjectScope::Inner, TextObjectBracket::All, Some(1..13))] // mixed nesting
    #[case("(unclosed(nested)brackets", 1, TextObjectScope::Inner, TextObjectBracket::All, Some(10..16))] // unclosed bracket, find next closed
    #[case(
        "no brackets here",
        5,
        TextObjectScope::Inner,
        TextObjectBracket::All,
        None
    )] // no brackets found
    #[case("(unclosed", 1, TextObjectScope::Inner, TextObjectBracket::All, None)] // unclosed bracket
    #[case(
        "(mismatched}",
        1,
        TextObjectScope::Inner,
        TextObjectBracket::All,
        None
    )] // mismatched brackets
    fn test_bracket_text_object_range(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] scope: TextObjectScope,
        #[case] bracket_type: TextObjectBracket,
        #[case] expected: Option<std::ops::Range<usize>>,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        let result = editor.bracket_text_object_range(scope, bracket_type, true);
        assert_eq!(result, expected);
    }

    #[rstest]
    // Test quote_text_object_range with Inner scope - just the content inside quotes
    #[case(r#"foo"bar"baz"#, 5, TextObjectScope::Inner, TextObjectQuote::All, Some(4..7))] // cursor inside double quotes
    #[case("foo'bar'baz", 5, TextObjectScope::Inner, TextObjectQuote::All, Some(4..7))] // single quotes
    #[case("foo`bar`baz", 5, TextObjectScope::Inner, TextObjectQuote::All, Some(4..7))] // backticks
    #[case(r#"foo"bar"baz"#, 5, TextObjectScope::Inner, TextObjectQuote::DoubleQuote, Some(4..7))] // cursor inside double quotes
    #[case("foo'bar'baz", 5, TextObjectScope::Inner, TextObjectQuote::SingleQuote, Some(4..7))] // single quotes
    #[case("foo`bar`baz", 5, TextObjectScope::Inner, TextObjectQuote::Tick, Some(4..7))] // backticks
    #[case(r#"foo""bar"#, 4, TextObjectScope::Inner, TextObjectQuote::All, Some(4..4))] // empty quotes
    #[case(r#""nested'inner'outer""#, 8, TextObjectScope::Inner, TextObjectQuote::All, Some(8..13))] // nested, innermost
    #[case(r#""nested`mixed'inner'backticks`outer""#, 8, TextObjectScope::Inner, TextObjectQuote::All, Some(8..29))] // nested, innermost
    #[case(r#"next"nested'mixed`inner`quotes'outer""#, 0, TextObjectScope::Inner, TextObjectQuote::All, Some(5..36))] // next nested mixed
    #[case(r#"foo "bar"baz"#, 0, TextObjectScope::Inner, TextObjectQuote::All, Some(5..8))] // next pair
    #[case(r#"foo"bar"baz"#, 2, TextObjectScope::Inner, TextObjectQuote::All, Some(4..7))] // next from inside word
    #[case(r#"foo"bar"baz"#, 4, TextObjectScope::Around, TextObjectQuote::All, Some(3..8))] // around includes quotes
    #[case(r#"foo"bar"baz"#, 3, TextObjectScope::Around, TextObjectQuote::All, Some(3..8))] // around on opening quote
    #[case(r#"foo"bar"baz"#, 2, TextObjectScope::Around, TextObjectQuote::All, Some(3..8))] // around next quotes
    #[case(r#"foo""bar"#, 4, TextObjectScope::Around, TextObjectQuote::All, Some(3..5))] // around empty quotes
    #[case(r#"foo""bar"#, 1, TextObjectScope::Around, TextObjectQuote::All, Some(3..5))] // around empty quotes
    #[case(r#""nested"inner"outer""#, 8, TextObjectScope::Around, TextObjectQuote::All, Some(7..14))] // nested around includes delimiters
    #[case(r#"start"nested'inner'outer""#, 2, TextObjectScope::Around, TextObjectQuote::All, Some(5..25))] // Next outer nested pair
    #[case(
        "no quotes here",
        5,
        TextObjectScope::Inner,
        TextObjectQuote::All,
        None
    )] // no quotes found
    #[case(r#"foo"bar"#, 1, TextObjectScope::Inner, TextObjectQuote::All, None)] // unclosed quote
    #[case(
        "foo'bar\nbaz'qux",
        5,
        TextObjectScope::Inner,
        TextObjectQuote::All,
        None
    )] // quotes don't span multiple lines
    #[case(
        "foo'bar\nbaz'qux",
        0,
        TextObjectScope::Inner,
        TextObjectQuote::All,
        None
    )] // quotes don't span multiple lines
    #[case(
        "foobar\n`baz`qux",
        6,
        TextObjectScope::Inner,
        TextObjectQuote::All,
        None
    )] // quotes don't span multiple lines
    #[case(
        "foo\n(bar\nbaz)qux",
        0,
        TextObjectScope::Inner,
        TextObjectQuote::All,
        None
    )] // next multi-line brackets
    #[case(
        "foo\n(bar\nbaz)qux",
        3,
        TextObjectScope::Around,
        TextObjectQuote::All,
        None
    )] // next multi-line brackets
    fn test_quote_text_object_range(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] scope: TextObjectScope,
        #[case] quote_type: TextObjectQuote,
        #[case] expected: Option<std::ops::Range<usize>>,
    ) {
        let mut editor = editor_with(input);
        editor.line_buffer.set_insertion_point(cursor_pos);
        let result = editor.quote_text_object_range(scope, quote_type, true);
        assert_eq!(result, expected);
    }

    #[rstest]
    // Test edge cases and complex scenarios for both bracket and quote text objects
    #[case("", 0, TextObjectScope::Inner, None, None)] // empty buffer
    #[case("a", 0, TextObjectScope::Inner, None, None)] // single character
    #[case("()", 1, TextObjectScope::Inner, Some(1..1), None)] // empty brackets, cursor inside
    #[case(r#""""#, 1, TextObjectScope::Inner, None, Some(1..1))] // empty quotes, cursor inside
    #[case("([{}])", 3, TextObjectScope::Inner, Some(3..3), None)] // deeply nested brackets
    #[case(r#""'`text`'""#, 5, TextObjectScope::Inner, None, Some(3..7))] // deeply nested quotes
    #[case("(text) and [more]", 5, TextObjectScope::Around, Some(0..6), None)] // multiple bracket types
    #[case(r#""text" and 'more'"#, 5, TextObjectScope::Around, None, Some(0..6))] // multiple quote types
    fn test_text_object_edge_cases(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] scope: TextObjectScope,
        #[case] expected_bracket: Option<std::ops::Range<usize>>,
        #[case] expected_quote: Option<std::ops::Range<usize>>,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);

        let bracket_result = editor.bracket_text_object_range(scope, TextObjectBracket::All, true);
        let quote_result = editor.quote_text_object_range(scope, TextObjectQuote::All, true);

        assert_eq!(bracket_result, expected_bracket);
        assert_eq!(quote_result, expected_quote);
    }

    #[rstest]
    #[case(
        "",
        Cursor::new(0, 0),
        TextObjectType::Quotes(TextObjectQuote::DoubleQuote),
        "\"\""
    )] // add text object in an empty buffer
    #[case(
        "",
        Cursor::new(0, 0),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "{}"
    )] // add another type of text object in an empty buffer
    #[case(
        "text",
        Cursor::new(0, 4),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "{text}"
    )] // add a text object around a word
    #[case(
        "text",
        Cursor::new(0, 1),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "{t}ext"
    )] // add a text object around a character
    #[case("text", Cursor::new(0, 4), TextObjectType::Word, "text")] // Attempting to add a "word" around a word, which won't do anything
    #[case("text", Cursor::new(0, 4), TextObjectType::BigWord, "text")] // Attempting to add a "big word" around a word, which won't do anything
    #[case(
        "text1 text2 text3",
        Cursor::new(6, 11),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {text2} text3"
    )] // Add a text object around a word in the middle of the buffer
    #[case(
        "text1 {text2} text3",
        Cursor::new(7, 12),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {{text2}} text3"
    )] // Add a new text object around a word inside of the same text object
    fn test_add_text_object(
        #[case] input: &str,
        #[case] cursor: Cursor,
        #[case] object_type: TextObjectType,
        #[case] expected_output: &str,
    ) {
        let mut editor = editor_with(input);
        editor.place(cursor);

        editor.run_edit_command(&EditCommand::AddTextObject {
            text_object: object_type,
        });
        let result = editor.get_buffer();
        assert_eq!(result, expected_output);
    }

    #[rstest]
    #[case(
        "",
        Cursor::new(0, 0),
        TextObjectType::Quotes(TextObjectQuote::DoubleQuote),
        ""
    )] // remove text object in an empty buffer
    #[case(
        "",
        Cursor::new(0, 0),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        ""
    )] // remove another type of text object in an empty buffer
    #[case(
        "{}",
        Cursor::new(0, 1),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        ""
    )] // remove another type of text object in an empty buffer
    #[case(
        "{text}",
        Cursor::new(0, 4),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text"
    )] // remove a text object around a word
    #[case(
        "{t}ext",
        Cursor::new(0, 1),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text"
    )] // remove a text object around a character
    #[case("{text}", Cursor::new(0, 4), TextObjectType::Word, "{text}")] // Attempting to remove a "word" around a word, which won't do anything
    #[case("{text}", Cursor::new(0, 4), TextObjectType::BigWord, "{text}")] // Attempting to remove a "big word" around a word, which won't do anything
    #[case(
        "text1 {text2} text3",
        Cursor::new(6, 11),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 text2 text3"
    )] // remove a text object around a word in the middle of the buffer
    #[case(
        "text1 {{text2}} text3",
        Cursor::new(7, 12),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {text2} text3"
    )]
    // remove a new text object around a word inside of the same text object
    // For the following test, removing a text object may occur only around the cursor head
    #[case(
        "text1 {text2} text3",
        Cursor::new(0, 8),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 text2 text3"
    )] // anchor outside (left), head inside
    #[case(
        "text1 {text2} text3",
        Cursor::new(18, 8),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 text2 text3"
    )]
    // anchor outside (right), head inside
    #[case(
        "text1 {text2} text3",
        Cursor::new(0, 2),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {text2} text3"
    )]
    // anchor outside, head outside (left)
    #[case(
        "text1 {text2} text3",
        Cursor::new(16, 2),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {text2} text3"
    )]
    // anchor outside (right), head outside (left)
    #[case(
        "text1 {text2} text3",
        Cursor::new(18, 16),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {text2} text3"
    )] // anchor outside, head outside (right)
    #[case(
        "text1 {text2} text3",
        Cursor::new(2, 16),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {text2} text3"
    )] // anchor outside (left), head outside (right)
    fn test_remove_text_object(
        #[case] input: &str,
        #[case] cursor: Cursor,
        #[case] object_type: TextObjectType,
        #[case] expected_output: &str,
    ) {
        let mut editor = editor_with(input);
        editor.place(cursor);

        editor.run_edit_command(&EditCommand::RemoveTextObject {
            text_object: object_type,
        });
        let result = editor.get_buffer();
        assert_eq!(result, expected_output);
    }

    #[rstest]
    // `[]` => `[]`
    #[case("", Cursor::new(0, 0), "", Cursor::new(0, 0))]
    // Quick test of commit_cursor
    #[case("", Cursor::new(0, 1), "", Cursor::new(0, 0))]
    // `[{}]` => `[]`
    #[case("{}", Cursor::new(0, 1), "", Cursor::new(0, 0))]
    // `]{}[` => `[]`
    #[case("{}", Cursor::new(1, 0), "", Cursor::new(0, 0))]
    // `abc[{}]def` => `ab[c]def`
    #[case("abc{}def", Cursor::new(3, 4), "abcdef", Cursor::new(2, 2))]
    // `[abc]` => `[abc]`
    #[case("abc", Cursor::new(0, 2), "abc", Cursor::new(0, 2))]
    // `]abc[` => `]abc[`
    #[case("abc", Cursor::new(2, 0), "abc", Cursor::new(2, 0))]
    // `{[abc]}` => `[abc]`
    #[case("{abc}", Cursor::new(1, 3), "abc", Cursor::new(0, 2))]
    // `[{abc}]` => `[abc]`
    #[case("{abc}", Cursor::new(0, 4), "abc", Cursor::new(0, 3))]
    // `[abc]{def}ghi` => `[abc]{def}ghi`
    #[case("abc{def}ghi", Cursor::new(0, 2), "abc{def}ghi", Cursor::new(0, 2))]
    // `abc{[def]}ghi` => `abc[def]ghi`
    #[case("abc{def}ghi", Cursor::new(4, 6), "abcdefghi", Cursor::new(3, 5))]
    // `abc{]def[}ghi` => `abc]def[ghi`
    #[case("abc{def}ghi", Cursor::new(6, 4), "abcdefghi", Cursor::new(5, 3))]
    // `abc{def}[ghi]` => `abc{def}[ghi]`
    #[case("abc{def}ghi", Cursor::new(8, 10), "abc{def}ghi", Cursor::new(8, 10))]
    // `[abc{def}ghi]` => `[abc{def}ghi]`
    #[case("abc{def}ghi", Cursor::new(0, 10), "abc{def}ghi", Cursor::new(0, 10))]
    // `]abc{def}ghi[` => `]abc{def}ghi[`
    #[case("abc{def}ghi", Cursor::new(10, 0), "abc{def}ghi", Cursor::new(10, 0))]
    // `abc[{def}]ghi` => `abc[def]ghi`
    #[case("abc{def}ghi", Cursor::new(3, 7), "abcdefghi", Cursor::new(3, 6))]
    // `abc{d[ef}gh]i` => `abc{d[ef}gh]i`
    // Note : only the head inside a text object can remove the text object
    #[case("abc{def}ghi", Cursor::new(5, 9), "abc{def}ghi", Cursor::new(5, 9))]
    // `a[bc{de]f}ghi` => `a[bcde]fghi`
    #[case("abc{def}ghi", Cursor::new(1, 5), "abcdefghi", Cursor::new(1, 4))]
    // `abc{de]f}gh[i` => `abcde]fgh[i`
    #[case("abc{def}ghi", Cursor::new(9, 5), "abcdefghi", Cursor::new(7, 4))]
    fn test_selection_after_removing_text_object(
        #[case] input: &str,
        #[case] input_cursor: Cursor,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: Cursor,
    ) {
        let mut editor = editor_with(input);
        editor.place(input_cursor);

        editor.run_edit_command(&EditCommand::RemoveTextObject {
            text_object: TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        });
        assert_eq!(editor.line_buffer().cursor(), expected_cursor);
        assert_eq!(editor.get_buffer(), expected_buffer);
    }

    #[rstest]
    #[case("", Cursor::new(0, 0), "{}", Cursor::new(1, 1))]
    #[case("abc", Cursor::new(0, 3), "{abc}", Cursor::new(1, 4))]
    #[case("abc", Cursor::new(3, 0), "{abc}", Cursor::new(4, 1))]
    #[case("abc def ghi", Cursor::new(4, 7), "abc {def} ghi", Cursor::new(5, 8))]
    #[case("abc def ghi", Cursor::new(7, 4), "abc {def} ghi", Cursor::new(8, 5))]
    fn test_selection_after_adding_text_object(
        #[case] input: &str,
        #[case] input_cursor: Cursor,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: Cursor,
    ) {
        let mut editor = editor_with(input);
        editor.place(input_cursor);

        editor.run_edit_command(&EditCommand::AddTextObject {
            text_object: TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        });
        assert_eq!(editor.line_buffer().cursor(), expected_cursor);
        assert_eq!(editor.get_buffer(), expected_buffer);
    }

    #[rstest]
    #[case("", Cursor::new(0, 0), "", Cursor::new(0, 0))]
    #[case("abc", Cursor::new(0, 2), "abc", Cursor::new(0, 2))]
    #[case("[abc]", Cursor::new(1, 3), "{abc}", Cursor::new(1, 3))]
    #[case("[abc]", Cursor::new(3, 1), "{abc}", Cursor::new(3, 1))]
    #[case("abc def ghi", Cursor::new(4, 6), "abc def ghi", Cursor::new(4, 6))]
    #[case("abc def ghi", Cursor::new(6, 4), "abc def ghi", Cursor::new(6, 4))]
    #[case("abc [def] ghi", Cursor::new(5, 7), "abc {def} ghi", Cursor::new(5, 7))]
    #[case("abc [def] ghi", Cursor::new(7, 5), "abc {def} ghi", Cursor::new(7, 5))]
    fn test_selection_after_replacing_text_object(
        #[case] input: &str,
        #[case] input_cursor: Cursor,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: Cursor,
    ) {
        let mut editor = editor_with(input);
        editor.place(input_cursor);

        editor.run_edit_command(&EditCommand::ReplaceTextObject {
            old: TextObjectType::Brackets(TextObjectBracket::SquareBracket),
            new: TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        });
        assert_eq!(editor.line_buffer().cursor(), expected_cursor);
        assert_eq!(editor.get_buffer(), expected_buffer);
    }

    #[rstest]
    #[case(
        "",
        Cursor::new(0, 0),
        TextObjectType::Quotes(TextObjectQuote::DoubleQuote),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        ""
    )] // replace text object in an empty buffer
    #[case(
        "",
        Cursor::new(0, 0),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        ""
    )] // replace another type of text object in an empty buffer
    #[case(
        "{}",
        Cursor::new(0, 1),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "()"
    )] // replace a text object surrounded by nothing else
    #[case(
        "{text}",
        Cursor::new(0, 4),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "(text)"
    )] // replace a text object around a word
    #[case(
        "{t}ext",
        Cursor::new(0, 1),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "(t)ext"
    )] // replace a text object around a character
    #[case(
        "{text}",
        Cursor::new(0, 4),
        TextObjectType::Word,
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "{text}"
    )] // Attempting to replace a "word" around a word, which won't do anything
    #[case(
        "{text}",
        Cursor::new(0, 4),
        TextObjectType::BigWord,
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "{text}"
    )] // Attempting to replace a "big word" around a word, which won't do anything
    #[case(
        "text1 {text2} text3",
        Cursor::new(6, 11),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 (text2) text3"
    )] // replace a text object around a word in the middle of the buffer
    #[case(
        "text1 {{text2}} text3",
        Cursor::new(7, 12),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 {(text2)} text3"
    )]
    // replace a new text object around a word inside of the same text object
    // For the following test, replacing a text object may occur only around the cursor head
    #[case(
        "text1 {text2} text3",
        Cursor::new(0, 8),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 (text2) text3"
    )] // anchor outside (left), head inside
    #[case(
        "text1 {text2} text3",
        Cursor::new(18, 8),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 (text2) text3"
    )]
    // anchor outside (right), head inside
    #[case(
        "text1 {text2} text3",
        Cursor::new(0, 2),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 {text2} text3"
    )]
    // anchor outside, head outside (left)
    #[case(
        "text1 {text2} text3",
        Cursor::new(16, 2),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 {text2} text3"
    )]
    // anchor outside (right), head outside (left)
    #[case(
        "text1 {text2} text3",
        Cursor::new(18, 16),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 {text2} text3"
    )] //
    #[case(
        "text1 {text2} text3",
        Cursor::new(2, 16),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 {text2} text3"
    )] // anchor outside (left), head outside (right)
    fn test_replace_text_object(
        #[case] input: &str,
        #[case] cursor: Cursor,
        #[case] old: TextObjectType,
        #[case] new: TextObjectType,
        #[case] expected_output: &str,
    ) {
        let mut editor = editor_with(input);
        editor.place(cursor);

        editor.run_edit_command(&EditCommand::ReplaceTextObject { old, new });
        let result = editor.get_buffer();
        assert_eq!(result, expected_output);
    }

    #[allow(clippy::identity_op)]
    #[test]
    fn test_custom_pair_unicode_safety() {
        let (left_char, right_char) = ('𐊢', '»');
        let left_len = left_char.len_utf8();
        let custom_pair = TextObjectType::Pair {
            left: left_char,
            right: right_char,
        };
        let mut editor = editor_with("abc");

        editor.place(Cursor::new(0, 3));

        editor.run_edit_command(&EditCommand::AddTextObject {
            text_object: custom_pair,
        });
        assert_eq!(
            editor.line_buffer().cursor(),
            Cursor::new(0 + left_len, 3 + left_len)
        );
        assert_eq!(editor.get_buffer(), "𐊢abc»");
        editor.run_edit_command(&EditCommand::RemoveTextObject {
            text_object: custom_pair,
        });
        assert_eq!(editor.line_buffer().cursor(), Cursor::new(0, 3));
        assert_eq!(editor.get_buffer(), "abc");
        editor.set_buffer(String::from("[abc]"), UndoBehavior::NoOp);
        editor.place(Cursor::new(1, 4));
        editor.run_edit_command(&EditCommand::ReplaceTextObject {
            old: TextObjectType::Brackets(TextObjectBracket::SquareBracket),
            new: custom_pair,
        });
        assert_eq!(
            editor.line_buffer().cursor(),
            Cursor::new(0 + left_len, 3 + left_len)
        );
        assert_eq!(editor.get_buffer(), "𐊢abc»");
        editor.run_edit_command(&EditCommand::ReplaceTextObject {
            old: custom_pair,
            new: TextObjectType::Brackets(TextObjectBracket::SquareBracket),
        });
        assert_eq!(editor.line_buffer().cursor(), Cursor::new(1, 4));
        assert_eq!(editor.get_buffer(), "[abc]");
        // with reversed cursor
        editor.place(Cursor::new(4, 1));
        editor.run_edit_command(&EditCommand::ReplaceTextObject {
            old: TextObjectType::Brackets(TextObjectBracket::SquareBracket),
            new: custom_pair,
        });
        assert_eq!(
            editor.line_buffer().cursor(),
            Cursor::new(3 + left_len, 0 + left_len)
        );
        assert_eq!(editor.get_buffer(), "𐊢abc»");
        editor.run_edit_command(&EditCommand::ReplaceTextObject {
            old: custom_pair,
            new: TextObjectType::Brackets(TextObjectBracket::SquareBracket),
        });
        assert_eq!(editor.line_buffer().cursor(), Cursor::new(4, 1));
        assert_eq!(editor.get_buffer(), "[abc]");
    }

    // --- MotionTarget verbs (Move / Extend / Cut / Copy / Erase) ---
    //
    // These drive the public verbs through the full lowering
    // (`MotionTarget` -> `resolve_motion`) in the default (emacs)
    // editor, proving the substrate in isolation before any keymap emits it.

    /// `w` as a target: small-word start, forward.
    fn word_start_fwd() -> MotionTarget {
        MotionTarget::Word {
            kind: WordKind::Word,
            edge: WordEdge::Start,
            direction: Direction::Forward,
        }
    }

    #[test]
    fn move_word_forward_lands_on_next_word_start() {
        let mut editor = editor_with("foo bar baz");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Move(word_start_fwd()));
        assert_eq!(editor.insertion_point(), 4);
        assert_eq!(editor.get_selection(), None); // Move collapses — no selection
    }

    #[test]
    fn move_grapheme_right_steps_over_multibyte() {
        let mut editor = editor_with("café"); // 'é' is 2 bytes: graphemes at 0,1,2,3, len 5
        editor.move_to_position(3, false);
        editor.run_edit_command(&EditCommand::Move(MotionTarget::Grapheme(
            Direction::Forward,
        )));
        assert_eq!(editor.insertion_point(), 5); // one grapheme, two bytes
    }

    // --- an operator span is always safe to slice with ---
    //
    // `MotionTarget::Position` is the one target that can name a byte the caller
    // picked rather than one a motion produced, so it can land *inside* a
    // grapheme. An operator consumes its span before the commit boundary would
    // normalize anything, so without the `recohere` in `operator_span` these
    // panic on a non-char-boundary slice rather than failing an assertion.
    //
    // `recohere` expands outward, thus the straddled grapheme is consumed whole
    // from either side rather than truncated.

    #[test]
    fn cut_to_a_position_inside_a_grapheme_takes_it_whole() {
        let mut editor = editor_with("café"); // c0 a1 f2, 'é' spans [3, 5)
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Position(4), // inside the 'é'
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "");
        let (content, _) = editor.cut_buffer.get();
        assert_eq!(content, "café");
    }

    #[test]
    fn cut_back_to_a_position_inside_a_grapheme_takes_it_whole() {
        let mut editor = editor_with("café");
        editor.move_to_position(5, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Position(4),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "caf");
        let (content, _) = editor.cut_buffer.get();
        assert_eq!(content, "é");
    }

    #[test]
    fn cut_to_a_position_past_the_buffer_stops_at_the_end() {
        let mut editor = editor_with("café");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Position(99),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "");
    }

    #[test]
    fn extend_word_forward_keeps_anchor_at_origin() {
        let mut editor = editor_with("foo bar baz");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
        assert_eq!(editor.insertion_point(), 4);
        assert_eq!(editor.get_selection(), Some((0, 4))); // anchor stays at the origin
    }

    #[test]
    fn vi_visual_extend_word_covers_landing() {
        // `CoverLanding`: vi visual sweeps the grapheme the motion lands *on*, so
        // `Extend(w)` over "foo bar" selects "foo b" (vim's inclusive visual).
        let mut editor = editor_with("foo bar baz");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Visual));
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
        assert_eq!(editor.get_selection(), Some((0, 5)));
        assert_eq!(editor.insertion_point(), 4);
    }

    #[test]
    fn emacs_extend_word_is_exclusive_span() {
        // The contrast that proves the axis is real: the *same* `Extend(w)` from
        // the *same position in a `Span` (bar) mode stops at the boundary "foo "
        // instead of sweeping the landing grapheme.
        let mut editor = editor_with("foo bar baz");
        editor.set_edit_mode(PromptEditMode::Emacs);
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
        assert_eq!(editor.get_selection(), Some((0, 4)))
    }

    #[test]
    fn emacs_extend_word_twice_grows_span() {
        // A second `Extend` resolves the next motion from the live head and grows
        // the existing Span — not from a collapsed or retreated caret. "foo bar
        // baz": 0 → "foo " (0,4) → "foo bar " (0,8), anchor pinned at the origin.
        let mut editor = editor_with("foo bar baz");
        editor.set_edit_mode(PromptEditMode::Emacs);
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
        assert_eq!(editor.get_selection(), Some((0, 4)));
        editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
        assert_eq!(editor.get_selection(), Some((0, 8)));
    }

    #[test]
    fn vi_visual_still_stops_before_the_newline() {
        // The reason `Block` and `BlockOverNewline` are separate: vim's visual
        // `l` does not step onto the terminator.
        let mut editor = vi_editor("ab\ncd", PromptViMode::Visual);
        editor.line_buffer.set_cursor(Cursor::new(1, 2));
        editor.run_edit_command(&EditCommand::Move(MotionTarget::Grapheme(
            Direction::Forward,
        )));
        assert_eq!(editor.get_selection(), Some((3, 4)));
    }

    #[rstest]
    #[case(EditCommand::InsertNewlineBelow, 1)]
    #[case(EditCommand::InsertNewlineAbove, 5)]
    fn open_line_is_unchanged_for_a_bar_caret(#[case] command: EditCommand, #[case] caret: usize) {
        // Pinned so the collapse added for helix cannot regress the bar modes.
        let mut editor = editor_with("abc\ndef");
        editor.move_to_position(caret, false);
        editor.run_edit_command(&command);
        assert_eq!(editor.get_buffer(), "abc\n\ndef");
        assert_eq!(editor.insertion_point(), 4);
    }

    /// Helix-only editor behaviour. One gate for the whole block so it
    /// lifts in a single edit once helix stops being feature gated.
    mod helix {
        use super::*;
        use pretty_assertions::assert_eq;

        fn helix_editor(buffer: &str) -> Editor {
            let mut editor = editor_with(buffer);
            editor.set_edit_mode(PromptEditMode::Helix(crate::PromptHelixMode::Normal));
            editor
        }

        #[test]
        fn cursor_at_buffer_end_holds_for_the_resting_block_caret() {
            // Regression: the resting cursor is a min-width-1 block
            // `[len-1, len)`, not an empty point, so "at buffer end" must still
            // hold there, or up/`k` does plain history traversal instead of the
            // prefix search vi normal gets.
            let mut editor = helix_editor("abc");
            editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
            assert!(editor.is_cursor_at_buffer_end());
            // Not at the end: a min-width-1 block on the first grapheme.
            editor.run_edit_command(&EditCommand::MoveToLineStart { select: false });
            assert!(!editor.is_cursor_at_buffer_end());
        }

        #[test]
        fn resting_cursor_cell_is_the_whole_head_cell() {
            // A 1-wide resting selection IS the cursor: with a cursor style
            // configured it claims the entire range and no selection style
            // remains.
            let mut editor = helix_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Move(MotionTarget::Grapheme(
                Direction::Forward,
            )));
            assert_eq!(editor.get_selection(), Some((1, 2)), "setup");
            assert_eq!(editor.selection_head_cell(), Some((1, 2)));
        }

        #[test]
        fn head_cell_tracks_the_extending_head() {
            let mut editor = helix_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 4)), "setup");
            assert_eq!(editor.insertion_point(), 3, "setup: head on the space");
            assert_eq!(editor.selection_head_cell(), Some((3, 4)));
        }

        #[test]
        fn helix_select_re_anchors_at_each_word() {
            // Successive `Select(w)` tile the line — "foo " then "bar " — instead
            // of growing from the origin like `Extend` does above.
            let mut editor = helix_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 4)));
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((4, 8)));
        }

        // --- `Extend` grows on every press (helix select `l` / `w` / `h`) ---
        //
        // These drive the editor rather than asserting the emitted event, which
        // is why they catch what the keybinding tests cannot: `Extend` resolved
        // its motion from the caret, a grapheme behind the head, so an exclusive
        // forward motion landed on the boundary the previous press had already
        // parked the head on and froze there.
        //
        // Every case presses more than once on purpose. At rest the caret and the
        // head grapheme coincide, so the first press is correct even when no
        // later one can move.

        fn helix_select_editor(buffer: &str) -> Editor {
            let mut editor = editor_with(buffer);
            editor.set_edit_mode(PromptEditMode::Helix(crate::PromptHelixMode::Select));
            editor
        }

        #[test]
        fn helix_extend_grapheme_forward_grows_on_every_press() {
            let mut editor = helix_select_editor("hello");
            editor.move_to_position(2, false);
            let l = EditCommand::Extend(MotionTarget::Grapheme(Direction::Forward));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((2, 3)));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((2, 4)));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((2, 5)));
        }

        #[test]
        fn helix_extend_word_forward_grows_on_every_press() {
            // Unlike `Select(w)`, which re-anchors and tiles, `Extend(w)` keeps
            // the anchor and sweeps whole words into one selection.
            let mut editor = helix_select_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 4)));
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 8)));
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 11)));
        }

        #[test]
        fn helix_extend_grapheme_backward_flips_the_anchor_then_grows() {
            // The backward path was already correct — for a backward range the
            // caret *is* the head, so it never had the origin split. Pinned so
            // the forward fix cannot regress it.
            let mut editor = helix_select_editor("hello");
            editor.move_to_position(2, false);
            let h = EditCommand::Extend(MotionTarget::Grapheme(Direction::Backward));
            editor.run_edit_command(&h);
            assert_eq!(editor.get_selection(), Some((1, 3)));
            editor.run_edit_command(&h);
            assert_eq!(editor.get_selection(), Some((0, 3)));
            // At the buffer start there is nowhere left to go.
            editor.run_edit_command(&h);
            assert_eq!(editor.get_selection(), Some((0, 3)));
        }

        #[test]
        fn helix_extend_hops_a_whole_multibyte_grapheme() {
            // "cafe\u{301}x" is c0 a1 f2 e+combining[3,6) x6 — the head must clear
            // the combining mark in one step rather than land inside it.
            let mut editor = helix_select_editor("cafe\u{301}x");
            editor.move_to_position(0, false);
            let l = EditCommand::Extend(MotionTarget::Grapheme(Direction::Forward));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((0, 1)));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((0, 2)));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((0, 3)));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((0, 6)));
        }

        // --- `gs` (goto first non-blank) ---

        #[test]
        fn helix_extend_line_start_non_blank_forward_covers_the_landing() {
            // From inside the indent `gs` travels forward, so the selection must
            // hold the 'f' it lands on. Extending via `Span` stopped at (0, 4).
            let mut editor = helix_select_editor("    foo");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Extend(MotionTarget::LineStartNonBlank));
            assert_eq!(editor.get_selection(), Some((0, 5)));
        }

        #[test]
        fn helix_extend_line_start_non_blank_backward_reaches_the_indent_end() {
            // Pinned separately: a backward range covers its target at the low
            // end, so this direction never widens.
            let mut editor = helix_select_editor("    foo");
            editor.move_to_position(6, false);
            editor.run_edit_command(&EditCommand::Extend(MotionTarget::LineStartNonBlank));
            assert_eq!(editor.get_selection(), Some((4, 7)));
        }

        #[test]
        fn helix_extend_line_start_non_blank_is_idempotent() {
            // The anchor governs the widening, not the caret, so repeated
            // presses must neither creep forward nor shrink back.
            let mut editor = helix_select_editor("    foo");
            editor.move_to_position(0, false);
            let gs = EditCommand::Extend(MotionTarget::LineStartNonBlank);
            editor.run_edit_command(&gs);
            assert_eq!(editor.get_selection(), Some((0, 5)));
            editor.run_edit_command(&gs);
            assert_eq!(editor.get_selection(), Some((0, 5)));
        }

        #[test]
        fn helix_move_line_start_non_blank_lands_on_the_first_non_blank() {
            // Normal mode collapses onto the target.
            let mut editor = helix_editor("    foo");
            editor.move_to_position(6, false);
            editor.run_edit_command(&EditCommand::Move(MotionTarget::LineStartNonBlank));
            assert_eq!(editor.insertion_point(), 4);
        }

        #[test]
        fn helix_move_line_start_non_blank_stays_on_a_blank_line() {
            // `LineBuffer::line_non_blank_start_index` settles for the
            // terminator, so lowering `gs` onto it would move here.
            let mut editor = helix_editor("   \nfoo");
            editor.move_to_position(1, false);
            editor.run_edit_command(&EditCommand::Move(MotionTarget::LineStartNonBlank));
            assert_eq!(editor.insertion_point(), 1);
        }

        // --- operations that keep the selection ---

        #[test]
        fn helix_yank_leaves_the_selection_standing() {
            // Helix yanks without collapsing, so the same span stays operable.
            let mut editor = helix_editor("abc def");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 4)), "setup");
            editor.run_edit_command(&EditCommand::CopySelection);
            assert_eq!(editor.get_selection(), Some((0, 4)));
            assert_eq!(editor.cut_buffer.get().0, "abc ");
        }

        #[test]
        fn helix_case_change_leaves_the_selection_standing() {
            let mut editor = helix_editor("abc def");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            editor.run_edit_command(&EditCommand::SwitchcaseSelection);
            assert_eq!(editor.get_buffer(), "ABC def");
            assert_eq!(editor.get_selection(), Some((0, 4)));
        }

        #[test]
        fn vi_yank_still_collapses_the_selection() {
            // The contrast that gives the two above their meaning. Not `None`:
            // under `Block` the collapsed point re-widens, so a dropped
            // selection still reads as a one-grapheme cursor.
            let mut editor = vi_editor("abc def", PromptViMode::Visual);
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            assert_eq!(
                editor.get_selection(),
                Some((0, 5)),
                "setup: vim's inclusive visual sweeps onto the `b`"
            );
            editor.run_edit_command(&EditCommand::CopySelection);
            assert_eq!(editor.get_selection(), Some((4, 5)));
        }

        // --- `Alt-d` (erase without yanking) ---

        /// The register is seeded with text the erase does *not* delete, so a
        /// `Cut` in its place would visibly overwrite it.
        #[test]
        fn helix_erase_selection_leaves_the_cut_buffer_alone() {
            let mut editor = helix_editor("abc def");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            editor.run_edit_command(&EditCommand::CopySelection);
            assert_eq!(editor.cut_buffer.get().0, "abc ", "setup");

            editor.move_to_position(4, false);
            editor.run_edit_command(&EditCommand::Select(MotionTarget::BufferEdge(
                Direction::Forward,
            )));
            editor.run_edit_command(&EditCommand::EraseSelection);
            assert_eq!(editor.get_buffer(), "abc ");
            assert_eq!(
                editor.cut_buffer.get().0,
                "abc ",
                "erase must not fill the register"
            );
        }

        #[test]
        fn helix_cut_selection_still_fills_the_cut_buffer() {
            // The contrast that gives the test above its meaning.
            let mut editor = helix_editor("abc def");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            editor.run_edit_command(&EditCommand::CopySelection);

            editor.move_to_position(4, false);
            editor.run_edit_command(&EditCommand::Select(MotionTarget::BufferEdge(
                Direction::Forward,
            )));
            editor.run_edit_command(&EditCommand::CutSelection {
                granularity: Granularity::CharWise,
            });
            assert_eq!(editor.get_buffer(), "abc ");
            assert_eq!(editor.cut_buffer.get().0, "def");
        }

        #[test]
        fn helix_erase_selection_takes_only_the_selection() {
            let mut editor = helix_editor("abc def");
            editor.move_to_position(0, false);
            // `w` selects "abc " as a small-word start motion.
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 4)), "setup");
            editor.run_edit_command(&EditCommand::EraseSelection);
            assert_eq!(editor.get_buffer(), "def");
        }

        // --- `x` (line selection) ---

        #[test]
        fn helix_select_line_snaps_out_to_the_whole_line() {
            // "ab\ncd\nef": line 2 is bytes 3..6, terminator included.
            let mut editor = helix_editor("ab\ncd\nef");
            editor.move_to_position(4, false);
            editor.run_edit_command(&EditCommand::SelectLine);
            assert_eq!(editor.get_selection(), Some((3, 6)));
        }

        #[test]
        fn helix_select_line_takes_one_more_line_on_repeat() {
            // The press that composition cannot reproduce: growing needs the
            // command to notice the selection already spans whole lines.
            let mut editor = helix_editor("ab\ncd\nef");
            editor.move_to_position(0, false);
            let x = EditCommand::SelectLine;
            editor.run_edit_command(&x);
            assert_eq!(editor.get_selection(), Some((0, 3)));
            editor.run_edit_command(&x);
            assert_eq!(editor.get_selection(), Some((0, 6)));
            editor.run_edit_command(&x);
            assert_eq!(editor.get_selection(), Some((0, 8)));
        }

        #[test]
        fn helix_select_line_stops_at_the_last_line() {
            // The final line is unterminated, so the buffer end is its edge and
            // a further press has nowhere to grow.
            let mut editor = helix_editor("ab\ncd");
            editor.move_to_position(4, false);
            let x = EditCommand::SelectLine;
            editor.run_edit_command(&x);
            assert_eq!(editor.get_selection(), Some((3, 5)));
            editor.run_edit_command(&x);
            assert_eq!(editor.get_selection(), Some((3, 5)));
        }

        #[test]
        fn helix_select_line_from_a_terminator_keeps_its_own_line() {
            // Helix rests *on* the terminator, so `x` there must select the line
            // that terminator ends, not the one after it.
            let mut editor = helix_editor("ab\ncd\nef");
            editor.move_to_position(2, false);
            editor.run_edit_command(&EditCommand::SelectLine);
            assert_eq!(editor.get_selection(), Some((0, 3)));
        }

        #[test]
        fn helix_select_line_covers_an_empty_line_whole() {
            // "ab\n\ncd": the blank line is just its terminator at 3.
            let mut editor = helix_editor("ab\n\ncd");
            editor.move_to_position(3, false);
            editor.run_edit_command(&EditCommand::SelectLine);
            assert_eq!(editor.get_selection(), Some((3, 4)));
        }

        /// `b` as a target: small-word start, backward.
        fn word_start_bwd() -> MotionTarget {
            MotionTarget::Word {
                kind: WordKind::Word,
                edge: WordEdge::Start,
                direction: Direction::Backward,
            }
        }

        /// `e` as a target: small-word end, forward.
        fn word_end_fwd() -> MotionTarget {
            MotionTarget::Word {
                kind: WordKind::Word,
                edge: WordEdge::End,
                direction: Direction::Forward,
            }
        }

        // --- every select motion, from an already-grown selection ---
        //
        // "foo bar baz" is f0 o1 o2 _3 b4 a5 r6 _7 b8 a9 z10, len 11.
        //
        // One `Extend(w)` first, so each case starts from (0, 4) rather than a
        // resting cursor: that is where the caret and the head diverge, and a
        // motion resolved from the wrong one shows up as a frozen selection.
        // Two presses each, since the first can succeed where the second cannot.

        #[rstest]
        #[case::word_start(word_start_fwd(), (0, 8), (0, 11))]
        #[case::word_end(word_end_fwd(), (0, 7), (0, 11))]
        #[case::line_end(MotionTarget::LineEdge(Direction::Forward), (0, 11), (0, 11))]
        #[case::buffer_end(MotionTarget::BufferEdge(Direction::Forward), (0, 11), (0, 11))]
        #[case::find_on(find('a', Direction::Forward, FindStop::On), (0, 6), (0, 10))]
        #[case::find_before(find('a', Direction::Forward, FindStop::Before), (0, 5), (0, 9))]
        fn helix_extend_forward_targets_keep_growing(
            #[case] target: MotionTarget,
            #[case] after_one: (usize, usize),
            #[case] after_two: (usize, usize),
        ) {
            let mut editor = helix_select_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 4)));
            editor.run_edit_command(&EditCommand::Extend(target));
            assert_eq!(editor.get_selection(), Some(after_one));
            editor.run_edit_command(&EditCommand::Extend(target));
            assert_eq!(editor.get_selection(), Some(after_two));
        }

        // --- backward targets that land on the anchor ---
        //
        // Each of these drives the head onto the anchor itself, so `extend_span`
        // writes an *empty* cursor and only the commit boundary's min-width-1
        // rule widens it back onto a grapheme. Pinned because that dependency is
        // invisible at the call site: drop the rest policy and these collapse to
        // a bare point rather than a helix cursor.

        #[rstest]
        #[case::word_start(word_start_bwd())]
        #[case::line_start(MotionTarget::LineEdge(Direction::Backward))]
        #[case::buffer_start(MotionTarget::BufferEdge(Direction::Backward))]
        fn helix_extend_backward_onto_the_anchor_stays_one_grapheme(#[case] target: MotionTarget) {
            let mut editor = helix_select_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            editor.run_edit_command(&EditCommand::Extend(target));
            assert_eq!(editor.get_selection(), Some((0, 1)));
        }

        // --- backward targets that cross the anchor ---
        //
        // Anchored at 4 and grown to 8 ("bar "), so a backward target has to pass
        // *through* the anchor. `flip_anchor` then hops the anchor to the far edge
        // of its grapheme (4 -> 5) to keep `b` covered, which is the one place the
        // block reversal rule is observable from the outside.

        #[rstest]
        #[case::line_start(MotionTarget::LineEdge(Direction::Backward), (5, 0))]
        #[case::buffer_start(MotionTarget::BufferEdge(Direction::Backward), (5, 0))]
        fn helix_extend_backward_across_the_anchor_flips_it(
            #[case] target: MotionTarget,
            #[case] expected: (usize, usize),
        ) {
            let mut editor = helix_select_editor("foo bar baz");
            editor.move_to_position(4, false);
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            assert_eq!(editor.line_buffer.cursor(), Cursor::new(4, 8));
            editor.run_edit_command(&EditCommand::Extend(target));
            let (anchor, head) = expected;
            assert_eq!(editor.line_buffer.cursor(), Cursor::new(anchor, head));
            // The anchor moved, but the grapheme it started on is still covered.
            assert_eq!(editor.get_selection(), Some((0, 5)));
        }

        #[test]
        fn helix_extend_backward_shrinks_without_crossing_the_anchor() {
            // The contrast with the flip cases above: `b` and `h` stop short of
            // the anchor, so it stays put and the selection only narrows.
            let mut editor = helix_select_editor("foo bar baz");
            editor.move_to_position(4, false);
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            editor.run_edit_command(&EditCommand::Extend(word_start_bwd()));
            assert_eq!(editor.line_buffer.cursor(), Cursor::new(4, 5));

            let mut editor = helix_select_editor("foo bar baz");
            editor.move_to_position(4, false);
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            // "bar " with the caret on the trailing space, thus one `h` walks it
            // onto `r` and the selection reads "bar". This pinned 6 back when the
            // backward rebuild moved the caret two cells (#1190).
            editor.run_edit_command(&EditCommand::Extend(MotionTarget::Grapheme(
                Direction::Backward,
            )));
            assert_eq!(editor.line_buffer.cursor(), Cursor::new(4, 7));
            assert_eq!(editor.get_selection(), Some((4, 7)));
        }

        // --- the caret rests on the resolved target (#1190) ---
        //
        // Every case starts from a selection left *forward* and wider than one
        // grapheme, since that is the only shape the two-cell step shows up in.
        // From the resting block the first press reverses the cursor, and a
        // backward cursor's caret is its head, thus the doubling cancels there.
        //
        // For a grapheme target that reads as one cell per press; for the word
        // and line targets it reads as landing on the target rather than one
        // past it. Both are the same invariant. The anchor is pinned alongside,
        // since a rebuild that got the caret right and the anchor wrong would
        // draw the wrong highlight.

        #[rstest]
        #[case::grapheme(MotionTarget::Grapheme(Direction::Backward), vec![4, 3, 2, 1, 0])]
        #[case::word_start(word_start_bwd(), vec![4, 0, 0])]
        #[case::line_start(MotionTarget::LineEdge(Direction::Backward), vec![0, 0])]
        fn helix_extend_backward_rests_the_caret_on_the_target(
            #[case] target: MotionTarget,
            #[case] carets: Vec<usize>,
        ) {
            let mut editor = helix_select_editor("abc de");
            editor.run_edit_command(&EditCommand::SelectAll);
            assert_eq!(editor.insertion_point(), 5);
            for expected in carets {
                editor.run_edit_command(&EditCommand::Extend(target));
                assert_eq!(editor.insertion_point(), expected);
                assert_eq!(
                    editor.get_selection(),
                    Some((0, expected + 1)),
                    "the anchor stays where `%` left it"
                );
            }
        }

        #[test]
        fn helix_extend_backward_still_flips_the_resting_block() {
            // The case that was already right, pinned so the backward rebuild
            // cannot regress it: the press reverses the cursor and keeps `e`
            // covered rather than shrinking to a point.
            let mut editor = helix_select_editor("abc de");
            editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
            assert_eq!(editor.line_buffer.cursor(), Cursor::new(5, 6));
            editor.run_edit_command(&EditCommand::Extend(MotionTarget::Grapheme(
                Direction::Backward,
            )));
            assert_eq!(editor.line_buffer.cursor(), Cursor::new(6, 4));
            assert_eq!(editor.insertion_point(), 4);
        }

        // --- the newline as a cell (helix `l` / `h`) ---
        //
        // "ab\ncd" is a0 b1 \n2 c3 d4.

        #[rstest]
        #[case(Direction::Forward, 1, (2, 3))]
        #[case(Direction::Backward, 3, (2, 3))]
        fn helix_grapheme_step_rests_on_the_newline(
            #[case] direction: Direction,
            #[case] from: usize,
            #[case] expected: (usize, usize),
        ) {
            let mut editor = helix_editor("ab\ncd");
            editor.line_buffer.set_cursor(Cursor::new(from, from + 1));
            editor.run_edit_command(&EditCommand::Move(MotionTarget::Grapheme(direction)));
            assert_eq!(editor.get_selection(), Some(expected));
        }

        #[test]
        fn helix_cut_on_the_newline_joins_the_lines() {
            let mut editor = helix_editor("ab\ncd");
            editor.line_buffer.set_cursor(Cursor::new(1, 2));
            editor.run_edit_command(&EditCommand::Move(MotionTarget::Grapheme(
                Direction::Forward,
            )));
            editor.run_edit_command(&EditCommand::CutSelection {
                granularity: Granularity::CharWise,
            });
            assert_eq!(editor.get_buffer(), "abcd");
        }

        // --- open line (`o` / `O`) ---
        //
        // "abc\ndef" is a0 b1 c2 \n3 d4 e5 f6; after either insert the buffer is
        // "abc\n\ndef", whose new empty line is the second `\n` at byte 4.

        #[rstest]
        #[case(EditCommand::InsertNewlineBelow, 1)]
        #[case(EditCommand::InsertNewlineAbove, 5)]
        fn open_line_lands_on_the_new_line_from_an_anchored_cursor(
            #[case] command: EditCommand,
            #[case] caret: usize,
        ) {
            // The helix regression: a resting block cursor is always anchored, and
            // the line-edge seek used to move only its head, so the stale anchor
            // pulled the caret back onto the original line.
            let mut editor = helix_editor("abc\ndef");
            editor.line_buffer.set_cursor(Cursor::new(caret, caret + 1));
            editor.run_edit_command(&command);
            assert_eq!(editor.get_buffer(), "abc\n\ndef");
            assert_eq!(editor.insertion_point(), 4);
        }

        #[rstest]
        #[case(EditCommand::InsertNewlineBelow, 1)]
        #[case(EditCommand::InsertNewlineAbove, 5)]
        fn open_line_then_opens_above_stack(#[case] open: EditCommand, #[case] caret: usize) {
            // Opening N lines means one seeking open plus N-1 opens *above* it:
            // only the first has a line edge to find. See the negative case below.
            let mut editor = helix_editor("abc\ndef");
            editor.line_buffer.set_cursor(Cursor::new(caret, caret + 1));
            editor.run_edit_command(&open);
            editor.run_edit_command(&EditCommand::InsertNewlineAbove);
            editor.run_edit_command(&EditCommand::InsertNewlineAbove);
            assert_eq!(editor.get_buffer(), "abc\n\n\n\ndef");
            assert_eq!(editor.insertion_point(), 4);
        }

        #[test]
        fn repeating_open_below_does_not_stack() {
            // The second seek finds no `\n` past the blank line just made, so it
            // appends at the buffer end rather than stacking.
            let mut editor = helix_editor("abc\ndef");
            editor.line_buffer.set_cursor(Cursor::new(1, 2));
            for _ in 0..3 {
                editor.run_edit_command(&EditCommand::InsertNewlineBelow);
            }
            assert_eq!(editor.get_buffer(), "abc\n\ndef\n\n");
        }

        #[test]
        fn helix_collapse_selection_forward_lands_after_it() {
            // The collapse lands as a point, but the Block rest policy widens it
            // back onto one grapheme — a helix caret is always a 1-wide cover, so
            // `a` rests *on* 'b' with the old selection gone.
            let mut editor = helix_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            editor.run_edit_command(&EditCommand::CollapseSelection(Direction::Forward));
            assert_eq!(editor.get_selection(), Some((4, 5)));
            assert_eq!(editor.insertion_point(), 4);
        }

        #[test]
        fn helix_collapse_selection_backward_lands_at_its_start() {
            let mut editor = helix_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            editor.run_edit_command(&EditCommand::CollapseSelection(Direction::Backward));
            assert_eq!(editor.get_selection(), Some((0, 1)));
            assert_eq!(editor.insertion_point(), 0);
        }

        #[test]
        fn helix_undo_re_widens_the_restored_caret() {
            // `undo()` replaces the whole LineBuffer, cursor included, so the
            // restored cursor is whatever the undo stack recorded — here the pre-cut
            // selection (0, 4). Nothing in the Undo arm normalizes it: the
            // unconditional `commit_cursor()` at the end of `run_edit_command` does,
            // via the Block rest policy. That is the guarantee under test — a command
            // that never mentions the cursor still cannot leave a helix caret
            // rendering as a bar.
            //
            // Note *where* it lands. Undo's `EditType` is not
            // `MoveCursor { select: true }`, so `run_edit_command` calls
            // `clear_selection`, which collapses to the caret — for a forward Block
            // selection that is the last covered grapheme's start (3, the space), not
            // the selection start. So `d` then `u` restores the text but parks the
            // caret at the end of it. Real helix re-highlights the restored selection
            // instead; pinned here so that deviation is visible rather than
            // rediscovered.
            let mut editor = helix_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            editor.run_edit_command(&EditCommand::CutSelection {
                granularity: Granularity::CharWise,
            });
            assert_eq!(editor.get_buffer(), "bar baz");

            editor.run_edit_command(&EditCommand::Undo);
            assert_eq!(editor.get_buffer(), "foo bar baz");
            // a 1-wide cover, not a bare point
            assert_eq!(editor.get_selection(), Some((3, 4)));
            assert_eq!(editor.insertion_point(), 3);
        }

        /// Helix `p`: insert at the selection's far edge, leaving the pasted text
        /// selected. The resting block covers the final `o`, so the far edge is 3.
        #[test]
        fn helix_paste_after_lands_past_the_selection_and_selects_it() {
            let mut editor = helix_editor("foo");
            editor.move_to_position(2, false);
            editor.commit_cursor();
            editor.cut_buffer.set("bar", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Forward,
                count: 1,
            });

            assert_eq!(editor.get_buffer(), "foobar");
            assert_eq!(editor.get_selection(), Some((3, 6)));
        }

        /// Helix `P`: the near edge instead, so the pasted text pushes the covered
        /// grapheme right rather than following it.
        #[test]
        fn helix_paste_before_lands_at_the_selection_start_and_selects_it() {
            let mut editor = helix_editor("foo");
            editor.move_to_position(2, false);
            editor.commit_cursor();
            editor.cut_buffer.set("bar", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Backward,
                count: 1,
            });

            assert_eq!(editor.get_buffer(), "fobaro");
            assert_eq!(editor.get_selection(), Some((2, 5)));
        }

        /// `3p` pastes three copies and selects *all* of them. This is the reason
        /// the count rides inside the command rather than repeating the event.
        #[test]
        fn helix_paste_count_selects_every_copy() {
            let mut editor = helix_editor("foo");
            editor.move_to_position(2, false);
            editor.commit_cursor();
            editor.cut_buffer.set("ab", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Forward,
                count: 3,
            });

            assert_eq!(editor.get_buffer(), "fooababab");
            assert_eq!(editor.get_selection(), Some((3, 9)));
        }

        /// Pasting nothing must not move the caret: the guard has to run *before*
        /// the cursor is written, or the block would shift one grapheme right for a
        /// paste that inserted no text.
        #[test]
        fn helix_paste_of_an_empty_cut_buffer_leaves_the_caret_put() {
            let mut editor = helix_editor("foobar");
            editor.move_to_position(1, false);
            editor.commit_cursor();
            let before = editor.get_selection();
            editor.cut_buffer.set("", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Forward,
                count: 1,
            });

            assert_eq!(editor.get_buffer(), "foobar");
            assert_eq!(editor.get_selection(), before);
        }

        /// `café` has `é` at [3,5), so a caret resting on it has a far edge of 5.
        /// Byte arithmetic that assumed one byte per grapheme would land mid-`é`.
        ///
        /// The pasted text is deliberately multibyte *and* more than one grapheme
        /// wide: with a single-grapheme payload, "selection covers what was pasted"
        /// and "1-wide block at the far end" are the same answer, so the assertion
        /// would hold even if the selection were being collapsed.
        #[test]
        fn helix_paste_does_not_split_a_multibyte_grapheme() {
            let mut editor = helix_editor("café");
            editor.move_to_position(3, false);
            editor.commit_cursor();
            editor.cut_buffer.set("éx", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Forward,
                count: 1,
            });

            assert_eq!(editor.get_buffer(), "cafééx");
            // 3 bytes of payload from the far edge of the first `é`
            assert_eq!(editor.get_selection(), Some((5, 8)));
        }
    }

    #[test]
    fn cut_word_forward_removes_range_and_yanks() {
        let mut editor = editor_with("foo bar baz");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: word_start_fwd(),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "bar baz");
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.cut_buffer.get().0, "foo ");
    }

    #[test]
    fn cut_word_backward_removes_preceding_word() {
        let mut editor = editor_with("foo bar");
        editor.move_to_position(7, false); // end of buffer
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Word {
                kind: WordKind::Word,
                edge: WordEdge::Start,
                direction: Direction::Backward,
            },
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "foo ");
        assert_eq!(editor.insertion_point(), 4); // cursor lands at the range start
        assert_eq!(editor.cut_buffer.get().0, "bar");
    }

    #[test]
    fn copy_word_forward_yanks_without_editing() {
        let mut editor = editor_with("foo bar");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Copy {
            target: word_start_fwd(),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "foo bar"); // buffer untouched
        assert_eq!(editor.insertion_point(), 0); // cursor untouched
        assert_eq!(editor.cut_buffer.get().0, "foo ");
    }

    #[test]
    fn erase_word_forward_deletes_without_touching_register() {
        let mut editor = editor_with("foo bar baz");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Erase(word_start_fwd()));
        assert_eq!(editor.get_buffer(), "bar baz");
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.cut_buffer.get().0, ""); // register left untouched
    }

    #[test]
    fn erase_find_forward_is_inclusive() {
        // op_end (inclusive forward find) must reach Erase through `operate`:
        // `dt`-style would stop short, but `Find { On }` eats through the 'b'.
        let mut editor = editor_with("foo bar baz");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Erase(find(
            'b',
            Direction::Forward,
            FindStop::On,
        )));
        assert_eq!(editor.get_buffer(), "ar baz"); // removed "foo b"
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.cut_buffer.get().0, ""); // register left untouched
    }

    #[test]
    fn erase_grapheme_backward_over_multibyte() {
        // backward span (origin > op_end) across a 2-byte grapheme.
        let mut editor = editor_with("café"); // 'é' is [3,5)
        editor.move_to_position(5, false);
        editor.run_edit_command(&EditCommand::Erase(MotionTarget::Grapheme(
            Direction::Backward,
        )));
        assert_eq!(editor.get_buffer(), "caf");
        assert_eq!(editor.insertion_point(), 3);
        assert_eq!(editor.cut_buffer.get().0, ""); // register left untouched
    }

    /// `e` as a target: small-word end, forward.
    fn word_end_fwd() -> MotionTarget {
        MotionTarget::Word {
            kind: WordKind::Word,
            edge: WordEdge::End,
            direction: Direction::Forward,
        }
    }

    #[test]
    fn move_word_end_landing_follows_caret_geometry() {
        // The same `Word{End}` target lands differently by caret geometry: a
        // block caret (vi normal) rests *on* the last grapheme; a bar caret
        // (emacs / default) rests on the word's trailing boundary one past it.
        let mut block = vi_editor("foo bar", PromptViMode::Normal);
        block.move_to_position(0, false);
        block.run_edit_command(&EditCommand::Move(word_end_fwd()));
        assert_eq!(block.insertion_point(), 2); // on the second 'o'

        let mut bar = editor_with("foo bar"); // default = emacs, Between
        bar.move_to_position(0, false);
        bar.run_edit_command(&EditCommand::Move(word_end_fwd()));
        assert_eq!(bar.insertion_point(), 3); // trailing boundary, past the 'o'
    }

    #[test]
    fn cut_word_end_is_inclusive_of_last_char() {
        // vi `de`: same target as `e`, but the operator *consumes* the char the
        // motion lands on — so `de` from the start of "foo" deletes all of "foo".
        let mut editor = editor_with("foo bar");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: word_end_fwd(),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), " bar");
        assert_eq!(editor.cut_buffer.get().0, "foo");
    }

    // --- emacs word-command lowering (legacy `*Word*` sugar) -------------
    //
    // The `MoveWord*`/`CutWord*`/`CopyWord*` commands now lower onto the
    // `MotionTarget` verb path with `WordKind::Unicode`. These pin the two
    // properties that lowering could silently break: the emacs `M-f` "rest
    // after the word" fork, and that emacs words stay UAX-29 (contractions /
    // punctuation kept whole) rather than drifting to the vi class-word rule.

    /// Differential guard: every word command must, at *every* cursor position,
    /// produce exactly what the legacy `LineBuffer::*_index` spec produces. The
    /// `*_index` methods are still present (deleted only in a later step), so
    /// this compares the live command against the pre-migration definition
    /// across a sweep of positions — catching the position-dependent skips that
    /// the hand-picked single-position tests above missed.
    #[test]
    #[allow(deprecated)] // still pins `MoveWordRightEnd` until it is removed
    fn word_commands_match_legacy_spec_at_every_position() {
        let buffers = [
            "foo bar baz",
            "foo.bar baz",    // punctuation kept whole by UAX-29
            "can't stop now", // contraction
            "café résumé",    // multibyte graphemes
            "  lead trail  ", // leading / trailing whitespace
            "a",
            "",
        ];
        for buf in buffers {
            for pos in (0..=buf.len()).filter(|p| buf.is_char_boundary(*p)) {
                // Each entry: the command under test, and the resolver
                // expression it must agree with in this (default = emacs, bar)
                // editor. Move commands compare the landing position; cut/copy
                // compare the resulting (buffer, register). `wb` resolves a word
                // boundary the same way the commands' plumbing does, so this pins
                // that the dispatch/operate wiring stays faithful to `locate_word`.
                fn wb(lb: &LineBuffer, kind: WordKind, edge: WordEdge, fwd: bool) -> usize {
                    use crate::core_editor::word;
                    let dir = if fwd {
                        Direction::Forward
                    } else {
                        Direction::Backward
                    };
                    word::locate_word(lb.get_buffer(), lb.insertion_point(), kind, edge, dir)
                }
                #[allow(clippy::type_complexity)]
                let moves: &[(EditCommand, fn(&LineBuffer) -> usize)] = &[
                    (EditCommand::MoveWordLeft { select: false }, |lb| {
                        wb(lb, WordKind::Unicode, WordEdge::Start, false)
                    }),
                    (EditCommand::MoveBigWordLeft { select: false }, |lb| {
                        wb(lb, WordKind::LongWord, WordEdge::Start, false)
                    }),
                    // bar caret: forward word-end rests on the trailing boundary
                    (EditCommand::MoveWordRight { select: false }, |lb| {
                        wb(lb, WordKind::Unicode, WordEdge::End, true)
                    }),
                    (EditCommand::MoveWordRightStart { select: false }, |lb| {
                        wb(lb, WordKind::Unicode, WordEdge::Start, true)
                    }),
                    (EditCommand::MoveBigWordRightStart { select: false }, |lb| {
                        wb(lb, WordKind::LongWord, WordEdge::Start, true)
                    }),
                    // the same target as MoveWordRight, see #766
                    (EditCommand::MoveWordRightEnd { select: false }, |lb| {
                        wb(lb, WordKind::Unicode, WordEdge::End, true)
                    }),
                    (EditCommand::MoveBigWordRightEnd { select: false }, |lb| {
                        wb(lb, WordKind::LongWord, WordEdge::End, true)
                    }),
                ];
                for (cmd, legacy) in moves {
                    let mut got = editor_with(buf);
                    got.move_to_position(pos, false);
                    got.run_edit_command(cmd);
                    let mut spec = editor_with(buf);
                    spec.move_to_position(pos, false);
                    let target = legacy(&spec.line_buffer);
                    assert_eq!(
                        got.insertion_point(),
                        target,
                        "{cmd:?} at pos {pos} of {buf:?}"
                    );
                }

                // Cut/Copy commands: legacy consumed `lo..hi`. Cut compares the
                // resulting (buffer, register); Copy leaves the buffer and only
                // fills the register.
                #[allow(clippy::type_complexity)]
                let ops: &[(
                    EditCommand,
                    EditCommand,
                    fn(&LineBuffer, usize) -> (usize, usize),
                )] = &[
                    (
                        EditCommand::CutWordLeft,
                        EditCommand::CopyWordLeft,
                        |lb, ip| (wb(lb, WordKind::Unicode, WordEdge::Start, false), ip),
                    ),
                    (
                        EditCommand::CutBigWordLeft,
                        EditCommand::CopyBigWordLeft,
                        |lb, ip| (wb(lb, WordKind::LongWord, WordEdge::Start, false), ip),
                    ),
                    (
                        EditCommand::CutWordRight,
                        EditCommand::CopyWordRight,
                        |lb, ip| (ip, wb(lb, WordKind::Unicode, WordEdge::End, true)),
                    ),
                    (
                        EditCommand::CutBigWordRight,
                        EditCommand::CopyBigWordRight,
                        |lb, ip| (ip, wb(lb, WordKind::LongWord, WordEdge::End, true)),
                    ),
                    (
                        EditCommand::CutWordRightToNext,
                        EditCommand::CopyWordRightToNext,
                        |lb, ip| (ip, wb(lb, WordKind::Unicode, WordEdge::Start, true)),
                    ),
                    (
                        EditCommand::CutBigWordRightToNext,
                        EditCommand::CopyBigWordRightToNext,
                        |lb, ip| (ip, wb(lb, WordKind::LongWord, WordEdge::Start, true)),
                    ),
                ];
                for (cut_cmd, copy_cmd, legacy) in ops {
                    // Cut
                    let mut got = editor_with(buf);
                    got.move_to_position(pos, false);
                    got.run_edit_command(cut_cmd);
                    let mut spec = editor_with(buf);
                    spec.move_to_position(pos, false);
                    let (lo, hi) = legacy(&spec.line_buffer, pos);
                    spec.cut_range(lo..hi);
                    let got_pair = (got.get_buffer().to_string(), got.cut_buffer.get().0);
                    let spec_pair = (spec.get_buffer().to_string(), spec.cut_buffer.get().0);
                    assert_eq!(got_pair, spec_pair, "{cut_cmd:?} at pos {pos} of {buf:?}");

                    // Copy: buffer untouched, register == legacy slice.
                    let mut got = editor_with(buf);
                    got.move_to_position(pos, false);
                    got.run_edit_command(copy_cmd);
                    assert_eq!(got.get_buffer(), buf, "{copy_cmd:?} touched buffer");
                    let expect = buf.get(lo..hi).unwrap_or("");
                    assert_eq!(
                        got.cut_buffer.get().0,
                        expect,
                        "{copy_cmd:?} at pos {pos} of {buf:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn move_word_right_rests_after_word_like_emacs_meta_f() {
        // emacs `M-f`: the bar lands *after* "foo" (byte 3), not *on* its last
        // char (byte 2, where a bare `e`/`Move(End)` would stop).
        let mut editor = editor_with("foo bar");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::MoveWordRight { select: false });
        assert_eq!(editor.insertion_point(), 3);
    }

    #[test]
    fn move_word_right_keeps_contraction_whole() {
        // UAX-29 keeps "can't" one word, so `M-f` skips past the apostrophe to
        // byte 5; a vi class-word would have stopped on the `'` at byte 3.
        let mut editor = editor_with("can't stop");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::MoveWordRight { select: false });
        assert_eq!(editor.insertion_point(), 5);
    }

    #[test]
    fn cut_word_right_consumes_whole_contraction() {
        // emacs `M-d` over "can't" removes the whole contraction (bytes 0..5),
        // leaving " stop" — a class-word `dw` would cut only "can" (0..3).
        let mut editor = editor_with("can't stop");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::CutWordRight);
        assert_eq!(editor.get_buffer(), " stop");
        assert_eq!(editor.cut_buffer.get().0, "can't");
    }

    #[test]
    fn move_word_right_with_select_extends_anchor() {
        // The `select` flag maps to Extend: anchor stays at the origin while the
        // head travels to the after-word rest position.
        let mut editor = editor_with("foo bar");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::MoveWordRight { select: true });
        assert_eq!(editor.insertion_point(), 3);
        assert_eq!(editor.get_selection(), Some((0, 3)));
    }

    // emacs forward-word completes the *current* word with no skip — the case a
    // vi-`e` verb path gets wrong. Pin the cursor-inside-word positions that the
    // word-start-only tests above can't see.

    #[test]
    fn move_word_right_from_midword_completes_current_word() {
        // `M-f` from byte 2 (between the o's of "foo") rests at 3 (after "foo"),
        // NOT 7 (which is where the vi-`e` skip would land).
        let mut editor = editor_with("foo bar");
        editor.move_to_position(2, false);
        editor.run_edit_command(&EditCommand::MoveWordRight { select: false });
        assert_eq!(editor.insertion_point(), 3);
    }

    #[test]
    fn cut_word_right_from_midword_consumes_rest_of_word() {
        // `M-d` from byte 2 in "foo bar" kills only "o" (the rest of "foo"),
        // leaving "fo bar" — a vi-`e` skip would have eaten "o bar".
        let mut editor = editor_with("foo bar");
        editor.move_to_position(2, false);
        editor.run_edit_command(&EditCommand::CutWordRight);
        assert_eq!(editor.get_buffer(), "fo bar");
        assert_eq!(editor.cut_buffer.get().0, "o");
    }

    #[test]
    fn cut_big_word_right_from_midword_consumes_rest_of_word() {
        let mut editor = editor_with("foo.bar baz");
        editor.move_to_position(2, false); // inside "foo.bar" (one big WORD)
        editor.run_edit_command(&EditCommand::CutBigWordRight);
        assert_eq!(editor.get_buffer(), "fo baz");
        assert_eq!(editor.cut_buffer.get().0, "o.bar");
    }

    // --- migration characterization -------------------------------------
    //
    // The new `MotionTarget` verbs must have the *same buffer effect* as the
    // dedicated commands they replace — the old command is the spec. These
    // assert `new == old` so they need no hand-computed vim semantics. They
    // pass on the pre-migration code, so they retroactively prove C1's `0`/`$`
    // re-lowering was behavior-preserving and *gate* C2's `f`/`t` re-lowering:
    // they must stay green after the motions emit `Cut/Move(Find)`.

    /// Run `cmd` on `buffer` from `cursor`; return (buffer, cursor, cut text).
    fn outcome(
        buffer: &str,
        cursor: usize,
        cmd: &EditCommand,
    ) -> (String, usize, Option<(usize, usize)>, String) {
        let mut editor = editor_with(buffer);
        editor.move_to_position(cursor, false);
        editor.run_edit_command(cmd);
        (
            editor.get_buffer().to_string(),
            editor.insertion_point(),
            editor.get_selection(),
            editor.cut_buffer.get().0,
        )
    }

    /// Assert two commands have identical effect from the same starting point.
    fn equivalent(buffer: &str, cursor: usize, new: &EditCommand, old: &EditCommand) {
        assert_eq!(outcome(buffer, cursor, new), outcome(buffer, cursor, old));
    }

    fn find(ch: char, direction: Direction, stop: FindStop) -> MotionTarget {
        MotionTarget::Find {
            ch,
            direction,
            stop,
        }
    }

    // C1 backfill: `0`/`$` line edges vs the dedicated line cut/copy commands.

    #[test]
    fn cut_line_edge_matches_dedicated_line_cuts() {
        // `d$` and `d0` on a single line.
        equivalent(
            "foo bar",
            2,
            &EditCommand::Cut {
                target: MotionTarget::LineEdge(Direction::Forward),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutToLineEnd,
        );
        equivalent(
            "foo bar",
            4,
            &EditCommand::Cut {
                target: MotionTarget::LineEdge(Direction::Backward),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutFromLineStart,
        );
    }

    #[test]
    fn copy_line_edge_matches_dedicated_line_copies() {
        equivalent(
            "foo bar",
            2,
            &EditCommand::Copy {
                target: MotionTarget::LineEdge(Direction::Forward),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CopyToLineEnd,
        );
        equivalent(
            "foo bar",
            4,
            &EditCommand::Copy {
                target: MotionTarget::LineEdge(Direction::Backward),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CopyFromLineStart,
        );
    }

    #[test]
    fn cut_line_edge_forward_stops_at_newline() {
        // The riskiest C1 claim: on a multiline buffer `d$` must cut only to the
        // `\n`, matching `CutToLineEnd` — not run to the buffer end.
        equivalent(
            "ab\ncd",
            0,
            &EditCommand::Cut {
                target: MotionTarget::LineEdge(Direction::Forward),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutToLineEnd,
        );
        let (buffer, cursor, _selection, cut) = outcome(
            "ab\ncd",
            0,
            &EditCommand::Cut {
                target: MotionTarget::LineEdge(Direction::Forward),
                granularity: Granularity::CharWise,
            },
        );
        assert_eq!(buffer, "\ncd");
        assert_eq!(cursor, 0);
        assert_eq!(cut, "ab");
    }

    // C3 gate: `gg`/`G` (BufferEdge) vs the dedicated MoveToStart/MoveToEnd.
    // BufferEdge ignores line breaks — it goes to the buffer edge, not a line
    // edge — so these also confirm the multiline behavior.

    #[test]
    fn move_buffer_edge_matches_move_to_start_end() {
        equivalent(
            "foo bar",
            3,
            &EditCommand::Move(MotionTarget::BufferEdge(Direction::Backward)),
            &EditCommand::MoveToStart { select: false },
        );
        equivalent(
            "foo bar",
            3,
            &EditCommand::Move(MotionTarget::BufferEdge(Direction::Forward)),
            &EditCommand::MoveToEnd { select: false },
        );
    }

    #[test]
    fn extend_buffer_edge_matches_move_to_start_end_selecting() {
        // visual `gg`/`G` — the selection must match too (now compared by `outcome`)
        equivalent(
            "foo bar",
            3,
            &EditCommand::Extend(MotionTarget::BufferEdge(Direction::Backward)),
            &EditCommand::MoveToStart { select: true },
        );
        equivalent(
            "foo bar",
            3,
            &EditCommand::Extend(MotionTarget::BufferEdge(Direction::Forward)),
            &EditCommand::MoveToEnd { select: true },
        );
    }

    #[test]
    fn buffer_edge_spans_lines() {
        // from the second line, `gg` lands at buffer start (not the line start)
        // and `G` at buffer end.
        equivalent(
            "ab\ncd",
            4,
            &EditCommand::Move(MotionTarget::BufferEdge(Direction::Backward)),
            &EditCommand::MoveToStart { select: false },
        );
        equivalent(
            "ab\ncd",
            0,
            &EditCommand::Move(MotionTarget::BufferEdge(Direction::Forward)),
            &EditCommand::MoveToEnd { select: false },
        );
    }

    // C2 gate: `f`/`t`/`F`/`T` (Find) vs the dedicated char-search commands.

    #[test]
    fn cut_find_forward_on_matches_cut_right_until() {
        // df b
        equivalent(
            "foo bar baz",
            0,
            &EditCommand::Cut {
                target: find('b', Direction::Forward, FindStop::On),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutRightUntil('b'),
        );
    }

    #[test]
    fn cut_find_forward_before_matches_cut_right_before() {
        // dt b
        equivalent(
            "foo bar baz",
            0,
            &EditCommand::Cut {
                target: find('b', Direction::Forward, FindStop::Before),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutRightBefore('b'),
        );
    }

    #[test]
    fn cut_find_backward_on_matches_cut_left_until() {
        // dF o (cursor at end of buffer)
        equivalent(
            "foo bar baz",
            11,
            &EditCommand::Cut {
                target: find('o', Direction::Backward, FindStop::On),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutLeftUntil('o'),
        );
    }

    #[test]
    fn cut_find_backward_before_matches_cut_left_before() {
        // dT o
        equivalent(
            "foo bar baz",
            11,
            &EditCommand::Cut {
                target: find('o', Direction::Backward, FindStop::Before),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutLeftBefore('o'),
        );
    }

    #[test]
    fn cut_find_absent_char_is_noop() {
        equivalent(
            "foo bar",
            0,
            &EditCommand::Cut {
                target: find('z', Direction::Forward, FindStop::On),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutRightUntil('z'),
        );
    }

    #[test]
    fn copy_find_forward_matches_copy_right_until() {
        equivalent(
            "foo bar baz",
            0,
            &EditCommand::Copy {
                target: find('b', Direction::Forward, FindStop::On),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CopyRightUntil('b'),
        );
    }

    #[test]
    fn move_find_forward_matches_move_right_until() {
        // Guards the `f`-vs-`;` two-path divergence: bare `f` (which will emit
        // `Move(Find)`) must land where the replay path `;` lands — and `;`
        // keeps using `MoveRightUntil`.
        equivalent(
            "foo bar baz",
            0,
            &EditCommand::Move(find('b', Direction::Forward, FindStop::On)),
            &EditCommand::MoveRightUntil {
                c: 'b',
                select: false,
            },
        );
    }

    // The remaining three `Move` corners gate C2(b): `;`/`,` replay re-emits
    // `Move(stored Find)`, and `,` reverses the stored direction. Proving each
    // `Move(Find{..})` matches the dedicated `Move*Until`/`Move*Before` it
    // replaces means the replay migration preserves where the cursor lands —
    // including the reversed (`,`) direction.

    #[test]
    fn move_find_forward_before_matches_move_right_before() {
        // bare `;` after `t`
        equivalent(
            "foo bar baz",
            0,
            &EditCommand::Move(find('b', Direction::Forward, FindStop::Before)),
            &EditCommand::MoveRightBefore {
                c: 'b',
                select: false,
            },
        );
    }

    #[test]
    fn move_find_backward_on_matches_move_left_until() {
        // bare `;` after `F`, and the `,`-reverse of `f`
        equivalent(
            "foo bar baz",
            11,
            &EditCommand::Move(find('o', Direction::Backward, FindStop::On)),
            &EditCommand::MoveLeftUntil {
                c: 'o',
                select: false,
            },
        );
    }

    #[test]
    fn move_find_backward_before_matches_move_left_before() {
        // bare `;` after `T`, and the `,`-reverse of `t`
        equivalent(
            "foo bar baz",
            11,
            &EditCommand::Move(find('o', Direction::Backward, FindStop::Before)),
            &EditCommand::MoveLeftBefore {
                c: 'o',
                select: false,
            },
        );
    }

    #[cfg(feature = "multicursor")]
    mod multicursor_tests {
        use super::*;
        use crate::core_editor::cursor_set::CursorSet;
        use crate::prompt::PromptHelixMode;
        use pretty_assertions::assert_eq;

        fn multi_editor(buf: &str, mode: PromptEditMode, cursors: &[Cursor]) -> Editor {
            let mut ed = editor_with(buf);
            ed.set_edit_mode(mode);
            assert!(!cursors.is_empty());
            ed.line_buffer.set_cursor(cursors[0]);
            for &c in &cursors[1..] {
                ed.line_buffer.cursors_mut().insert_or_merge(c);
            }
            ed.commit_cursor();
            ed.update_undo_state(UndoBehavior::CreateUndoPoint);
            ed
        }

        fn cursors_of(ed: &Editor) -> Vec<Cursor> {
            ed.line_buffer.cursors().cursors().to_vec()
        }

        #[test]
        fn commit_cursor_and_clear_selection_across_rest_policies() {
            // Between (Emacs): point cursors allowed at EOL and buffer end.
            let mut ed = multi_editor(
                "ab\ncd",
                PromptEditMode::Emacs,
                &[Cursor::new(0, 2), Cursor::new(3, 5)],
            );
            assert_eq!(cursors_of(&ed), vec![Cursor::new(0, 2), Cursor::new(3, 5)]);
            ed.clear_selection();
            assert_eq!(cursors_of(&ed), vec![Cursor::point(2), Cursor::point(5)]);

            // OnGrapheme (Vi normal): pulls EOL/buffer-end cursors back onto last grapheme
            // and merges colliding cursors.
            let ed = multi_editor(
                "ab\ncd",
                PromptEditMode::Vi(PromptViMode::Normal),
                &[Cursor::point(1), Cursor::point(2), Cursor::point(5)],
            );
            // Both 1 and 2 settle to 1 (merging); 5 settles to 4.
            assert_eq!(cursors_of(&ed), vec![Cursor::point(1), Cursor::point(4)]);

            // Block (Vi visual): widens points to 1 grapheme off terminators.
            let mut ed = multi_editor(
                "ab\ncd",
                PromptEditMode::Vi(PromptViMode::Visual),
                &[Cursor::point(0), Cursor::point(3)],
            );
            assert_eq!(cursors_of(&ed), vec![Cursor::new(0, 1), Cursor::new(3, 4)]);
            ed.clear_selection();
            ed.commit_cursor();
            assert_eq!(cursors_of(&ed), vec![Cursor::new(0, 1), Cursor::new(3, 4)]);

            // BlockOverNewline (Helix normal): allows resting on `\n`.
            let ed = multi_editor(
                "ab\ncd",
                PromptEditMode::Helix(PromptHelixMode::Normal),
                &[Cursor::point(2), Cursor::point(4)],
            );
            assert_eq!(cursors_of(&ed), vec![Cursor::new(2, 3), Cursor::new(4, 5)]);
        }

        #[test]
        fn motions_selections_and_secondary_cursor_change_detection() {
            // Secondary cursor moves while primary is clamped at start -> Applied.
            let mut ed = multi_editor(
                "foo bar",
                PromptEditMode::Emacs,
                &[Cursor::point(0), Cursor::point(4)],
            );
            let status = ed.run_edit_command(&EditCommand::MoveLeft { select: false });
            assert_eq!(status, EditCommandStatus::Applied);
            assert_eq!(cursors_of(&ed), vec![Cursor::point(0), Cursor::point(3)]);

            // MoveRightUntil, Select, Extend, SwapCursorAndAnchor, CollapseSelection.
            let mut ed = multi_editor(
                "a1x b2x",
                PromptEditMode::Helix(PromptHelixMode::Normal),
                &[Cursor::point(0), Cursor::point(4)],
            );
            ed.run_edit_command(&EditCommand::MoveRightUntil {
                c: 'x',
                select: true,
            });
            assert_eq!(cursors_of(&ed), vec![Cursor::new(0, 3), Cursor::new(4, 7)]);

            ed.run_edit_command(&EditCommand::SwapCursorAndAnchor);
            assert_eq!(cursors_of(&ed), vec![Cursor::new(3, 0), Cursor::new(7, 4)]);

            ed.run_edit_command(&EditCommand::CollapseSelection(Direction::Forward));
            assert_eq!(cursors_of(&ed), vec![Cursor::new(3, 4), Cursor::new(6, 7)]);

            // SelectLine on two separate lines.
            let mut ed = multi_editor(
                "one\ntwo\nthree",
                PromptEditMode::Helix(PromptHelixMode::Normal),
                &[Cursor::point(1), Cursor::point(9)],
            );
            ed.run_edit_command(&EditCommand::SelectLine);
            assert_eq!(cursors_of(&ed), vec![Cursor::new(0, 4), Cursor::new(8, 13)]);

            // MoveLineDown / MoveLineUp.
            let mut ed = multi_editor(
                "ab\ncd\nef",
                PromptEditMode::Emacs,
                &[Cursor::point(1), Cursor::point(4)],
            );
            ed.run_edit_command(&EditCommand::MoveLineDown { select: false });
            assert_eq!(cursors_of(&ed), vec![Cursor::point(4), Cursor::point(7)]);
            ed.run_edit_command(&EditCommand::MoveLineUp { select: false });
            assert_eq!(cursors_of(&ed), vec![Cursor::point(1), Cursor::point(4)]);
        }

        #[test]
        fn operators_charwise_and_linewise_with_coalescing() {
            // CharWise Cut of words at two cursors -> populates per-cursor entries.
            let mut ed = multi_editor(
                "alpha beta gamma",
                PromptEditMode::Emacs,
                &[Cursor::point(0), Cursor::point(11)],
            );
            ed.run_edit_command(&EditCommand::CutWordRight);
            assert_eq!(ed.get_buffer(), " beta ");
            assert_eq!(
                ed.cut_buffer.get_entries(),
                (
                    vec!["alpha".to_owned(), "gamma".to_owned()],
                    Granularity::CharWise
                )
            );

            // LineWise Cut with two cursors on the SAME line coalesces cleanly.
            let mut ed = multi_editor(
                "first line\nsecond line\nthird line",
                PromptEditMode::Vi(PromptViMode::Normal),
                &[Cursor::point(1), Cursor::point(6)],
            );
            ed.run_edit_command(&EditCommand::Cut {
                target: MotionTarget::LineEdge(Direction::Forward),
                granularity: Granularity::LineWise,
            });
            assert_eq!(ed.get_buffer(), "second line\nthird line");
            assert_eq!(cursors_of(&ed), vec![Cursor::point(0)]);

            // LineWise Change on two distinct lines leaves both lines blank.
            let mut ed = multi_editor(
                "one\ntwo\nthree",
                PromptEditMode::Vi(PromptViMode::Normal),
                &[Cursor::point(0), Cursor::point(8)],
            );
            ed.run_edit_command(&EditCommand::Change {
                target: MotionTarget::LineEdge(Direction::Forward),
                granularity: Granularity::LineWise,
            });
            assert_eq!(ed.get_buffer(), "\ntwo\n");
            assert_eq!(cursors_of(&ed), vec![Cursor::point(0), Cursor::point(5)]);

            // Erase selection does not clobber clipboard.
            let mut ed = multi_editor(
                "foo bar",
                PromptEditMode::Emacs,
                &[Cursor::new(0, 3), Cursor::new(4, 7)],
            );
            ed.cut_buffer.set("keep", Granularity::CharWise);
            ed.run_edit_command(&EditCommand::EraseSelection);
            assert_eq!(ed.get_buffer(), " ");
            assert_eq!(ed.cut_buffer.get().0, "keep");
        }

        #[test]
        fn per_cursor_clipboard_paste_modes() {
            // 1. N-to-N 1-to-1 paste.
            let mut ed = multi_editor(
                "foo bar",
                PromptEditMode::Emacs,
                &[Cursor::new(0, 3), Cursor::new(4, 7)],
            );
            assert_eq!(
                ed.run_edit_command(&EditCommand::CopySelection),
                EditCommandStatus::Applied
            );
            assert_eq!(
                ed.cut_buffer.get_entries(),
                (
                    vec!["foo".to_owned(), "bar".to_owned()],
                    Granularity::CharWise
                )
            );
            // Move cursors to end of each word and paste 1-to-1.
            ed.line_buffer.cursors_mut().collapse_to_primary();
            ed.line_buffer.set_cursor(Cursor::point(3));
            ed.line_buffer
                .cursors_mut()
                .insert_or_merge(Cursor::point(7));
            ed.run_edit_command(&EditCommand::PasteCutBufferBefore);
            assert_eq!(ed.get_buffer(), "foofoo barbar");

            // 2. N-to-1 joined fallback paste.
            let mut ed = multi_editor("[]", PromptEditMode::Emacs, &[Cursor::point(1)]);
            ed.cut_buffer.set_entries(
                vec!["one".to_owned(), "two".to_owned()],
                Granularity::CharWise,
            );
            ed.run_edit_command(&EditCommand::PasteCutBufferBefore);
            assert_eq!(ed.get_buffer(), "[one\ntwo]");

            // 3. 1-to-N broadcast paste.
            let mut ed = multi_editor(
                "() ()",
                PromptEditMode::Emacs,
                &[Cursor::point(1), Cursor::point(4)],
            );
            ed.cut_buffer.set("X", Granularity::CharWise);
            ed.run_edit_command(&EditCommand::PasteCutBufferBefore);
            assert_eq!(ed.get_buffer(), "(X) (X)");

            // 4. Linewise paste above (before) and below (after) at two cursors.
            let mut ed = multi_editor(
                "a\nb",
                PromptEditMode::Vi(PromptViMode::Normal),
                &[Cursor::point(0), Cursor::point(2)],
            );
            ed.cut_buffer.set_entries(
                vec!["X\n".to_owned(), "Y\n".to_owned()],
                Granularity::LineWise,
            );
            ed.run_edit_command(&EditCommand::PasteCutBufferBefore);
            assert_eq!(ed.get_buffer(), "X\na\nY\nb");

            let mut ed = multi_editor(
                "a\nb",
                PromptEditMode::Vi(PromptViMode::Normal),
                &[Cursor::point(0), Cursor::point(2)],
            );
            ed.cut_buffer.set_entries(
                vec!["X\n".to_owned(), "Y\n".to_owned()],
                Granularity::LineWise,
            );
            ed.run_edit_command(&EditCommand::PasteCutBufferAfter);
            assert_eq!(ed.get_buffer(), "a\nX\nb\nY");

            // 5. PasteAtSelectionEdge with 1-to-1 entries selects each pasted span.
            let mut ed = multi_editor(
                "ab cd",
                PromptEditMode::Helix(PromptHelixMode::Normal),
                &[Cursor::new(0, 2), Cursor::new(3, 5)],
            );
            ed.cut_buffer
                .set_entries(vec!["1".to_owned(), "2".to_owned()], Granularity::CharWise);
            ed.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Forward,
                count: 2,
            });
            assert_eq!(ed.get_buffer(), "ab11 cd22");
            assert_eq!(cursors_of(&ed), vec![Cursor::new(2, 4), Cursor::new(7, 9)]);
        }

        #[test]
        fn direct_edits_across_all_cursors() {
            // Mixed point + selection backspace.
            let mut ed = multi_editor(
                "abcd efgh",
                PromptEditMode::Emacs,
                &[Cursor::point(2), Cursor::new(5, 8)],
            );
            ed.run_edit_command(&EditCommand::Backspace);
            assert_eq!(ed.get_buffer(), "acd h");
            assert_eq!(cursors_of(&ed), vec![Cursor::point(1), Cursor::point(4)]);

            // ReplaceChar across two cursors (one selection, one point).
            let mut ed = multi_editor(
                "abc def",
                PromptEditMode::Vi(PromptViMode::Normal),
                &[Cursor::new(0, 2), Cursor::point(4)],
            );
            ed.run_edit_command(&EditCommand::ReplaceChar('z'));
            assert_eq!(ed.get_buffer(), "zzc zef");

            // UppercaseSelection preserving direction.
            let mut ed = multi_editor(
                "foo bar",
                PromptEditMode::Helix(PromptHelixMode::Normal),
                &[Cursor::new(0, 3), Cursor::new(7, 4)],
            );
            ed.run_edit_command(&EditCommand::UppercaseSelection);
            assert_eq!(ed.get_buffer(), "FOO BAR");
            assert_eq!(cursors_of(&ed), vec![Cursor::new(0, 3), Cursor::new(7, 4)]);

            // InsertNewlineBelow on two lines.
            let mut ed = multi_editor(
                "aa\nbb",
                PromptEditMode::Emacs,
                &[Cursor::point(1), Cursor::point(4)],
            );
            ed.run_edit_command(&EditCommand::InsertNewlineBelow);
            assert_eq!(ed.get_buffer(), "aa\n\nbb\n");
        }

        #[test]
        fn text_objects_and_surround_across_all_cursors() {
            // SelectTextObject inner parens on two separate pairs.
            let mut ed = multi_editor(
                "(foo) (bar)",
                PromptEditMode::Helix(PromptHelixMode::Normal),
                &[Cursor::point(2), Cursor::point(8)],
            );
            ed.run_edit_command(&EditCommand::SelectTextObject(TextObject {
                scope: TextObjectScope::Inner,
                object_type: TextObjectType::Brackets(TextObjectBracket::Parenthesis),
                check_next: false,
            }));
            assert_eq!(cursors_of(&ed), vec![Cursor::new(1, 4), Cursor::new(7, 10)]);

            // AddTextObject wraps both selections and preserves spans.
            ed.run_edit_command(&EditCommand::AddTextObject {
                text_object: TextObjectType::Quotes(TextObjectQuote::DoubleQuote),
            });
            assert_eq!(ed.get_buffer(), "(\"foo\") (\"bar\")");
            assert_eq!(
                cursors_of(&ed),
                vec![Cursor::new(2, 5), Cursor::new(10, 13)]
            );

            // ReplaceTextObject replaces quotes with brackets on both pairs.
            ed.run_edit_command(&EditCommand::ReplaceTextObject {
                old: TextObjectType::Quotes(TextObjectQuote::DoubleQuote),
                new: TextObjectType::Brackets(TextObjectBracket::SquareBracket),
            });
            assert_eq!(ed.get_buffer(), "([foo]) ([bar])");
            assert_eq!(
                cursors_of(&ed),
                vec![Cursor::new(2, 5), Cursor::new(10, 13)]
            );

            // RemoveTextObject removes brackets on both pairs.
            ed.run_edit_command(&EditCommand::RemoveTextObject {
                text_object: TextObjectType::Brackets(TextObjectBracket::SquareBracket),
            });
            assert_eq!(ed.get_buffer(), "(foo) (bar)");
            assert_eq!(cursors_of(&ed), vec![Cursor::new(1, 4), Cursor::new(7, 10)]);

            // CutTextObject on nested pairs (cursor 0 in inner, cursor 1 in outer) coalesces safely.
            let mut ed = multi_editor(
                "(a (b) c)",
                PromptEditMode::Emacs,
                &[Cursor::point(4), Cursor::point(7)],
            );
            ed.run_edit_command(&EditCommand::CutTextObject {
                text_object: TextObject {
                    scope: TextObjectScope::Inner,
                    object_type: TextObjectType::Brackets(TextObjectBracket::Parenthesis),
                    check_next: false,
                },
            });
            assert_eq!(ed.get_buffer(), "()");
            assert_eq!(cursors_of(&ed), vec![Cursor::point(1)]);
        }

        #[test]
        fn undo_redo_restores_all_cursors() {
            let mut ed = multi_editor(
                "foo bar",
                PromptEditMode::Emacs,
                &[Cursor::point(0), Cursor::point(4)],
            );
            ed.run_edit_command(&EditCommand::InsertString("!".into()));
            assert_eq!(ed.get_buffer(), "!foo !bar");
            assert_eq!(cursors_of(&ed), vec![Cursor::point(1), Cursor::point(6)]);

            ed.run_edit_command(&EditCommand::Undo);
            assert_eq!(ed.get_buffer(), "foo bar");
            assert_eq!(cursors_of(&ed), vec![Cursor::point(0), Cursor::point(4)]);

            ed.run_edit_command(&EditCommand::Redo);
            assert_eq!(ed.get_buffer(), "!foo !bar");
            assert_eq!(cursors_of(&ed), vec![Cursor::point(1), Cursor::point(6)]);
        }

        #[test]
        fn copy_cursor_to_line_forward_backward_and_inapplicable() {
            let mut ed = multi_editor("foo\nbar\nbaz", PromptEditMode::Emacs, &[Cursor::new(0, 3)]);
            assert_eq!(
                ed.run_edit_command(&EditCommand::CopyCursorToLine(Direction::Backward)),
                EditCommandStatus::Inapplicable
            );
            assert_eq!(
                ed.run_edit_command(&EditCommand::CopyCursorToLine(Direction::Forward)),
                EditCommandStatus::Applied
            );
            assert_eq!(cursors_of(&ed), vec![Cursor::new(0, 3), Cursor::new(4, 7)]);
            assert_eq!(ed.line_buffer.cursors().primary_index(), 1);

            // Second copy duplicates onto line 3 and advances primary.
            assert_eq!(
                ed.run_edit_command(&EditCommand::CopyCursorToLine(Direction::Forward)),
                EditCommandStatus::Applied
            );
            assert_eq!(
                cursors_of(&ed),
                vec![Cursor::new(0, 3), Cursor::new(4, 7), Cursor::new(8, 11)]
            );
            assert_eq!(ed.line_buffer.cursors().primary_index(), 2);

            // Already covering all lines -> Inapplicable.
            assert_eq!(
                ed.run_edit_command(&EditCommand::CopyCursorToLine(Direction::Forward)),
                EditCommandStatus::Inapplicable
            );
        }

        #[test]
        fn keep_remove_and_rotate_primary_cursor() {
            let mut ed = multi_editor(
                "aa bb cc",
                PromptEditMode::Emacs,
                &[Cursor::new(0, 2), Cursor::new(3, 5), Cursor::new(6, 8)],
            );
            assert_eq!(ed.line_buffer.cursors().primary_index(), 0);

            assert_eq!(
                ed.run_edit_command(&EditCommand::RotatePrimaryCursor(Direction::Forward)),
                EditCommandStatus::Applied
            );
            assert_eq!(ed.line_buffer.cursors().primary_index(), 1);

            assert_eq!(
                ed.run_edit_command(&EditCommand::RotatePrimaryCursor(Direction::Backward)),
                EditCommandStatus::Applied
            );
            assert_eq!(ed.line_buffer.cursors().primary_index(), 0);

            assert_eq!(
                ed.run_edit_command(&EditCommand::RotatePrimaryCursor(Direction::Backward)),
                EditCommandStatus::Applied
            );
            assert_eq!(ed.line_buffer.cursors().primary_index(), 2);

            assert_eq!(
                ed.run_edit_command(&EditCommand::RemovePrimaryCursor),
                EditCommandStatus::Applied
            );
            assert_eq!(cursors_of(&ed), vec![Cursor::new(0, 2), Cursor::new(3, 5)]);
            assert_eq!(ed.line_buffer.cursors().primary_index(), 1);

            assert_eq!(
                ed.run_edit_command(&EditCommand::KeepPrimaryCursor),
                EditCommandStatus::Applied
            );
            assert_eq!(cursors_of(&ed), vec![Cursor::new(3, 5)]);
            assert_eq!(ed.line_buffer.cursors().primary_index(), 0);

            // Single cursor: all three are Inapplicable.
            assert_eq!(
                ed.run_edit_command(&EditCommand::KeepPrimaryCursor),
                EditCommandStatus::Inapplicable
            );
            assert_eq!(
                ed.run_edit_command(&EditCommand::RemovePrimaryCursor),
                EditCommandStatus::Inapplicable
            );
            assert_eq!(
                ed.run_edit_command(&EditCommand::RotatePrimaryCursor(Direction::Forward)),
                EditCommandStatus::Inapplicable
            );
        }

        #[test]
        fn split_selection_on_newlines_lf_crlf_and_trailing_newline() {
            // LF with trailing newline omitted (Helix Alt-s) + backward direction preserved.
            let mut ed = multi_editor("foo\nbar\n", PromptEditMode::Emacs, &[Cursor::new(8, 0)]);
            assert_eq!(
                ed.run_edit_command(&EditCommand::SplitSelectionOnNewlines),
                EditCommandStatus::Applied
            );
            assert_eq!(cursors_of(&ed), vec![Cursor::new(3, 0), Cursor::new(7, 4)]);
            assert_eq!(ed.line_buffer.cursors().primary_index(), 0);

            // Single-line selection -> Inapplicable.
            assert_eq!(
                ed.run_edit_command(&EditCommand::SplitSelectionOnNewlines),
                EditCommandStatus::Inapplicable
            );

            // CRLF with empty middle line.
            let mut ed_crlf =
                multi_editor("aa\r\n\r\nbb", PromptEditMode::Emacs, &[Cursor::new(0, 8)]);
            assert_eq!(
                ed_crlf.run_edit_command(&EditCommand::SplitSelectionOnNewlines),
                EditCommandStatus::Applied
            );
            assert_eq!(
                cursors_of(&ed_crlf),
                vec![Cursor::new(0, 2), Cursor::point(4), Cursor::new(6, 8)]
            );
        }

        #[test]
        fn trim_selection_whitespace_handles_mixed_and_all_whitespace() {
            let mut ed = multi_editor(
                "  foo  \t   \t bar ",
                PromptEditMode::Emacs,
                &[Cursor::new(7, 0), Cursor::new(8, 12), Cursor::new(13, 17)],
            );
            assert_eq!(
                ed.run_edit_command(&EditCommand::TrimSelectionWhitespace),
                EditCommandStatus::Applied
            );
            assert_eq!(
                cursors_of(&ed),
                vec![Cursor::new(5, 2), Cursor::point(8), Cursor::new(13, 16)]
            );

            // Already trimmed -> Inapplicable.
            assert_eq!(
                ed.run_edit_command(&EditCommand::TrimSelectionWhitespace),
                EditCommandStatus::Inapplicable
            );
        }

        #[test]
        fn rotate_selection_contents_preserves_selections_directions_and_undo() {
            // Single cursor -> Inapplicable (and does not push undo point).
            let mut single = multi_editor("alpha", PromptEditMode::Emacs, &[Cursor::new(0, 5)]);
            assert_eq!(
                single.run_edit_command(&EditCommand::RotateSelectionContents(Direction::Forward)),
                EditCommandStatus::Inapplicable
            );
            assert_eq!(single.get_buffer(), "alpha");

            // 3 cursors with mixed directions (backward primary).
            let mut ed = multi_editor(
                "one two three",
                PromptEditMode::Emacs,
                &[Cursor::new(3, 0), Cursor::new(4, 7), Cursor::new(8, 13)],
            );
            assert_eq!(
                ed.run_edit_command(&EditCommand::RotateSelectionContents(Direction::Forward)),
                EditCommandStatus::Applied
            );
            assert_eq!(ed.get_buffer(), "three one two");
            assert_eq!(
                cursors_of(&ed),
                vec![Cursor::new(5, 0), Cursor::new(6, 9), Cursor::new(10, 13)]
            );

            // Rotate backward restores original text.
            assert_eq!(
                ed.run_edit_command(&EditCommand::RotateSelectionContents(Direction::Backward)),
                EditCommandStatus::Applied
            );
            assert_eq!(ed.get_buffer(), "one two three");
            assert_eq!(
                cursors_of(&ed),
                vec![Cursor::new(3, 0), Cursor::new(4, 7), Cursor::new(8, 13)]
            );

            // Undo/Redo round-trip restores both buffer and all cursors
            // (Undo/Redo clears selections to each cursor's head).
            ed.run_edit_command(&EditCommand::Undo);
            assert_eq!(ed.get_buffer(), "three one two");
            assert_eq!(
                cursors_of(&ed),
                vec![Cursor::point(0), Cursor::point(9), Cursor::point(13)]
            );
            ed.run_edit_command(&EditCommand::Redo);
            assert_eq!(ed.get_buffer(), "one two three");
            assert_eq!(
                cursors_of(&ed),
                vec![Cursor::point(0), Cursor::point(7), Cursor::point(13)]
            );
        }

        #[test]
        fn pattern_commands_literal_select_split_and_filter() {
            // SelectMatches: finds all occurrences inside each selection.
            let mut ed = multi_editor(
                "foo bar foo baz foo",
                PromptEditMode::Emacs,
                &[Cursor::new(0, 19)],
            );
            assert_eq!(
                ed.run_edit_command(&EditCommand::SelectMatches(Pattern::Literal(String::new()))),
                EditCommandStatus::Inapplicable
            );
            assert_eq!(
                ed.run_edit_command(&EditCommand::SelectMatches(Pattern::Literal("zzz".into()))),
                EditCommandStatus::Inapplicable
            );
            assert_eq!(
                ed.run_edit_command(&EditCommand::SelectMatches(Pattern::Literal("foo".into()))),
                EditCommandStatus::Applied
            );
            assert_eq!(
                cursors_of(&ed),
                vec![Cursor::new(0, 3), Cursor::new(8, 11), Cursor::new(16, 19)]
            );
            assert_eq!(ed.line_buffer.cursors().primary_index(), 0);

            // SplitSelections: splits on delimiter, leaves non-matching cursor intact.
            let mut ed_split = multi_editor(
                "a,b,c xyz",
                PromptEditMode::Emacs,
                &[Cursor::new(0, 5), Cursor::new(6, 9)],
            );
            assert_eq!(
                ed_split
                    .run_edit_command(&EditCommand::SplitSelections(Pattern::Literal(",".into()))),
                EditCommandStatus::Applied
            );
            assert_eq!(
                cursors_of(&ed_split),
                vec![
                    Cursor::new(0, 1),
                    Cursor::new(2, 3),
                    Cursor::new(4, 5),
                    Cursor::new(6, 9),
                ]
            );
            assert_eq!(ed_split.line_buffer.cursors().primary_index(), 0);

            // FilterSelections: keep matching, drop matching, and all-filtered-out safety.
            let mut ed_filter = multi_editor(
                "foo bar baz foo2",
                PromptEditMode::Emacs,
                &[
                    Cursor::new(0, 3),
                    Cursor::new(4, 7),
                    Cursor::new(8, 11),
                    Cursor::new(12, 16),
                ],
            );
            // Move primary to "bar" (index 1) so dropping it tests promotion to index 0.
            ed_filter.run_edit_command(&EditCommand::RotatePrimaryCursor(Direction::Forward));
            assert_eq!(ed_filter.line_buffer.cursors().primary_index(), 1);

            // Keeping none is Inapplicable and preserves all cursors.
            assert_eq!(
                ed_filter.run_edit_command(&EditCommand::FilterSelections {
                    pattern: Pattern::Literal("nope".into()),
                    keep: true,
                }),
                EditCommandStatus::Inapplicable
            );
            assert_eq!(cursors_of(&ed_filter).len(), 4);

            // Keep selections containing "foo".
            assert_eq!(
                ed_filter.run_edit_command(&EditCommand::FilterSelections {
                    pattern: Pattern::Literal("foo".into()),
                    keep: true,
                }),
                EditCommandStatus::Applied
            );
            assert_eq!(
                cursors_of(&ed_filter),
                vec![Cursor::new(0, 3), Cursor::new(12, 16)]
            );
            assert_eq!(ed_filter.line_buffer.cursors().primary_index(), 0);

            // Drop selections containing "2".
            assert_eq!(
                ed_filter.run_edit_command(&EditCommand::FilterSelections {
                    pattern: Pattern::Literal("2".into()),
                    keep: false,
                }),
                EditCommandStatus::Applied
            );
            assert_eq!(cursors_of(&ed_filter), vec![Cursor::new(0, 3)]);
        }

        #[cfg(feature = "regex")]
        #[test]
        fn pattern_commands_regex_select_split_filter_and_invalid() {
            let mut ed = multi_editor(
                "item1 item22 word333",
                PromptEditMode::Emacs,
                &[Cursor::new(0, 20)],
            );
            // Invalid and empty regexes are Inapplicable.
            assert_eq!(
                ed.run_edit_command(&EditCommand::SelectMatches(Pattern::Regex(
                    "[unclosed".into()
                ))),
                EditCommandStatus::Inapplicable
            );
            assert_eq!(
                ed.run_edit_command(&EditCommand::SelectMatches(Pattern::Regex(String::new()))),
                EditCommandStatus::Inapplicable
            );

            // Select all digit runs.
            assert_eq!(
                ed.run_edit_command(&EditCommand::SelectMatches(Pattern::Regex(r"\d+".into()))),
                EditCommandStatus::Applied
            );
            assert_eq!(
                cursors_of(&ed),
                vec![Cursor::new(4, 5), Cursor::new(10, 12), Cursor::new(17, 20)]
            );

            // FilterSelections with regex: drop single-digit matches.
            assert_eq!(
                ed.run_edit_command(&EditCommand::FilterSelections {
                    pattern: Pattern::Regex(r"^\d$".into()),
                    keep: false,
                }),
                EditCommandStatus::Applied
            );
            assert_eq!(
                cursors_of(&ed),
                vec![Cursor::new(10, 12), Cursor::new(17, 20)]
            );

            // SplitSelections with regex whitespace.
            let mut ed_split = multi_editor(
                "alpha   beta\tgamma",
                PromptEditMode::Emacs,
                &[Cursor::new(0, 18)],
            );
            assert_eq!(
                ed_split
                    .run_edit_command(&EditCommand::SplitSelections(Pattern::Regex(r"\s+".into()))),
                EditCommandStatus::Applied
            );
            assert_eq!(
                cursors_of(&ed_split),
                vec![Cursor::new(0, 5), Cursor::new(8, 12), Cursor::new(13, 18)]
            );
        }

        #[test]
        fn cursor_only_multicursor_commands_do_not_create_undo_points() {
            let mut ed = multi_editor("foo\nbar", PromptEditMode::Emacs, &[Cursor::new(0, 3)]);
            ed.run_edit_command(&EditCommand::InsertString("!".into()));
            assert_eq!(ed.get_buffer(), "!\nbar");

            // Run cursor-only commands; none should add an undo point.
            ed.run_edit_command(&EditCommand::CopyCursorToLine(Direction::Forward));
            ed.run_edit_command(&EditCommand::RotatePrimaryCursor(Direction::Backward));
            ed.run_edit_command(&EditCommand::KeepPrimaryCursor);

            // A single Undo should immediately revert the InsertString edit.
            ed.run_edit_command(&EditCommand::Undo);
            assert_eq!(ed.get_buffer(), "foo\nbar");
        }

        #[test]
        fn secondary_cursor_spans_point_selection_eol_eof_and_graphemes() {
            // Buffer: "éa\nb" (bytes: 'é'=0..2, 'a'=2..3, '\n'=3..4, 'b'=4..5)
            // Primary at 0..0, secondary 1 at EOL (3..3), secondary 2 at EOF (5..5).
            let mut ed = multi_editor(
                "éa\nb",
                PromptEditMode::Emacs,
                &[Cursor::point(0), Cursor::point(3), Cursor::point(5)],
            );
            assert!(ed.has_multiple_cursors());
            assert_eq!(
                ed.secondary_cursor_spans(),
                vec![
                    CursorRenderSpan {
                        selection: 3..3,
                        head_cell: 3..4, // '\n'
                    },
                    CursorRenderSpan {
                        selection: 5..5,
                        head_cell: 5..5,
                    },
                ]
            );

            // Multi-byte grapheme point cursor: primary at 5, secondary at 0 ('é' = 0..2).
            let mut ed_mb = multi_editor(
                "éa\nb",
                PromptEditMode::Emacs,
                &[Cursor::point(0), Cursor::point(5)],
            );
            ed_mb.run_edit_command(&EditCommand::RotatePrimaryCursor(Direction::Forward));
            assert_eq!(
                ed_mb.secondary_cursor_spans(),
                vec![CursorRenderSpan {
                    selection: 0..0,
                    head_cell: 0..2,
                }]
            );

            // Bar vs. Block caret geometry on forward selection [0..3] ("éa"):
            // - Under Emacs (Bar): head is 3 (the '\n' right after the selection).
            // - Under Vi(Normal) (Block): caret is 2 ('a', the last grapheme inside [0..3]).
            let mut ed_bar = multi_editor(
                "éa\nb",
                PromptEditMode::Emacs,
                &[Cursor::new(0, 3), Cursor::point(4)],
            );
            ed_bar.run_edit_command(&EditCommand::RotatePrimaryCursor(Direction::Forward));
            assert_eq!(
                ed_bar.secondary_cursor_spans(),
                vec![CursorRenderSpan {
                    selection: 0..3,
                    head_cell: 3..4,
                }]
            );

            let mut ed_block = multi_editor(
                "éa\nb",
                PromptEditMode::Vi(crate::PromptViMode::Normal),
                &[Cursor::new(0, 3), Cursor::new(4, 5)],
            );
            ed_block.run_edit_command(&EditCommand::RotatePrimaryCursor(Direction::Forward));
            assert_eq!(
                ed_block.secondary_cursor_spans(),
                vec![CursorRenderSpan {
                    selection: 0..3,
                    head_cell: 2..3,
                }]
            );

            // Collapse back to primary.
            ed.collapse_to_primary_cursor();
            assert!(!ed.has_multiple_cursors());
            assert!(ed.secondary_cursor_spans().is_empty());
        }
    }
}
