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
fn moving_up_works(#[case] input: &str, #[case] in_location: usize, #[case] out_location: usize) {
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
fn moving_down_works(#[case] input: &str, #[case] in_location: usize, #[case] out_location: usize) {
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
fn test_current_line_num(#[case] input: &str, #[case] in_location: usize, #[case] expected: usize) {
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
fn test_move_to_line_end(#[case] input: &str, #[case] in_location: usize, #[case] expected: usize) {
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
fn locate_unicode_word_left(#[case] input: &str, #[case] position: usize, #[case] expected: usize) {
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
fn locate_long_word_left(#[case] input: &str, #[case] position: usize, #[case] expected: usize) {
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

#[test]
fn cursor_setters_clamp_out_of_bounds_offsets() {
    let mut lb = LineBuffer::from("hello");

    lb.set_insertion_point(100);
    assert_eq!(lb.insertion_point(), 5);
    assert_eq!(lb.cursor(), Cursor::point(5));

    lb.set_insertion_point(2);
    lb.set_selection_anchor(Some(100));
    assert_eq!(lb.selection_anchor(), Some(5));
    assert_eq!(lb.cursor(), Cursor::new(5, 2));

    lb.move_head(100, true);
    assert_eq!(lb.cursor(), Cursor::point(5));

    lb.move_head(1, false);
    lb.move_head(100, true);
    assert_eq!(lb.cursor(), Cursor::new(1, 5));

    lb.move_head(100, false);
    assert_eq!(lb.cursor(), Cursor::point(5));

    lb.set_cursor(Cursor::new(2, 100));
    assert_eq!(lb.cursor(), Cursor::new(2, 5));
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

    #[test]
    fn replace_cursors_clamps_out_of_bounds_cursors() {
        let mut lb = LineBuffer::from("hello");
        lb.replace_cursors(
            vec![Cursor::new(0, 2), Cursor::new(3, 100), Cursor::point(200)],
            1,
        );
        // Cursor::new(3, 100) clamps to 3..5 and merges with Cursor::point(200) clamped to 5..5.
        assert_cursors(&lb, &[Cursor::new(0, 2), Cursor::new(3, 5)], 1);

        // Distinct out-of-bounds point cursor stays clamped at EOF.
        lb.replace_cursors(vec![Cursor::new(0, 2), Cursor::point(200)], 0);
        assert_cursors(&lb, &[Cursor::new(0, 2), Cursor::point(5)], 0);

        // Empty input is a no-op.
        lb.replace_cursors(vec![], 0);
        assert_cursors(&lb, &[Cursor::new(0, 2), Cursor::point(5)], 0);
    }

    #[test]
    fn flat_map_cursors_primary_policies() {
        // Relative::First picks the first cursor emitted for the old primary.
        let mut lb = multi_buffer("abcdef", vec![Cursor::new(0, 2), Cursor::new(3, 6)], 1);
        lb.flat_map_cursors(PrimaryPolicy::relative(Pick::First), |_, c, out| {
            out.push(Cursor::point(c.start()));
            out.push(Cursor::point(c.end()));
        });
        assert_cursors(&lb, &points(&[0, 2, 3, 6]), 2);

        // Relative::Last picks the last cursor emitted for the old primary.
        let mut lb = multi_buffer("abcdef", vec![Cursor::new(0, 2), Cursor::new(3, 6)], 0);
        lb.flat_map_cursors(PrimaryPolicy::relative(Pick::Last), |_, c, out| {
            out.push(Cursor::point(c.start()));
            out.push(Cursor::point(c.end()));
        });
        assert_cursors(&lb, &points(&[0, 2, 3, 6]), 1);

        // Global::Last picks the last cursor across all emitted cursors.
        let mut lb = multi_buffer("abcdef", vec![Cursor::point(1), Cursor::point(4)], 0);
        lb.flat_map_cursors(PrimaryPolicy::global(Pick::Last), |_, c, out| {
            out.push(c);
            out.push(Cursor::point(c.head() + 1));
        });
        assert_cursors(&lb, &points(&[1, 2, 4, 5]), 3);
    }
}
