use std::ops::RangeInclusive;
use std::time::{Duration, Instant};

use super::scroll_region::{Follow, FollowSteps, RegionMove};
use super::{
    Cell, ClipboardWrite, Color, CursorShape, CursorStyle, DefaultColors, Extra, Fed,
    FinishedCommand, Flags, MAX_CLIPBOARD_BYTES, MAX_CLUSTER_CHARS, MAX_TITLE_CHARS, MouseEncoding,
    MouseMode, Notification, NotifyRequest, Row, Sound, Terminal, Underline, Urgency, alone_width,
    never_joins, scrolled_by_pixels,
};
use crate::color::Rgb;
use crate::search::Direction;

fn term(cols: usize, rows: usize) -> Terminal {
    Terminal::new(cols, rows, 100)
}

fn lines(t: &Terminal) -> Vec<String> {
    t.screen().grid().rows.iter().map(Row::text).collect()
}

fn cell(t: &Terminal, row: usize, col: usize) -> Cell {
    t.screen().grid().rows[row].cells()[col]
}

fn extra(t: &Terminal, row: usize, col: usize) -> Extra {
    t.screen().extra(&cell(t, row, col))
}

#[test]
fn prints_text_and_moves_cursor() {
    let mut t = term(10, 3);
    t.feed(b"hello");
    assert_eq!(lines(&t), ["hello", "", ""]);
    assert_eq!(t.screen().cursor(), (0, 5));
}

#[test]
fn crlf_and_scrolling_into_history() {
    let mut t = term(10, 2);
    t.feed(b"one\r\ntwo\r\nthree");
    assert_eq!(lines(&t), ["two", "three"]);
    let history: Vec<_> = t.screen().grid().history.iter().map(|r| r.text()).collect();
    assert_eq!(history, ["one"]);
}

#[test]
fn autowrap_marks_row_wrapped() {
    let mut t = term(4, 3);
    t.feed(b"abcdef");
    assert_eq!(lines(&t), ["abcd", "ef", ""]);
    assert!(t.screen().grid().rows[0].wrapped);
    assert_eq!(t.screen().cursor(), (1, 2));
}

#[test]
fn pending_wrap_holds_cursor_on_last_column() {
    let mut t = term(4, 2);
    t.feed(b"abcd");
    assert_eq!(t.screen().cursor(), (0, 3));
    t.feed(b"\r");
    assert_eq!(t.screen().cursor(), (0, 0));
    assert_eq!(lines(&t), ["abcd", ""]);
}

#[test]
fn ascii_runs_wrap_across_rows_and_scroll() {
    let mut t = term(4, 2);
    t.feed(b"abcdefghij");
    assert_eq!(lines(&t), ["efgh", "ij"]);
    assert!(t.screen().grid().rows[0].wrapped);
    assert_eq!(t.screen().cursor(), (1, 2));
    // A run that exactly fills the row leaves a pending wrap.
    t.feed(b"\r\nwxyz");
    assert_eq!(lines(&t), ["ij", "wxyz"]);
    assert_eq!(t.screen().cursor(), (1, 3));
    t.feed(b"!");
    assert_eq!(lines(&t), ["wxyz", "!"]);
}

#[test]
fn ascii_runs_are_written_before_the_next_sequence() {
    let mut t = term(10, 2);
    // Across feeds, before a report, and before an attribute change.
    t.feed(b"ab");
    t.feed(b"c\x1b[6nd\x1b[1me");
    assert_eq!(t.screen_mut().take_responses(), b"\x1b[1;4R");
    assert_eq!(lines(&t), ["abcde", ""]);
    assert!(!cell(&t, 0, 3).flags.contains(Flags::BOLD));
    assert!(cell(&t, 0, 4).flags.contains(Flags::BOLD));
    // REP repeats the last character of a run.
    t.feed(b"xy\x1b[2b");
    assert_eq!(lines(&t), ["abcdexyyy", ""]);
}

#[test]
fn ascii_runs_over_wide_characters_split_them() {
    let mut t = term(6, 1);
    // The run starts on the spacer of one and ends on the first half of
    // the other; both lose their other half.
    t.feed("日本\x1b[2Gab".as_bytes());
    assert_eq!(lines(&t), [" ab"]);
    for col in 0..4 {
        let flags = cell(&t, 0, col).flags;
        assert!(
            !flags.intersects(Flags::WIDE | Flags::WIDE_SPACER),
            "column {col}"
        );
    }
}

#[test]
fn ascii_runs_in_one_column() {
    let mut t = term(1, 2);
    t.feed(b"abc");
    assert_eq!(lines(&t), ["b", "c"]);
    t.feed(b"\r\x1b[?7lxyz");
    assert_eq!(lines(&t), ["b", "z"]);
    assert_eq!(t.screen().cursor(), (1, 0));
}

/// Output arrives in pieces of any size; the grid mustn't depend on where
/// they split, whether in the middle of a sequence, a character or a run
/// of ASCII.
#[test]
fn output_split_anywhere_gives_the_same_screen() {
    let pieces: &[&str] = &[
        "abc",
        "0123456789",
        " ",
        "\r",
        "\n",
        "\x08",
        "\t",
        "\x1b[1m",
        "\x1b[0m",
        "\x1b[2;3H",
        "\x1b[?7l",
        "\x1b[?7h",
        "\x1b[4h",
        "\x1b[4l",
        "\x1b(0",
        "\x1b(B",
        "\x0e",
        "\x0f",
        "\x1b[3b",
        "\x1b[2;3r",
        "\x1b[3@",
        "\x1b[2P",
        "\x1b[S",
        "\x1b[6n",
        "\x1b]0;t\x07",
        "日本",
        "日本語の文字",
        "é",
        "éü€─│",
        "\x1b[2G",
        "e\u{301}",
        "\u{200d}",
        "❄\u{fe0f}",
        "\u{600}",
        "\u{110bd}",
        "\u{1f1fb}\u{1f1f3}",
        "\u{1f1fb}",
        "\u{1100}",
        "\u{1161}",
        "\u{1f468}\u{200d}\u{1f469}",
        "\u{1f3fb}",
        "\u{903}",
        "\x1b[?6h",
        "\x1b[?6l",
        "\x1b[?1049h",
        "\x1b[?1049l",
        "\x1b7",
        "\x1b8",
        "\x1b[?2027h",
        "\x1b[?2027l",
        "\u{231a}\u{fe0e}",
        "\u{261d}",
    ];
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut next = move || random.next();
    for _ in 0..2000 {
        let (cols, rows) = (1 + next() % 8, 1 + next() % 4);
        let input: String = (0..next() % 24)
            .map(|_| pieces[next() % pieces.len()])
            .collect();
        let mut whole = Terminal::new(cols, rows, 3);
        whole.feed(input.as_bytes());
        let mut bytewise = Terminal::new(cols, rows, 3);
        for byte in input.bytes() {
            bytewise.feed(&[byte]);
        }
        let (a, b) = (whole.screen(), bytewise.screen());
        assert_eq!(a.grid().rows, b.grid().rows, "{cols}x{rows} {input:?}");
        assert_eq!(
            a.grid().history,
            b.grid().history,
            "{cols}x{rows} {input:?}"
        );
        assert_eq!(a.cursor(), b.cursor(), "{cols}x{rows} {input:?}");
    }
}

#[test]
fn autowrap_is_checked_when_wrapping_not_when_reaching_the_edge() {
    // As in xterm, foot and rio: turning autowrap off after the last column
    // was written keeps the next character on that column...
    let mut t = term(4, 2);
    t.feed(b"abcd\x1b[?7lx");
    assert_eq!(lines(&t), ["abcx", ""]);
    assert_eq!(t.screen().cursor(), (0, 3));
    // ...and turning it back on wraps the next one, though the column was
    // written with autowrap off.
    t.feed(b"\x1b[?7hy");
    assert_eq!(lines(&t), ["abcx", "y"]);
    assert!(t.screen().grid().rows[0].wrapped);
}

#[test]
fn autowrap_disabled_overwrites_last_column() {
    let mut t = term(4, 2);
    t.feed(b"\x1b[?7labcdef");
    assert_eq!(lines(&t), ["abcf", ""]);
}

#[test]
fn a_wide_character_at_the_last_column_stays_whole_in_the_history() {
    let mut t = term(4, 1);
    t.feed("ab漢\r\nx".as_bytes());
    let row = t.screen().grid().history.get(0).unwrap();
    assert_eq!(row.cells().len(), 4);
    assert!(row.cells()[2].flags.contains(Flags::WIDE));
    assert!(row.cells()[3].flags.contains(Flags::WIDE_SPACER));
    assert_eq!(row.text(), "ab漢");
}

#[test]
fn wide_characters_take_two_cells() {
    let mut t = term(6, 2);
    t.feed("a中b".as_bytes());
    assert_eq!(lines(&t), ["a中b", ""]);
    assert!(cell(&t, 0, 1).flags.contains(Flags::WIDE));
    assert!(cell(&t, 0, 2).flags.contains(Flags::WIDE_SPACER));
    assert_eq!(t.screen().cursor(), (0, 4));
}

#[test]
fn wide_character_wraps_at_line_end() {
    let mut t = term(3, 2);
    t.feed("ab中".as_bytes());
    assert_eq!(lines(&t), ["ab", "中"]);
}

#[test]
fn overwriting_half_of_wide_char_clears_other_half() {
    let mut t = term(6, 1);
    t.feed("中\x1b[2Gx".as_bytes());
    assert_eq!(cell(&t, 0, 0).c, ' ');
    assert_eq!(cell(&t, 0, 1).c, 'x');
    assert!(!cell(&t, 0, 0).flags.contains(Flags::WIDE));
}

#[test]
fn ascii_over_the_left_half_of_wide_char_clears_the_right_half() {
    let mut t = term(6, 1);
    t.feed("中\r\x1b[1mx\x7fy".as_bytes());
    assert_eq!(lines(&t), ["xy"]);
    assert!(cell(&t, 0, 0).flags.contains(Flags::BOLD));
    assert!(!cell(&t, 0, 0).flags.contains(Flags::WIDE));
    assert!(!cell(&t, 0, 1).flags.contains(Flags::WIDE_SPACER));
    assert_eq!(t.screen().cursor(), (0, 2));
}

#[test]
fn cursor_movement() {
    let mut t = term(10, 5);
    t.feed(b"\x1b[3;4H");
    assert_eq!(t.screen().cursor(), (2, 3));
    t.feed(b"\x1b[2A");
    assert_eq!(t.screen().cursor(), (0, 3));
    t.feed(b"\x1b[10B");
    assert_eq!(t.screen().cursor(), (4, 3));
    t.feed(b"\x1b[2C\x1b[D");
    assert_eq!(t.screen().cursor(), (4, 4));
    t.feed(b"\x1b[7G");
    assert_eq!(t.screen().cursor(), (4, 6));
    t.feed(b"\x1b[2d");
    assert_eq!(t.screen().cursor(), (1, 6));
    t.feed(b"\x1b[H");
    assert_eq!(t.screen().cursor(), (0, 0));
}

#[test]
fn backspace_and_tab() {
    let mut t = term(20, 1);
    t.feed(b"ab\x08c\tX");
    assert_eq!(lines(&t), ["ac      X"]);
}

#[test]
fn erase_in_line_and_display() {
    let mut t = term(5, 3);
    t.feed(b"aaaaa\r\nbbbbb\r\nccccc");
    t.feed(b"\x1b[2;3H\x1b[K");
    assert_eq!(lines(&t), ["aaaaa", "bb", "ccccc"]);
    t.feed(b"\x1b[1K");
    assert_eq!(lines(&t), ["aaaaa", "", "ccccc"]);
    t.feed(b"\x1b[1;3H\x1b[J");
    assert_eq!(lines(&t), ["aa", "", ""]);
    t.feed(b"\x1b[2J");
    assert_eq!(lines(&t), ["", "", ""]);
}

#[test]
fn erase_uses_background_color() {
    let mut t = term(3, 1);
    t.feed(b"\x1b[41m\x1b[2K");
    assert_eq!(cell(&t, 0, 2).bg, Color::Indexed(1));
}

#[test]
fn clear_scrollback() {
    let mut t = term(3, 1);
    t.feed(b"a\r\nb\r\nc");
    assert_eq!(t.screen().grid().history.len(), 2);
    t.feed(b"\x1b[3J");
    assert!(t.screen().grid().history.is_empty());
}

#[test]
fn insert_and_delete_characters() {
    let mut t = term(6, 1);
    t.feed(b"abcdef\x1b[1;3H\x1b[2@");
    assert_eq!(lines(&t), ["ab  cd"]);
    t.feed(b"\x1b[3P");
    assert_eq!(lines(&t), ["abd"]);
    t.feed(b"\x1b[1;1H\x1b[2X");
    assert_eq!(lines(&t), ["  d"]);
}

#[test]
fn insert_mode() {
    let mut t = term(6, 1);
    t.feed(b"abc\x1b[1;2H\x1b[4hX\x1b[4lY");
    assert_eq!(lines(&t), ["aXYc"]);
}

#[test]
fn insert_and_delete_lines() {
    let mut t = term(3, 4);
    t.feed(b"a\r\nb\r\nc\r\nd\x1b[2;1H\x1b[L");
    assert_eq!(lines(&t), ["a", "", "b", "c"]);
    t.feed(b"\x1b[2M");
    assert_eq!(lines(&t), ["a", "c", "", ""]);
    // Deleting lines never feeds the history.
    assert!(t.screen().grid().history.is_empty());
}

#[test]
fn scroll_region() {
    let mut t = term(3, 4);
    t.feed(b"a\r\nb\r\nc\r\nd");
    t.feed(b"\x1b[2;3r");
    assert_eq!(t.screen().cursor(), (0, 0));
    t.feed(b"\x1b[3;1H\nX");
    assert_eq!(lines(&t), ["a", "c", "X", "d"]);
    assert!(t.screen().grid().history.is_empty());
    t.feed(b"\x1b[2;1H\x1bMY");
    assert_eq!(lines(&t), ["a", "Y", "c", "d"]);
}

#[test]
fn scroll_up_down_commands() {
    let mut t = term(3, 3);
    t.feed(b"a\r\nb\r\nc\x1b[S");
    assert_eq!(lines(&t), ["b", "c", ""]);
    t.feed(b"\x1b[2T");
    assert_eq!(lines(&t), ["", "", "b"]);
}

#[test]
fn origin_mode_is_relative_to_region() {
    let mut t = term(5, 5);
    t.feed(b"\x1b[2;4r\x1b[?6h\x1b[1;1HX\x1b[10;1HY");
    assert_eq!(lines(&t), ["", "X", "", "Y", ""]);
}

#[test]
fn sgr_attributes() {
    let mut t = term(10, 1);
    t.feed(b"\x1b[1;3;4;31;42ma\x1b[22;39mb\x1b[0mc");
    let a = cell(&t, 0, 0);
    assert!(a.flags.contains(Flags::BOLD | Flags::ITALIC));
    assert_eq!(a.fg, Color::Indexed(1));
    assert_eq!(a.bg, Color::Indexed(2));
    let b = cell(&t, 0, 1);
    assert!(!b.flags.contains(Flags::BOLD));
    assert!(b.flags.contains(Flags::ITALIC));
    assert_eq!(b.fg, Color::Default);
    assert_eq!(
        cell(&t, 0, 2),
        Cell {
            c: 'c',
            ..Cell::default()
        }
    );
}

#[test]
fn sgr_extended_colors() {
    let mut t = term(10, 1);
    t.feed(b"\x1b[38;5;200;48;2;1;2;3ma");
    t.feed(b"\x1b[38:2::10:20:30;48:5:7mb");
    t.feed(b"\x1b[38:2:40:50:60;91mc");
    assert_eq!(cell(&t, 0, 0).fg, Color::Indexed(200));
    assert_eq!(cell(&t, 0, 0).bg, Color::Rgb(Rgb::new(1, 2, 3)));
    assert_eq!(cell(&t, 0, 1).fg, Color::Rgb(Rgb::new(10, 20, 30)));
    assert_eq!(cell(&t, 0, 1).bg, Color::Indexed(7));
    assert_eq!(cell(&t, 0, 2).fg, Color::Indexed(9));
}

#[test]
fn sgr_truncated_extended_color_is_ignored() {
    let mut t = term(10, 1);
    t.feed(b"\x1b[38;2;1ma");
    assert_eq!(cell(&t, 0, 0).fg, Color::Default);
}

#[test]
fn alternate_screen_preserves_primary() {
    let mut t = term(5, 2);
    t.feed(b"main\x1b[?1049h");
    assert!(t.screen().is_alt_screen());
    assert_eq!(lines(&t), ["", ""]);
    t.feed(b"\x1b[Halt");
    assert_eq!(lines(&t), ["alt", ""]);
    t.feed(b"\x1b[?1049l");
    assert!(!t.screen().is_alt_screen());
    assert_eq!(lines(&t), ["main", ""]);
    assert_eq!(t.screen().cursor(), (0, 4));
}

#[test]
fn alternate_screen_has_no_history() {
    let mut t = term(3, 1);
    t.feed(b"\x1b[?1049ha\r\nb\r\nc");
    assert!(t.screen().grid().history.is_empty());
}

#[test]
fn save_and_restore_cursor() {
    let mut t = term(10, 3);
    t.feed(b"\x1b[2;3H\x1b[31m\x1b7\x1b[H\x1b[0m\x1b8x");
    assert_eq!(cell(&t, 1, 2).fg, Color::Indexed(1));
}

#[test]
fn device_status_reports() {
    let mut t = term(10, 5);
    t.feed(b"\x1b[3;7H\x1b[6n\x1b[5n");
    assert_eq!(t.screen_mut().take_responses(), b"\x1b[3;7R\x1b[0n");
    assert!(t.screen_mut().take_responses().is_empty());
    t.feed(b"\x1b[c");
    assert!(t.screen_mut().take_responses().starts_with(b"\x1b[?"));
}

#[test]
fn private_modes() {
    let mut t = term(10, 1);
    t.feed(b"\x1b[?1h\x1b[?2004h\x1b[?25l\x1b[?1004h");
    let modes = t.screen().modes;
    assert!(modes.app_cursor);
    assert!(modes.bracketed_paste);
    assert!(!modes.show_cursor);
    assert!(modes.focus_events);
    t.feed(b"\x1b[?1;2004l\x1b[?25h");
    let modes = t.screen().modes;
    assert!(!modes.app_cursor && !modes.bracketed_paste && modes.show_cursor);
}

fn style(shape: CursorShape, blink: bool) -> CursorStyle {
    CursorStyle { shape, blink }
}

#[test]
fn cursor_shape() {
    let mut t = term(10, 1);
    t.feed(b"\x1b[6 q");
    assert_eq!(t.screen().cursor_style(), style(CursorShape::Beam, false));
    t.feed(b"\x1b[4 q");
    assert_eq!(
        t.screen().cursor_style(),
        style(CursorShape::Underline, false)
    );
    t.feed(b"\x1b[0 q");
    assert_eq!(t.screen().cursor_style(), style(CursorShape::Block, false));
}

#[test]
fn odd_cursor_styles_blink() {
    let mut t = term(10, 1);
    for (n, shape) in [
        (1, CursorShape::Block),
        (3, CursorShape::Underline),
        (5, CursorShape::Beam),
    ] {
        t.feed(format!("\x1b[{n} q").as_bytes());
        assert_eq!(t.screen().cursor_style(), style(shape, true), "{n}");
    }
}

#[test]
fn unknown_cursor_styles_are_ignored() {
    let mut t = term(10, 1);
    t.feed(b"\x1b[5 q\x1b[7 q");
    assert_eq!(t.screen().cursor_style(), style(CursorShape::Beam, true));
}

#[test]
fn the_default_cursor_style_comes_back_with_0_and_a_reset() {
    let mut t = term(10, 1);
    let configured = style(CursorShape::Beam, true);
    t.screen_mut().set_default_cursor_style(configured);
    assert_eq!(t.screen().cursor_style(), configured);
    t.feed(b"\x1b[2 q");
    assert_eq!(t.screen().cursor_style(), style(CursorShape::Block, false));
    t.feed(b"\x1b[ q");
    assert_eq!(t.screen().cursor_style(), configured);
    t.feed(b"\x1b[4 q\x1bc");
    assert_eq!(t.screen().cursor_style(), configured);
    // A new default applies unless the program chose a style.
    t.feed(b"\x1b[4 q");
    t.screen_mut()
        .set_default_cursor_style(style(CursorShape::Block, false));
    assert_eq!(
        t.screen().cursor_style(),
        style(CursorShape::Underline, false)
    );
}

#[test]
fn decrqss_reports_the_cursor_style_with_blinking() {
    let mut t = term(10, 1);
    t.screen_mut()
        .set_default_cursor_style(style(CursorShape::Underline, true));
    t.feed(b"\x1bP$q q\x1b\\");
    assert_eq!(t.screen_mut().take_responses(), b"\x1bP1$r3 q\x1b\\");
    t.feed(b"\x1b[6 q\x1bP$q q\x1b\\");
    assert_eq!(t.screen_mut().take_responses(), b"\x1bP1$r6 q\x1b\\");
}

#[test]
fn title_is_reported_once() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]2;hello;world\x07");
    assert_eq!(t.screen_mut().take_title().as_deref(), Some("hello;world"));
    assert_eq!(t.screen_mut().take_title(), None);
}

#[test]
fn long_strings_keep_every_semicolon() {
    let text: Vec<String> = (0..20).map(|i| format!("part {i}")).collect();
    let text = text.join(";");
    let mut t = term(10, 1);
    t.feed(format!("\x1b]2;{text}\x07").as_bytes());
    assert_eq!(t.screen_mut().take_title().as_deref(), Some(text.as_str()));
    t.feed(format!("\x1b]9;{text}\x07\x1b]99;;{text}\x07").as_bytes());
    assert_eq!(
        shown(&mut t),
        [
            Notification::new(None, text.clone()),
            Notification::new(Some(text.clone()), String::new()),
        ]
    );
}

#[test]
fn line_drawing_charset() {
    let mut t = term(10, 1);
    t.feed(b"\x1b(0lqk\x1b(Bq");
    assert_eq!(lines(&t), ["┌─┐q"]);
    t.feed(b"\x1b)0\x0eq\x0fq");
    assert_eq!(lines(&t), ["┌─┐q─q"]);
}

#[test]
fn repeat_is_limited_to_a_row() {
    let mut t = term(10, 3);
    t.feed(b"x\x1b[65535b");
    assert_eq!(lines(&t), ["xxxxxxxxxx", "x", ""]);
}

#[test]
fn bell() {
    let mut t = term(10, 1);
    t.feed(b"\x07");
    assert!(t.screen_mut().take_bell());
    assert!(!t.screen_mut().take_bell());
}

#[test]
fn full_reset() {
    let mut t = term(10, 2);
    t.feed(b"abc\x1b[?25l\x1b[31m\x1bc");
    assert_eq!(lines(&t), ["", ""]);
    assert!(t.screen().modes.show_cursor);
    assert_eq!(t.screen().cursor(), (0, 0));
}

#[test]
fn resize_keeps_cursor_line_visible() {
    let mut t = term(10, 4);
    t.feed(b"1\r\n2\r\n3\r\n4");
    t.screen_mut().resize(10, 2);
    assert_eq!(lines(&t), ["3", "4"]);
    assert_eq!(t.screen().cursor(), (1, 1));
    // Reflowing brings history back into the taller screen.
    t.screen_mut().resize(3, 3);
    assert_eq!(t.screen().cols(), 3);
    assert_eq!(lines(&t), ["2", "3", "4"]);
    assert_eq!(t.screen().cursor(), (2, 1));
    t.feed(b"abcd");
    assert_eq!(lines(&t), ["3", "4ab", "cd"]);
}

#[test]
fn scrollback_view() {
    let mut t = term(5, 2);
    t.feed(b"a\r\nb\r\nc\r\nd");
    let s = t.screen_mut();
    assert_eq!(s.visible_row(0).text(), "c");
    s.scroll_display(1);
    assert_eq!(s.visible_row(0).text(), "b");
    assert_eq!(s.visible_row(1).text(), "c");
    assert!(!s.cursor_visible());
    s.scroll_display(100);
    assert_eq!(s.display_offset(), 2);
    assert_eq!(s.visible_row(0).text(), "a");
    // New output keeps the view anchored.
    t.feed(b"\r\ne");
    assert_eq!(t.screen().display_offset(), 3);
    assert_eq!(t.screen().visible_row(0).text(), "a");
    t.screen_mut().reset_display();
    assert_eq!(t.screen().visible_row(1).text(), "e");
}

#[test]
fn prompt_marker_sets_input_start() {
    let mut t = term(20, 3);
    t.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07ls");
    assert_eq!(t.screen().input_start(), 2);
    t.feed(b"\r\n");
    assert_eq!(t.screen().input_start(), 0);
}

#[test]
fn prompt_marker_follows_scrolling() {
    let mut t = term(20, 2);
    t.feed(b"x\r\n$ \x1b]133;B\x07");
    assert_eq!(t.screen().input_start(), 2);
    // A long command wraps and scrolls the prompt row up.
    t.feed(&[b'y'; 20]);
    assert_eq!(t.screen().cursor().0, 1);
    assert_eq!(t.screen().input_start(), 0);
    t.feed(b"\x1b[A");
    assert_eq!(t.screen().input_start(), 2);
}

#[test]
fn prompt_marker_follows_a_scrolled_region() {
    let mut t = term(20, 4);
    t.feed(b"a\r\nb\r\n$ \x1b]133;B\x07");
    // Rows 2 to 4 scroll up by one (SU): the prompt row goes up too.
    t.feed(b"\x1b[2;4r\x1b[S\x1b[2;3H");
    assert_eq!(t.screen().cursor(), (1, 2));
    assert_eq!(t.screen().input_start(), 2);
}

#[test]
fn the_alternate_screen_leaves_the_prompt_marker_alone() {
    let mut t = term(20, 4);
    t.feed(b"a\r\nb\r\n$ \x1b]133;B\x07");
    // A full-screen program deletes and inserts lines of its own.
    t.feed(b"\x1b[?1049h\x1b[H\x1b[M\x1b[2L\x1b[?1049l");
    assert_eq!(t.screen().cursor(), (2, 2));
    assert_eq!(t.screen().input_start(), 2);
}

const PROMPT: &str = "\x1b]133;A\x07$ \x1b]133;B\x07";

/// Feeds a prompt, a command and its output as a shell with OSC 133 does.
fn run_command(t: &mut Terminal, command: &str, output: &str) {
    t.feed(format!("{PROMPT}{command}\r\n\x1b]133;C\x07{output}\x1b]133;D;0\x07").as_bytes());
}

#[test]
fn command_output_between_marks() {
    let mut t = term(20, 10);
    run_command(&mut t, "ls", "a\r\nb\r\n\r\n");
    run_command(&mut t, "true", "");
    t.feed(PROMPT.as_bytes());
    let s = t.screen();
    // Lines 1-2; the blank line 3 is left out.
    assert_eq!(s.command_output(1), Some((1, 2)));
    assert_eq!(s.command_output(2), Some((1, 2)));
    // The prompt and command line, and a command without output.
    assert_eq!(s.command_output(0), None);
    assert_eq!(s.command_output(3), None);
    assert_eq!(s.command_output(4), None);
    assert_eq!(s.command_output(5), None);
}

#[test]
fn command_output_while_running() {
    let mut t = term(20, 5);
    t.feed(format!("{PROMPT}cat\r\n\x1b]133;C\x07one\r\ntwo\r\n").as_bytes());
    assert_eq!(t.screen().command_output(2), Some((1, 2)));
    assert_eq!(t.screen().command_output(3), None);
}

#[test]
fn command_output_in_history() {
    let mut t = term(20, 3);
    run_command(&mut t, "seq 4", "1\r\n2\r\n3\r\n4\r\n");
    t.feed(PROMPT.as_bytes());
    // Lines -3..=-1 are history; the prompt is on line 2.
    assert_eq!(t.screen().command_output(-1), Some((-2, 1)));
    assert_eq!(t.screen().command_output(1), Some((-2, 1)));
}

#[test]
fn command_output_without_c_mark_follows_command_line() {
    let mut t = term(4, 10);
    // The command wraps onto a second row.
    t.feed(format!("{PROMPT}echo\r\nhi\r\n{PROMPT}").as_bytes());
    let s = t.screen();
    assert_eq!(s.command_output(1), None);
    assert_eq!(s.command_output(2), Some((2, 2)));
}

#[test]
fn command_output_after_c_mark_mid_row() {
    let mut t = term(20, 5);
    t.feed(format!("{PROMPT}ls\x1b]133;C\x07\r\nx\r\n{PROMPT}").as_bytes());
    assert_eq!(t.screen().command_output(0), None);
    assert_eq!(t.screen().command_output(1), Some((1, 1)));
}

#[test]
fn last_command_output_is_before_the_current_prompt() {
    let mut t = term(20, 10);
    run_command(&mut t, "ls", "a\r\nb\r\n\r\n");
    t.feed(PROMPT.as_bytes());
    assert_eq!(t.screen().last_command_output(), Some((1, 2)));
}

#[test]
fn last_command_output_skips_the_running_command() {
    let mut t = term(20, 10);
    run_command(&mut t, "ls", "a\r\n");
    t.feed(format!("{PROMPT}cat\r\n\x1b]133;C\x07one\r\n").as_bytes());
    assert_eq!(t.screen().last_command_output(), Some((1, 1)));
}

#[test]
fn last_command_output_without_output_is_none() {
    let mut t = term(20, 10);
    run_command(&mut t, "ls", "a\r\n");
    run_command(&mut t, "true", "");
    t.feed(PROMPT.as_bytes());
    assert_eq!(t.screen().last_command_output(), None);
}

#[test]
fn last_command_output_with_two_row_prompts_and_history() {
    const PROMPT2: &str = "\x1b]133;A\x07~\r\n$ \x1b]133;B\x07";
    let mut t = term(20, 4);
    t.feed(format!("{PROMPT2}seq 4\r\n\x1b]133;C\x071\r\n2\r\n3\r\n4\r\n").as_bytes());
    t.feed(format!("\x1b]133;D;0\x07{PROMPT2}").as_bytes());
    // Rows: ~, $ seq 4, 1, 2, 3, 4, ~, $ — the last four on the screen.
    assert_eq!(t.screen().last_command_output(), Some((-2, 1)));
}

#[test]
fn last_command_output_without_marks_is_none() {
    let mut t = term(20, 5);
    t.feed(b"$ ls\r\na\r\n$ ");
    assert_eq!(t.screen().last_command_output(), None);
}

/// Jumps to the prompt in `direction` and returns the new display offset.
fn jump(t: &mut Terminal, direction: Direction) -> usize {
    t.screen_mut().scroll_to_prompt(direction);
    t.screen().display_offset()
}

#[test]
fn scroll_to_prompt_steps_through_one_row_prompts() {
    let mut t = term(20, 3);
    for command in ["a", "b", "c"] {
        run_command(&mut t, command, "1\r\n2\r\n");
    }
    t.feed(PROMPT.as_bytes());
    // The prompts are on lines -7, -4, -1 and 2.
    assert_eq!(jump(&mut t, Direction::Older), 1);
    assert_eq!(jump(&mut t, Direction::Older), 4);
    assert_eq!(jump(&mut t, Direction::Older), 7);
    // Nothing older: the view stays at the top of the history.
    assert_eq!(jump(&mut t, Direction::Older), 7);
    assert_eq!(jump(&mut t, Direction::Newer), 4);
    assert_eq!(jump(&mut t, Direction::Newer), 1);
    // The last prompt is on the live screen: back to the bottom.
    assert_eq!(jump(&mut t, Direction::Newer), 0);
    assert_eq!(jump(&mut t, Direction::Newer), 0);
}

#[test]
fn scroll_to_prompt_lands_on_first_row_of_two_row_prompt() {
    const PROMPT2: &str = "\x1b]133;A\x07~\r\n$ \x1b]133;B\x07";
    let mut t = term(20, 3);
    for command in ["a", "b"] {
        t.feed(format!("{PROMPT2}{command}\r\n\x1b]133;C\x071\r\n\x1b]133;D;0\x07").as_bytes());
    }
    t.feed(PROMPT2.as_bytes());
    // The prompts start on lines -5, -2 and 1, their `B` rows below.
    assert_eq!(jump(&mut t, Direction::Older), 2);
    assert_eq!(jump(&mut t, Direction::Older), 5);
    assert_eq!(jump(&mut t, Direction::Newer), 2);
}

#[test]
fn scroll_to_prompt_finds_command_line_with_c_mark_mid_row() {
    let mut t = term(20, 2);
    t.feed(format!("{PROMPT}ls\x1b]133;C\x07\r\nx\r\n{PROMPT}").as_bytes());
    assert_eq!(jump(&mut t, Direction::Older), 1);
}

#[test]
fn scroll_to_prompt_from_between_prompts() {
    let mut t = term(20, 3);
    for command in ["a", "b", "c"] {
        run_command(&mut t, command, "1\r\n2\r\n");
    }
    t.feed(PROMPT.as_bytes());
    // The view's top is line -3, inside the output of `b` (prompt on -4).
    t.screen_mut().scroll_display(3);
    assert_eq!(jump(&mut t, Direction::Older), 4);
    t.screen_mut().scroll_display(-1);
    assert_eq!(jump(&mut t, Direction::Newer), 1);
}

#[test]
fn scroll_to_prompt_without_marks() {
    let mut t = term(20, 2);
    t.feed(b"a\r\nb\r\nc\r\nd");
    assert_eq!(jump(&mut t, Direction::Older), 2);
    assert_eq!(jump(&mut t, Direction::Newer), 0);
}

#[test]
fn scroll_to_prompt_past_dropped_prompt_goes_to_top_of_history() {
    // A history of 3 lines can't hold the first command's prompt.
    let mut t = Terminal::new(20, 2, 3);
    run_command(&mut t, "seq", "1\r\n2\r\n3\r\n4\r\n");
    run_command(&mut t, "ls", "x\r\n");
    t.feed(PROMPT.as_bytes());
    // The history keeps lines 3, 4 and the `ls` prompt (line -1).
    assert_eq!(jump(&mut t, Direction::Older), 1);
    assert_eq!(jump(&mut t, Direction::Older), 3);
}

#[test]
fn erasing_removes_marks() {
    let mut t = term(20, 5);
    run_command(&mut t, "ls", "a\r\n");
    t.feed(b"\x1b[2J");
    assert_eq!(t.screen().command_output(1), None);
}

#[test]
fn mode_reports() {
    let mut t = term(10, 2);
    t.feed(b"\x1b[?2026h\x1b[?2026$p\x1b[?25l\x1b[?25$p\x1b[?9999$p\x1b[4$p\x1b[?5h\x1b[?5$p");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b[?2026;1$y\x1b[?25;2$y\x1b[?9999;0$y\x1b[4;2$y\x1b[?5;1$y"
    );
    // Synchronized output also reports once it ends.
    t.feed(b"\x1b[?2026l\x1b[?2026$p");
    assert_eq!(t.screen_mut().take_responses(), b"\x1b[?2026;2$y");
}

#[test]
fn narrowing_rewraps_lines() {
    let mut t = term(10, 4);
    t.feed(b"abcdefgh\r\nxy");
    t.screen_mut().resize(4, 4);
    assert_eq!(lines(&t), ["abcd", "efgh", "xy", ""]);
    assert!(t.screen().grid().rows[0].wrapped);
    assert!(!t.screen().grid().rows[1].wrapped);
    assert_eq!(t.screen().cursor(), (2, 2));
}

#[test]
fn widening_joins_wrapped_rows() {
    let mut t = term(4, 4);
    t.feed(b"abcdefgh\r\nxy");
    assert_eq!(lines(&t), ["abcd", "efgh", "xy", ""]);
    t.screen_mut().resize(10, 4);
    assert_eq!(lines(&t), ["abcdefgh", "xy", "", ""]);
    assert_eq!(t.screen().cursor(), (1, 2));
}

#[test]
fn reflow_moves_rows_through_history() {
    let mut t = term(6, 2);
    t.feed(b"aaaaaa\r\nbb\r\ncc");
    // "aaaaaa" is in history; narrowing wraps it to two rows.
    t.screen_mut().resize(3, 2);
    let history: Vec<_> = t.screen().grid().history.iter().map(|r| r.text()).collect();
    assert_eq!(history, ["aaa", "aaa"]);
    assert_eq!(lines(&t), ["bb", "cc"]);
    t.screen_mut().resize(6, 2);
    let history: Vec<_> = t.screen().grid().history.iter().map(|r| r.text()).collect();
    assert_eq!(history, ["aaaaaa"]);
}

#[test]
fn reflow_keeps_wide_characters_whole() {
    let mut t = term(6, 3);
    t.feed("ab中文".as_bytes());
    t.screen_mut().resize(3, 3);
    assert_eq!(lines(&t), ["ab", "中", "文"]);
    t.screen_mut().resize(6, 3);
    assert_eq!(lines(&t), ["ab中文", "", ""]);
}

#[test]
fn reflow_keeps_the_cursor_after_the_prompt() {
    let mut t = term(10, 3);
    t.feed(b"$ \x1b]133;B\x07");
    t.screen_mut().resize(5, 3);
    assert_eq!(t.screen().cursor(), (0, 2));
    assert_eq!(t.screen().input_start(), 2);
}

#[test]
fn reflow_carries_marks() {
    let mut t = term(4, 6);
    t.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07abcdef\r\n\x1b]133;A\x07");
    t.screen_mut().resize(8, 6);
    assert_eq!(lines(&t), ["$ ls", "abcdef", "", "", "", ""]);
    assert_eq!(t.screen().command_output(1), Some((1, 1)));
}

#[test]
fn hyperlinks_mark_cells() {
    let mut t = term(20, 1);
    t.feed(b"a\x1b]8;;https://x.org/a;b\x1b\\link\x1b[0m!\x1b]8;;\x1b\\b");
    let s = t.screen();
    let id = extra(&t, 0, 1).link;
    assert_ne!(id, 0);
    assert_eq!(s.link(id), Some("https://x.org/a;b"));
    // SGR reset keeps the link; OSC 8 with an empty URI ends it.
    assert_eq!(extra(&t, 0, 5).link, id);
    assert_eq!(extra(&t, 0, 0).link, 0);
    assert_eq!(extra(&t, 0, 6).link, 0);
}

#[test]
fn identical_hyperlinks_share_an_id() {
    let mut t = term(20, 1);
    t.feed(b"\x1b]8;id=1;file:///a\x07x\x1b]8;;\x07 \x1b]8;;file:///a\x07y");
    assert_eq!(extra(&t, 0, 0).link, extra(&t, 0, 2).link);
}

fn text_at(t: &Terminal, row: usize, col: usize) -> String {
    let mut text = String::new();
    t.screen().cell_text(&cell(t, row, col), &mut text);
    text
}

#[test]
fn combining_marks_join_the_previous_cell() {
    let mut t = term(10, 1);
    t.feed("e\u{301}x".as_bytes());
    assert_eq!(text_at(&t, 0, 0), "e\u{301}");
    assert_eq!(cell(&t, 0, 1).c, 'x');
    assert_eq!(t.screen().cursor(), (0, 2));
}

#[test]
fn ascii_after_a_cluster_starts_a_new_cell() {
    let mut t = term(10, 1);
    // The ASCII fast path must not skip a base cell that already has a tail.
    t.feed("e\u{301}\u{302}ab".as_bytes());
    assert_eq!(text_at(&t, 0, 0), "e\u{301}\u{302}");
    assert_eq!(text_at(&t, 0, 1), "a");
    assert_eq!(text_at(&t, 0, 2), "b");
    assert_eq!(t.screen().cursor(), (0, 3));
}

#[test]
fn common_characters_after_a_cluster_start_a_new_cell() {
    let mut t = term(10, 1);
    // The `never_joins` fast path must not skip a base cell with a tail:
    // `©` and `®` are pictographic, so a ZWJ between them joins them.
    t.feed("ê\u{301}ế漢─©\u{200d}® ".as_bytes());
    assert_eq!(text_at(&t, 0, 0), "ê\u{301}");
    assert_eq!(text_at(&t, 0, 1), "ế");
    assert_eq!(text_at(&t, 0, 2), "漢");
    assert_eq!(text_at(&t, 0, 4), "─");
    assert_eq!(text_at(&t, 0, 5), "©\u{200d}®");
    // The space after the cluster starts a cell of its own.
    assert_eq!(t.screen().cursor(), (0, 8));
}

#[test]
fn never_joins_agrees_with_grapheme_segmentation() {
    use unicode_segmentation::UnicodeSegmentation;

    let chars = (0..=char::MAX as u32)
        .filter_map(char::from_u32)
        .filter(|&c| never_joins(c));
    for c in chars {
        for pair in [['a', c], [c, 'a'], [c, c]] {
            let text = String::from_iter(pair);
            assert_eq!(text.graphemes(true).count(), 2, "{pair:?} form one cluster");
        }
    }
    // Printable ASCII next to one of each kind of character in the blocks.
    let ascii = (b' '..=b'~').map(char::from);
    for a in ascii {
        for c in ['é', 'ʰ', '\u{ad}', '©', 'ế', '─', '漢'] {
            for pair in [[a, c], [c, a]] {
                let text = String::from_iter(pair);
                assert_eq!(text.graphemes(true).count(), 2, "{pair:?} form one cluster");
            }
        }
    }
}

/// Runs of non-ASCII text are written a row at a time; the result must
/// be what printing them one character at a time gives (feeding a byte at
/// a time does that), at the edges too.
#[test]
fn text_runs_print_like_single_characters() {
    let cases: &[(usize, &str)] = &[
        // A wide character that doesn't fit wraps, leaving a gap.
        (5, "日本語éü"),
        // One column: wide characters don't fit at all.
        (1, "é日ü"),
        // Over existing text and the halves of wide characters.
        (6, "abcdef\r日本\x1b[2G語é"),
        // Without autowrap, the last column is overwritten.
        (4, "\x1b[?7léüàô日本"),
        // A pending wrap, then REP of the last character of a run.
        (3, "éüà\x1b[2b"),
        // Characters that join the cluster before them, inside a run.
        (8, "é\u{301}日\u{200d}🇻🇳€"),
    ];
    for &(cols, input) in cases {
        let mut whole = term(cols, 3);
        whole.feed(input.as_bytes());
        let mut bytewise = term(cols, 3);
        for byte in input.bytes() {
            bytewise.feed(&[byte]);
        }
        // What follows shows the pending wrap and where the cluster ends.
        for t in [&mut whole, &mut bytewise] {
            t.feed("x\u{301}".as_bytes());
        }
        let (a, b) = (whole.screen(), bytewise.screen());
        assert_eq!(a.grid().rows, b.grid().rows, "{cols} {input:?}");
        assert_eq!(a.grid().history, b.grid().history, "{cols} {input:?}");
        assert_eq!(a.cursor(), b.cursor(), "{cols} {input:?}");
    }
}

#[test]
fn characters_that_never_join_know_their_printed_width() {
    use unicode_width::UnicodeWidthChar;

    // Which characters never join is checked against segmentation above;
    // this checks the widths kept with them.
    for c in (0..=char::MAX as u32).filter_map(char::from_u32) {
        let expected = never_joins(c).then(|| c.width().unwrap_or(0).min(2));
        assert_eq!(alone_width(c), expected, "{c:?}");
    }
}

#[test]
fn characters_that_never_join_stay_apart_from_each_other() {
    use unicode_segmentation::UnicodeSegmentation;

    // One of each grapheme break kind `never_joins` lets through: other,
    // extended pictographic, Hangul LV and LVT syllables, an Indic
    // consonant (InCB=Consonant). Format characters such as the soft
    // hyphen count as controls, which nothing joins.
    let kinds = ['a', '©', '가', '각', 'क'];
    for kind in kinds {
        assert!(never_joins(kind), "{kind:?} should never join");
    }
    let chars = (0..=char::MAX as u32)
        .filter_map(char::from_u32)
        .filter(|&c| never_joins(c));
    for c in chars {
        for kind in kinds {
            for pair in [[kind, c], [c, kind]] {
                let text = String::from_iter(pair);
                assert_eq!(text.graphemes(true).count(), 2, "{pair:?} form one cluster");
            }
        }
    }
}

#[test]
fn joining_characters_are_told_apart() {
    // Extend, ZWJ, SpacingMark, Prepend, regional indicator, Hangul L, V, T.
    for c in [
        '\u{301}', '\u{200d}', '\u{903}', '\u{600}', '🇻', 'ᄀ', 'ᅡ', 'ᆨ',
    ] {
        assert!(!never_joins(c), "{c:?} can join");
    }
}

#[test]
fn a_cluster_at_the_last_column_without_autowrap_is_overwritten() {
    // The cursor stays on the last column, so a character that would join
    // the cluster there (U+0600 is a prepended mark: it joins whatever
    // follows) has nowhere to go. It overwrites the cell instead, as any
    // character does, rather than turning the cluster's own cell into a
    // continuation.
    let mut t = term(10, 1);
    t.feed("\x1b[?7lxxxxxxxxx\u{600}\u{600} ".as_bytes());
    assert_eq!(lines(&t), ["xxxxxxxxx"]);
    t.feed("\u{600}a".as_bytes());
    assert_eq!(text_at(&t, 0, 9), "a");
    assert!(!cell(&t, 0, 9).flags.contains(Flags::CONTINUATION));
}

#[test]
fn emoji_sequences_join_and_keep_their_width() {
    let mut t = term(20, 1);
    // A ZWJ family (2+0+2 columns) and a flag (1+1), as wcwidth counts.
    t.feed("👨\u{200d}👩🇻🇳!".as_bytes());
    assert_eq!(text_at(&t, 0, 0), "👨\u{200d}👩");
    assert!(cell(&t, 0, 2).flags.contains(Flags::CONTINUATION));
    assert_eq!(text_at(&t, 0, 2), "");
    assert_eq!(text_at(&t, 0, 4), "🇻🇳");
    assert!(cell(&t, 0, 5).flags.contains(Flags::CONTINUATION));
    assert_eq!(cell(&t, 0, 6).c, '!');
}

#[test]
fn hangul_jamo_join_into_one_syllable() {
    let mut t = term(10, 1);
    // A leading consonant (2 columns), then a vowel and a trailing
    // consonant (none each), then a precomposed syllable of its own.
    t.feed("\u{1100}\u{1161}\u{11a8}\u{ac00}".as_bytes());
    assert_eq!(text_at(&t, 0, 0), "\u{1100}\u{1161}\u{11a8}");
    assert_eq!(text_at(&t, 0, 2), "\u{ac00}");
}

#[test]
fn clusters_end_at_controls_and_new_clusters() {
    let mut t = term(10, 2);
    // A second flag starts a new cluster; so does anything after a CR.
    t.feed("🇻🇳🇫🇷\r\n\u{301}a".as_bytes());
    assert_eq!(text_at(&t, 0, 0), "🇻🇳");
    assert_eq!(text_at(&t, 0, 2), "🇫🇷");
    assert_eq!(text_at(&t, 1, 0), "a");
}

#[test]
fn variation_selector_is_kept_in_the_cluster() {
    let mut t = term(10, 1);
    t.feed("❤\u{fe0f}x".as_bytes());
    assert_eq!(text_at(&t, 0, 0), "❤\u{fe0f}");
    assert!(cell(&t, 0, 0).flags.contains(Flags::WIDE));
    assert_eq!(cell(&t, 0, 2).c, 'x');
    // The second cell is a spacer, without the cluster's characters.
    assert_eq!(extra(&t, 0, 1).cluster, 0);
    // It keeps the link, as the first cell does.
    t.feed("\r\x1b]8;;file:///a\x1b\\❤\u{fe0f}".as_bytes());
    assert_ne!(extra(&t, 0, 1).link, 0);
    assert_eq!(extra(&t, 0, 1).cluster, 0);
}

#[test]
fn split_input_across_feeds() {
    let mut t = term(10, 1);
    let bytes = "\x1b[31m中".as_bytes();
    for b in bytes {
        t.feed(std::slice::from_ref(b));
    }
    assert_eq!(cell(&t, 0, 0).c, '中');
    assert_eq!(cell(&t, 0, 0).fg, Color::Indexed(1));
}

#[test]
fn garbage_does_not_panic() {
    let mut t = term(7, 3);
    let mut random = Random(0x1234_5678);
    let mut bytes = Vec::new();
    for _ in 0..20_000 {
        let n = random.next();
        // Bias towards escape-sequence building blocks.
        let pool = b"\x1b[;?0123456789HJKLMPX@ABCDrmhl\r\n\x08\t\x1bM(0";
        bytes.push(match n % 3 {
            0 => (n >> 8) as u8,
            _ => pool[(n >> 8) % pool.len()],
        });
    }
    t.feed(&bytes);
    t.screen_mut().resize(3, 9);
    t.feed(&bytes);
    let (row, col) = t.screen().cursor();
    assert!(row < 9 && col < 3);
}

#[test]
fn emoji_presentation_selector_widens_character() {
    let mut t = term(10, 1);
    t.feed("\u{2744}\u{FE0F} x".as_bytes());
    assert!(cell(&t, 0, 0).flags.contains(Flags::WIDE));
    assert!(cell(&t, 0, 1).flags.contains(Flags::WIDE_SPACER));
    assert_eq!(cell(&t, 0, 3).c, 'x');
    assert_eq!(t.screen().cursor(), (0, 4));
}

#[test]
fn emoji_presentation_selector_is_ignored_where_it_does_not_apply() {
    // Not an emoji: the selector is dropped.
    let mut t = term(10, 1);
    t.feed("a\u{FE0F}b".as_bytes());
    assert_eq!(lines(&t), ["ab"]);
    assert!(!cell(&t, 0, 0).flags.contains(Flags::WIDE));

    // Already wide.
    let mut t = term(10, 1);
    t.feed("\u{1F600}\u{FE0F}x".as_bytes());
    assert_eq!(cell(&t, 0, 2).c, 'x');

    // No room in the last column.
    let mut t = term(3, 1);
    t.feed("ab\u{2744}\u{FE0F}".as_bytes());
    assert!(!cell(&t, 0, 2).flags.contains(Flags::WIDE));

    // Separated by an escape sequence.
    let mut t = term(10, 1);
    t.feed("\u{2744}\x1b[31m\u{FE0F}x".as_bytes());
    assert!(!cell(&t, 0, 0).flags.contains(Flags::WIDE));
    assert_eq!(cell(&t, 0, 1).c, 'x');
}

#[test]
fn emoji_presentation_at_second_to_last_column_sets_pending_wrap() {
    let mut t = term(4, 2);
    t.feed("ab\u{2744}\u{FE0F}c".as_bytes());
    assert!(cell(&t, 0, 2).flags.contains(Flags::WIDE));
    assert_eq!(lines(&t), ["ab\u{2744}", "c"]);
}

#[test]
fn grapheme_cluster_mode_is_reported_and_set() {
    let mut t = term(10, 1);
    t.feed(b"\x1b[?2027$p\x1b[?2027h\x1b[?2027$p\x1b[?2027l\x1b[?2027$p");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b[?2027;2$y\x1b[?2027;1$y\x1b[?2027;2$y"
    );
}

/// Whether the cell at `col` of the first row is a wide one, its spacer
/// after it.
fn is_wide(t: &Terminal, col: usize) -> bool {
    cell(t, 0, col).flags.contains(Flags::WIDE)
        && cell(t, 0, col + 1).flags.contains(Flags::WIDE_SPACER)
}

#[test]
fn grapheme_clusters_take_two_cells_in_grapheme_cluster_mode() {
    let mut t = term(20, 1);
    t.feed(b"\x1b[?2027h");
    // A ZWJ family, a flag, a skin tone, a narrow base that a skin tone
    // makes wide, and a conjunct: two cells each.
    t.feed("👨\u{200d}👩\u{200d}👧🇻🇳👍🏽☝🏽क्ष!".as_bytes());
    assert_eq!(text_at(&t, 0, 0), "👨\u{200d}👩\u{200d}👧");
    for col in [0, 2, 4, 6, 8] {
        assert!(is_wide(&t, col), "column {col}");
    }
    assert_eq!(text_at(&t, 0, 2), "🇻🇳");
    assert_eq!(text_at(&t, 0, 4), "👍🏽");
    assert_eq!(text_at(&t, 0, 6), "☝🏽");
    assert_eq!(text_at(&t, 0, 8), "क्ष");
    assert_eq!(cell(&t, 0, 10).c, '!');
    assert_eq!(t.screen().cursor(), (0, 11));
    let continued = (0..20).any(|col| cell(&t, 0, col).flags.contains(Flags::CONTINUATION));
    assert!(!continued);
}

#[test]
fn text_presentation_narrows_a_wide_character_in_grapheme_cluster_mode() {
    let mut t = term(10, 1);
    t.feed("\x1b[?2027h\u{231a}\u{fe0e}x".as_bytes());
    assert_eq!(text_at(&t, 0, 0), "\u{231a}\u{fe0e}");
    assert!(!cell(&t, 0, 0).flags.contains(Flags::WIDE));
    assert_eq!(cell(&t, 0, 1).c, 'x');
    // Not without the mode, nor after a narrow character.
    let mut t = term(10, 1);
    t.feed("\u{231a}\u{fe0e}x\x1b[?2027h\u{2744}\u{fe0e}y".as_bytes());
    assert!(is_wide(&t, 0));
    assert_eq!(cell(&t, 0, 2).c, 'x');
    assert_eq!(cell(&t, 0, 4).c, 'y');
}

#[test]
fn a_cluster_that_widens_in_the_last_column_wraps_in_grapheme_cluster_mode() {
    let mut t = term(4, 2);
    t.feed("\x1b[?2027habc☝🏽x".as_bytes());
    // `lines` shows each cell's first character.
    assert_eq!(lines(&t), ["abc", "☝x"]);
    assert!(cell(&t, 0, 3).flags.contains(Flags::WRAP_GAP));
    assert!(cell(&t, 1, 0).flags.contains(Flags::WIDE));
    assert_eq!(text_at(&t, 1, 0), "☝🏽");
    assert_eq!(t.screen().cursor(), (1, 3));
    // Without autowrap, it stays in its cell.
    let mut t = term(4, 1);
    t.feed("\x1b[?2027h\x1b[?7labc☝🏽".as_bytes());
    assert_eq!(text_at(&t, 0, 3), "☝🏽");
    assert!(!cell(&t, 0, 3).flags.contains(Flags::WIDE));
}

#[test]
fn a_cluster_that_widens_pushes_the_text_after_it_in_insert_mode() {
    let mut t = term(10, 1);
    t.feed("XYZ\r\x1b[4h\x1b[?2027h☝🏽".as_bytes());
    assert!(is_wide(&t, 0));
    assert_eq!((cell(&t, 0, 2).c, cell(&t, 0, 4).c), ('X', 'Z'));
    // VS16 too, with or without the mode.
    let mut t = term(10, 1);
    t.feed("XYZ\r\x1b[4h\u{2744}\u{fe0f}".as_bytes());
    assert!(is_wide(&t, 0));
    assert_eq!((cell(&t, 0, 2).c, cell(&t, 0, 4).c), ('X', 'Z'));
}

#[test]
fn a_wrapped_cluster_keeps_its_link_and_takes_later_characters() {
    let mut t = term(4, 2);
    t.feed("\x1b[?2027h\x1b]8;;file:///a\x1b\\abc\u{2744}\u{fe0f}\u{200d}🔥x".as_bytes());
    assert_eq!(text_at(&t, 1, 0), "\u{2744}\u{fe0f}\u{200d}🔥");
    assert!(cell(&t, 1, 0).flags.contains(Flags::WIDE));
    assert_eq!(t.screen().link(extra(&t, 1, 0).link), Some("file:///a"));
    assert_eq!(cell(&t, 1, 2).c, 'x');
}

#[test]
fn text_presentation_at_the_second_to_last_column_ends_the_pending_wrap() {
    let mut t = term(4, 2);
    t.feed("\x1b[?2027hab\u{231a}\u{fe0e}x".as_bytes());
    assert_eq!(lines(&t), ["ab\u{231a}x", ""]);
    // A wide cluster there waits to wrap, as a wide character does.
    let mut t = term(4, 2);
    t.feed("\x1b[?2027hab👍🏽x".as_bytes());
    assert!(cell(&t, 0, 2).flags.contains(Flags::WIDE));
    assert_eq!(lines(&t), ["ab👍", "x"]);
}

#[test]
fn clusters_keep_their_characters_widths_without_grapheme_cluster_mode() {
    let mut t = term(20, 1);
    t.feed("\x1b[?2027h\x1b[?2027l👍🏽!".as_bytes());
    assert_eq!(text_at(&t, 0, 0), "👍🏽");
    assert!(cell(&t, 0, 2).flags.contains(Flags::CONTINUATION));
    assert_eq!(cell(&t, 0, 4).c, '!');
}

#[test]
fn osc_12_sets_and_resets_cursor_color() {
    let mut t = term(10, 1);
    assert_eq!(t.screen().cursor_color(), None);
    t.feed(b"\x1b]12;#ff8000\x07");
    assert_eq!(t.screen().cursor_color(), Some(Rgb::new(255, 128, 0)));
    t.feed(b"\x1b]12;rgb:00/80/ff\x1b\\");
    assert_eq!(t.screen().cursor_color(), Some(Rgb::new(0, 128, 255)));
    t.feed(b"\x1b]112\x07");
    assert_eq!(t.screen().cursor_color(), None);
    // Invalid specifications are ignored.
    t.feed(b"\x1b]12;not-a-color\x07");
    assert_eq!(t.screen().cursor_color(), None);
}

#[test]
fn osc_12_query_reports_current_color() {
    let mut t = term(10, 1);
    t.screen_mut().set_default_colors(DefaultColors {
        cursor: Rgb::new(0x12, 0x34, 0x56),
        ..DefaultColors::default()
    });
    t.feed(b"\x1b]12;?\x07");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b]12;rgb:1212/3434/5656\x07"
    );
    t.feed(b"\x1b]12;#ffffff\x07\x1b]12;?\x1b\\");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b]12;rgb:ffff/ffff/ffff\x1b\\"
    );
}

#[test]
fn full_reset_restores_cursor_color() {
    let mut t = term(10, 1);
    t.screen_mut().set_default_colors(DefaultColors {
        cursor: Rgb::new(1, 2, 3),
        ..DefaultColors::default()
    });
    t.feed(b"\x1b]12;#ffffff\x07\x1bc\x1b]12;?\x07");
    assert_eq!(t.screen().cursor_color(), None);
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b]12;rgb:0101/0202/0303\x07"
    );
}

fn colors() -> DefaultColors {
    let mut palette = [Rgb::new(0, 0, 0); 256];
    palette[1] = Rgb::new(0xaa, 0, 0);
    DefaultColors {
        foreground: Rgb::new(0xdc, 0xdc, 0xdc),
        background: Rgb::new(0x18, 0x18, 0x18),
        cursor: Rgb::new(0xff, 0xff, 0xff),
        palette,
    }
}

#[test]
fn osc_10_11_query_and_set() {
    let mut t = term(10, 1);
    t.screen_mut().set_default_colors(colors());
    t.feed(b"\x1b]11;?\x1b\\\x1b]10;?\x07");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b]11;rgb:1818/1818/1818\x1b\\\x1b]10;rgb:dcdc/dcdc/dcdc\x07"
    );
    // OSC 10 with two colors also sets the background.
    t.feed(b"\x1b]10;#ffffff;#000000\x07");
    let o = t.screen().color_overrides();
    assert_eq!(o.foreground, Some(Rgb::new(255, 255, 255)));
    assert_eq!(o.background, Some(Rgb::new(0, 0, 0)));
    t.feed(b"\x1b]11;?\x07");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b]11;rgb:0000/0000/0000\x07"
    );
    t.feed(b"\x1b]110\x07\x1b]111\x07");
    assert!(t.screen().color_overrides().is_empty());
}

#[test]
fn osc_4_palette_query_set_and_reset() {
    let mut t = term(10, 1);
    t.screen_mut().set_default_colors(colors());
    t.feed(b"\x1b]4;1;?\x07");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b]4;1;rgb:aaaa/0000/0000\x07"
    );
    t.feed(b"\x1b]4;1;#00ff00;200;#0000ff\x07");
    let o = t.screen().color_overrides();
    assert_eq!(o.palette[1], Some(Rgb::new(0, 255, 0)));
    assert_eq!(o.palette[200], Some(Rgb::new(0, 0, 255)));
    t.feed(b"\x1b]104;1\x07");
    assert_eq!(t.screen().color_overrides().palette[1], None);
    assert_eq!(
        t.screen().color_overrides().palette[200],
        Some(Rgb::new(0, 0, 255))
    );
    t.feed(b"\x1b]104\x07");
    assert!(t.screen().color_overrides().is_empty());
}

#[test]
fn osc_4_and_104_take_many_colors() {
    let mut t = term(10, 1);
    let pairs: Vec<String> = (0..20).map(|i| format!("{i};#0000{i:02x}")).collect();
    t.feed(format!("\x1b]4;{}\x07", pairs.join(";")).as_bytes());
    let o = t.screen().color_overrides();
    for (i, color) in (0u8..).zip(&o.palette[..20]) {
        assert_eq!(*color, Some(Rgb::new(0, 0, i)), "color {i}");
    }
    let indexes: Vec<String> = (0..20).map(|i| i.to_string()).collect();
    t.feed(format!("\x1b]104;{}\x07", indexes.join(";")).as_bytes());
    assert!(t.screen().color_overrides().is_empty());
}

#[test]
fn color_specifications() {
    assert_eq!(super::parse_color(b"#fff"), Ok(Rgb::new(255, 255, 255)));
    assert_eq!(
        super::parse_color(b"#102030"),
        Ok(Rgb::new(0x10, 0x20, 0x30))
    );
    assert_eq!(super::parse_color(b"rgb:f/0/8"), Ok(Rgb::new(255, 0, 136)));
    assert_eq!(
        super::parse_color(b"rgb:ffff/0000/8080"),
        Ok(Rgb::new(255, 0, 128))
    );
    assert!(super::parse_color(b"rgb:1/2").is_err());
    assert!(super::parse_color(b"rgb:1/2/3/4").is_err());
    assert!(super::parse_color(b"#12345").is_err());
    assert!(super::parse_color(b"red").is_err());
}

#[test]
fn underline_styles() {
    let mut t = term(10, 1);
    t.feed(b"\x1b[4ma\x1b[4:3mb\x1b[4:2mc\x1b[21md\x1b[4:4me\x1b[4:5mf\x1b[4:0mg\x1b[4m\x1b[24mh");
    let styles: Vec<_> = (0..8).map(|c| cell(&t, 0, c).flags.underline()).collect();
    use Underline::*;
    assert_eq!(
        styles,
        [Single, Curly, Double, Double, Dotted, Dashed, None, None]
    );
}

#[test]
fn underline_color() {
    let mut t = term(10, 1);
    // Neovim's colon form, the semicolon form, then reset.
    t.feed(b"\x1b[4:3;58:2::255:0:0ma\x1b[58;5;4mb\x1b[59mc\x1b[0md");
    assert_eq!(
        extra(&t, 0, 0).underline_color,
        Color::Rgb(Rgb::new(255, 0, 0))
    );
    assert_eq!(extra(&t, 0, 1).underline_color, Color::Indexed(4));
    assert_eq!(extra(&t, 0, 2).underline_color, Color::Default);
    assert_eq!(cell(&t, 0, 3).flags.underline(), Underline::None);
    // The color doesn't leak into the text color.
    assert_eq!(cell(&t, 0, 0).fg, Color::Default);
}

#[test]
fn decrqss_reports_sgr() {
    let mut t = term(10, 1);
    t.feed(b"\x1bP$qm\x1b\\");
    assert_eq!(t.screen_mut().take_responses(), b"\x1bP1$r0m\x1b\\");

    // Neovim's undercurl probe: set 4:3, then ask.
    t.feed(b"\x1b[0m\x1b[4:3m\x1bP$qm\x1b\\");
    assert_eq!(t.screen_mut().take_responses(), b"\x1bP1$r0;4:3m\x1b\\");

    t.feed(b"\x1b[0;1;3;31;104;38:2::1:2:3;58:5:9m\x1bP$qm\x1b\\");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1bP1$r0;1;3;38:2::1:2:3;104;58:5:9m\x1b\\"
    );
}

#[test]
fn decrqss_reports_other_settings() {
    let mut t = term(10, 5);
    t.feed(b"\x1b[2;4r\x1bP$qr\x1b\\");
    assert_eq!(t.screen_mut().take_responses(), b"\x1bP1$r2;4r\x1b\\");
    t.feed(b"\x1b[5 q\x1bP$q q\x1b\\");
    assert_eq!(t.screen_mut().take_responses(), b"\x1bP1$r5 q\x1b\\");
    // Unknown requests are reported as invalid.
    t.feed(b"\x1bP$qx\x1b\\");
    assert_eq!(t.screen_mut().take_responses(), b"\x1bP0$r\x1b\\");
    // Other DCS strings are ignored (here XTGETTCAP).
    t.feed(b"\x1bP+q544e\x1b\\");
    assert!(t.screen_mut().take_responses().is_empty());
}

#[test]
fn mouse_modes() {
    let mut t = term(10, 1);
    assert_eq!(t.screen().modes.mouse, MouseMode::Off);
    t.feed(b"\x1b[?1000h\x1b[?1006h");
    assert_eq!(t.screen().modes.mouse, MouseMode::Normal);
    assert_eq!(t.screen().modes.mouse_encoding, MouseEncoding::Sgr);
    // The last mode set wins; resetting another mode leaves it alone.
    t.feed(b"\x1b[?1003h\x1b[?1002l");
    assert_eq!(t.screen().modes.mouse, MouseMode::AnyMotion);
    t.feed(b"\x1b[?1003l\x1b[?1006l");
    assert_eq!(t.screen().modes.mouse, MouseMode::Off);
    assert_eq!(t.screen().modes.mouse_encoding, MouseEncoding::Legacy);
    // The encodings exclude each other; resetting another one does nothing.
    t.feed(b"\x1b[?1006h\x1b[?1016h\x1b[?1006l");
    assert_eq!(t.screen().modes.mouse_encoding, MouseEncoding::SgrPixels);
    t.feed(b"\x1b[?1015h");
    assert_eq!(t.screen().modes.mouse_encoding, MouseEncoding::Urxvt);
    t.feed(b"\x1b[?1016$p\x1b[?1015$p");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b[?1016;2$y\x1b[?1015;1$y"
    );
    t.feed(b"\x1b[?1015l");
    assert_eq!(t.screen().modes.mouse_encoding, MouseEncoding::Legacy);
    t.feed(b"\x1b[?1005h\x1b[?1005$p");
    assert_eq!(t.screen().modes.mouse_encoding, MouseEncoding::Utf8);
    assert_eq!(t.screen_mut().take_responses(), b"\x1b[?1005;1$y");
    t.feed(b"\x1b[?1006h\x1b[?1005l");
    assert_eq!(t.screen().modes.mouse_encoding, MouseEncoding::Sgr);
    t.feed(b"\x1b[?1005h\x1b[?1005l");
    assert_eq!(t.screen().modes.mouse_encoding, MouseEncoding::Legacy);
    t.feed(b"\x1b[?9h");
    assert_eq!(t.screen().modes.mouse, MouseMode::X10);
    // The detailed encoding keeps the others' values.
    t.feed(b"\x1b[?1006h\x1b[?5523h\x1b[?5523$p");
    assert!(t.screen().modes.detailed_mouse);
    assert_eq!(t.screen().modes.mouse_encoding, MouseEncoding::Sgr);
    assert_eq!(t.screen_mut().take_responses(), b"\x1b[?5523;1$y");
    // A full reset turns reporting off.
    t.feed(b"\x1b[?1002h\x1bc");
    assert_eq!(t.screen().modes.mouse, MouseMode::Off);
    assert!(!t.screen().modes.detailed_mouse);
}

/// A 1×1 RGB image with id 1, as a kitty graphics transmission.
const IMAGE: &[u8] = b"\x1b_Ga=t,i=1,f=24,s=1,v=1;AAAA\x1b\\";

#[test]
fn apc_strings_are_hidden_from_the_parser() {
    let mut t = term(10, 2);
    t.feed(b"a\x1b_Xunknown\x1b\\b");
    assert_eq!(lines(&t), ["ab", ""]);
    // Split anywhere, even between ESC and `_` or `\`.
    let mut t = term(10, 2);
    let input = b"a\x1b_Gi=7,a=q,s=1,v=1,f=24;AAAA\x1b\\b\x1b[1mc";
    for byte in input {
        t.feed(&[*byte]);
    }
    assert_eq!(lines(&t), ["abc", ""]);
    assert!(cell(&t, 0, 2).flags.contains(Flags::BOLD));
    assert_eq!(t.screen_mut().take_responses(), b"\x1b_Gi=7;OK\x1b\\");
}

#[test]
fn introducers_are_told_from_other_sequences() {
    use super::{Introducer, StringKind, introducer};

    let whole = |bytes: &[u8]| match introducer(bytes) {
        Some(Introducer::Whole(kind)) => Some(kind),
        _ => None,
    };
    let partial = |bytes: &[u8]| match introducer(bytes) {
        Some(Introducer::Partial(start)) => Some(start),
        _ => None,
    };
    assert_eq!(whole(b"\x1b_Gx"), Some(StringKind::Apc));
    assert_eq!(whole(b"\x1b]52;c;"), Some(StringKind::Clipboard));
    assert_eq!(partial(b"\x1b"), Some(&b"\x1b"[..]));
    assert_eq!(partial(b"\x1b]5"), Some(&b"\x1b]5"[..]));
    for other in [
        &b"\x1b[1m"[..],
        b"\x1b]0;t",
        b"\x1b]53;",
        b"\x1bP",
        b"\x1b\\",
    ] {
        assert!(introducer(other).is_none(), "{other:?}");
    }
}

#[test]
fn escape_sequence_cuts_apc_short() {
    let mut t = term(10, 2);
    t.feed(b"\x1b_Gjunk\x1b[1mx");
    assert_eq!(lines(&t), ["x", ""]);
    assert!(cell(&t, 0, 0).flags.contains(Flags::BOLD));
}

#[test]
fn placing_an_image_moves_the_cursor_past_it() {
    let mut t = term(10, 4);
    t.screen_mut().set_cell_size(10, 20);
    t.feed(IMAGE);
    t.feed(b"\x1b_Ga=p,i=1,c=3,r=2\x1b\\");
    assert_eq!(t.screen().cursor(), (1, 3));
    // C=1 leaves it.
    t.feed(b"\x1b_Ga=p,i=1,c=3,r=2,C=1\x1b\\");
    assert_eq!(t.screen().cursor(), (1, 3));
    // At the bottom, the screen scrolls to make room.
    t.feed(b"\x1b[4;1H\x1b_Ga=p,i=1,c=2,r=3\x1b\\");
    assert_eq!(t.screen().cursor(), (3, 2));
    let placements = t.screen().graphics().placements();
    assert_eq!(placements[2].line - t.screen().grid().scrolled as i64, 1);
}

/// A 200×100 RGB image, too large to be decoded on the spot, placed at
/// the cursor over 2×2 cells.
fn large_image() -> Vec<u8> {
    // Three bytes per group: one per pixel.
    let payload = "AAAA".repeat(200 * 100);
    format!("\x1b_Ga=T,i=2,f=24,s=200,v=100,c=2,r=2;{payload}\x1b\\").into_bytes()
}

#[test]
fn feeding_stops_at_a_large_image_until_it_is_decoded() {
    let mut t = term(10, 4);
    let mut input = b"a".to_vec();
    input.extend(large_image());
    input.extend(b"xy");
    let Fed::Paused { consumed, decode } = t.feed_until_decode(&input) else {
        panic!("a large image should be decoded later");
    };
    assert_eq!(consumed, input.len() - 2);
    // Nothing after it yet, nor the image.
    assert_eq!(lines(&t), ["a", "", "", ""]);
    assert!(t.screen().graphics().placements().is_empty());
    t.finish_decode(decode.run());
    assert_eq!(t.screen().graphics().placements().len(), 1);
    assert!(matches!(t.feed_until_decode(&input[consumed..]), Fed::All));
    // The text goes past the image, as if it had been decoded at once.
    assert_eq!(lines(&t), ["a", "   xy", "", ""]);
    assert_eq!(t.screen_mut().take_responses(), b"\x1b_Gi=2;OK\x1b\\");
}

#[test]
fn a_decode_that_never_finished_fails_the_transmission() {
    let mut t = term(10, 4);
    let mut input = large_image();
    input.extend(b"x");
    let Fed::Paused { consumed, decode } = t.feed_until_decode(&input) else {
        panic!("a large image should be decoded later");
    };
    t.finish_decode(decode.failed());
    assert!(matches!(t.feed_until_decode(&input[consumed..]), Fed::All));
    assert!(t.screen().graphics().placements().is_empty());
    assert_eq!(lines(&t), ["x", "", "", ""]);
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b_Gi=2;EIO: cannot decode the image\x1b\\"
    );
}

#[test]
fn feed_decodes_images_as_they_come() {
    let mut t = term(10, 4);
    let mut input = large_image();
    input.extend(b"x");
    t.feed(&input);
    assert_eq!(t.screen().graphics().placements().len(), 1);
    assert_eq!(lines(&t), ["", "  x", "", ""]);
}

#[test]
fn small_images_are_decoded_on_the_spot() {
    let mut t = term(10, 2);
    let mut input = IMAGE.to_vec();
    input.extend(b"x");
    assert!(matches!(t.feed_until_decode(&input), Fed::All));
    assert!(t.screen().graphics().image_by_id(1).is_some());
}

#[test]
fn images_scroll_with_the_text() {
    let mut t = term(10, 3);
    t.feed(IMAGE);
    t.feed(b"\x1b[2;1H\x1b_Ga=p,i=1,C=1\x1b\\");
    let line = |t: &Terminal| {
        let screen = t.screen();
        screen.graphics().placements()[0].line - screen.grid().scrolled as i64
    };
    assert_eq!(line(&t), 1);
    t.feed(b"\x1b[3;1H\n");
    assert_eq!(line(&t), 0);
    // Deleting lines above moves it up within the region; off the top of
    // it, it is gone.
    t.feed(b"\x1b[1;1H\x1b[L");
    assert_eq!(line(&t), 1);
    t.feed(b"\x1b[2;3r\x1b[2;1H\x1b[M");
    assert!(t.screen().graphics().placements().is_empty());
}

#[test]
fn clearing_the_screen_removes_images() {
    let mut t = term(10, 3);
    t.feed(IMAGE);
    t.feed(b"\x1b_Ga=p,i=1\x1b\\");
    t.feed(b"\x1b[2J");
    assert!(t.screen().graphics().placements().is_empty());
}

#[test]
fn alternate_screen_has_its_own_images() {
    let mut t = term(10, 3);
    t.feed(IMAGE);
    t.feed(b"\x1b_Ga=p,i=1\x1b\\");
    t.feed(b"\x1b[?1049h");
    assert!(t.screen().graphics().placements().is_empty());
    t.feed(IMAGE);
    t.feed(b"\x1b_Ga=p,i=1\x1b\\\x1b[?1049l");
    assert_eq!(t.screen().graphics().placements().len(), 1);
}

#[test]
fn leaving_the_alternate_screen_drops_its_images() {
    let mut t = term(10, 3);
    t.feed(b"\x1b[?47h");
    t.feed(IMAGE);
    t.feed(b"\x1b_Ga=p,i=1\x1b\\");
    assert_eq!(t.screen().graphics().placements().len(), 1);
    // Mode 47 doesn't clear on entry, but nothing could show them again.
    t.feed(b"\x1b[?47l\x1b[?47h");
    assert!(t.screen().graphics().placements().is_empty());
    assert!(t.screen().graphics().is_empty());
}

/// A 20×36 red sixel image: 2×2 cells of 10×20 pixels.
const SIXEL: &[u8] = b"\x1bPq\"1;1;20;36#1;2;100;0;0!20~-!20~-!20~-!20~-!20~-!20~\x1b\\";

#[test]
fn sixel_image_is_placed_at_the_cursor_and_leaves_it_on_its_last_row() {
    let mut t = term(10, 4);
    t.screen_mut().set_cell_size(10, 20);
    t.feed(b"\x1b[1;3H");
    t.feed(SIXEL);
    let placements = t.screen().graphics().placements();
    assert_eq!(placements.len(), 1);
    assert_eq!((placements[0].line, placements[0].col), (0, 2));
    let image = t
        .screen()
        .image(placements[0].image)
        .expect("the image is stored");
    assert_eq!((image.width, image.height), (20, 36));
    assert_eq!(image.pixels[..4], [255, 0, 0, 255]);
    // The decoder's canvas grew by doubling; the stored image is exact.
    assert_eq!(image.pixels.capacity(), image.pixels.len());
    assert_eq!(t.screen().cursor(), (1, 2));
    // At the bottom, the screen scrolls to make room.
    t.feed(b"\x1b[4;1H");
    t.feed(SIXEL);
    assert_eq!(t.screen().cursor(), (3, 0));
    let screen = t.screen();
    assert_eq!(
        screen.graphics().placements()[1].line - screen.grid().scrolled as i64,
        2
    );
}

#[test]
fn sixel_cursor_right_mode_leaves_the_cursor_right_of_the_image() {
    let mut t = term(10, 4);
    t.screen_mut().set_cell_size(10, 20);
    t.feed(b"\x1b[?8452h\x1b[1;3H");
    t.feed(SIXEL);
    assert_eq!(t.screen().cursor(), (1, 4));
    // Past the right margin, the next row's first column.
    t.feed(b"\x1b[1;9H");
    t.feed(SIXEL);
    assert_eq!(t.screen().cursor(), (2, 0));
    t.feed(b"\x1b[?8452$p");
    assert_eq!(t.screen_mut().take_responses(), b"\x1b[?8452;1$y");
}

#[test]
fn sixel_display_mode_places_images_at_the_top_left_without_scrolling() {
    // One row of 20 pixels: the 36-pixel-high image is cut to it, nothing
    // scrolls and the cursor stays.
    let mut t = term(10, 1);
    t.screen_mut().set_cell_size(10, 20);
    t.feed(b"ab\x1b[?80h");
    t.feed(SIXEL);
    assert_eq!(t.screen().cursor(), (0, 2));
    assert_eq!(t.screen().grid().scrolled, 0);
    let placements = t.screen().graphics().placements();
    assert_eq!((placements[0].line, placements[0].col), (0, 0));
    let image = t.screen().image(placements[0].image).unwrap();
    assert_eq!((image.width, image.height), (20, 20));
    assert_eq!(image.pixels.len(), 20 * 20 * 4);
    t.feed(b"\x1b[?80$p");
    assert_eq!(t.screen_mut().take_responses(), b"\x1b[?80;1$y");
}

#[test]
fn text_written_over_a_sixel_image_cuts_its_cells_out() {
    let mut t = term(10, 4);
    t.screen_mut().set_cell_size(10, 20);
    t.feed(SIXEL);
    // Beside it, the image stays whole.
    t.feed(b"\x1b[1;3Hab\x1b[2;3H\x1b[K");
    assert_eq!(t.screen().graphics().placements().len(), 1);
    // The cell at row 1, column 1: the row above and the cell to its left stay.
    t.feed(b"\x1b[2;2Hx");
    let pieces: Vec<_> = t
        .screen()
        .graphics()
        .placements()
        .iter()
        .map(|p| (p.line, p.col, p.source))
        .collect();
    assert_eq!(pieces, [(0, 0, [0, 0, 20, 20]), (1, 0, [0, 20, 10, 16])]);
    // Erasing whole rows leaves nothing.
    t.feed(b"\x1b[H\x1b[2J");
    t.feed(SIXEL);
    t.feed(b"\x1b[1;1H\x1b[2K\x1b[2;1H\x1b[2K");
    assert!(t.screen().graphics().placements().is_empty());
    assert!(t.screen().graphics().is_empty());
}

#[test]
fn text_cuts_sixel_images_moved_down_or_resized() {
    let mut t = term(10, 6);
    t.screen_mut().set_cell_size(10, 20);
    t.feed(SIXEL);
    // Text below the image leaves it alone.
    t.feed(b"\x1b[6;1Hbelow");
    assert_eq!(t.screen().graphics().placements().len(), 1);
    // Scrolled down two rows (SD), it is cut where text is written.
    t.feed(b"\x1b[2T\x1b[4;1Hx");
    assert_eq!(t.screen().graphics().placements()[0].line, 2);
    assert_ne!(t.screen().graphics().placements()[0].source, [0, 0, 20, 36]);

    let mut t = term(10, 6);
    t.screen_mut().set_cell_size(10, 20);
    t.feed(SIXEL);
    t.feed(b"\x1b[6;1Hbelow");
    // Smaller cells: the image now spans four rows.
    t.screen_mut().set_cell_size(10, 10);
    t.feed(b"\x1b[4;1Hx");
    assert_ne!(t.screen().graphics().placements()[0].source, [0, 0, 20, 36]);
}

#[test]
fn sixel_cuts_follow_a_cell_size_change() {
    let pieces = |t: &Terminal| -> Vec<(i64, usize, [u32; 4])> {
        let placements = t.screen().graphics().placements();
        placements
            .iter()
            .map(|p| (p.line, p.col, p.source))
            .collect()
    };
    let mut t = term(10, 6);
    t.screen_mut().set_cell_size(10, 20);
    t.feed(SIXEL);
    t.feed(b"\x1b[2;2Hx");
    let cut = [(0, 0, [0, 0, 20, 20]), (1, 0, [0, 20, 10, 16])];
    assert_eq!(pieces(&t), cut);
    // The image keeps its pixel size and spans 4×4 smaller cells; only the
    // cell the text is in stays cut out of it.
    t.screen_mut().set_cell_size(5, 10);
    assert_eq!(
        pieces(&t),
        [
            (0, 0, [0, 0, 20, 10]),
            (2, 0, [0, 20, 20, 16]),
            (1, 0, [0, 10, 5, 10]),
            (1, 2, [10, 10, 10, 10]),
        ]
    );
    t.screen_mut().set_cell_size(10, 20);
    assert_eq!(pieces(&t), cut);

    // A column of text is cut out as one rectangle, not row by row.
    let mut t = term(10, 6);
    t.screen_mut().set_cell_size(5, 10);
    t.feed(SIXEL);
    t.feed(b"\x1b[1;2Hx\x1b[2;2Hx\x1b[3;2Hx");
    t.screen_mut().set_cell_size(4, 9);
    assert_eq!(
        pieces(&t),
        [
            (3, 0, [0, 27, 20, 9]),
            (0, 0, [0, 0, 4, 27]),
            (0, 2, [8, 0, 12, 27]),
        ]
    );
}

#[test]
fn sixel_image_replaces_the_sixel_images_it_covers() {
    let mut t = term(10, 4);
    t.screen_mut().set_cell_size(10, 20);
    t.feed(SIXEL);
    t.feed(b"\x1b[1;1H");
    t.feed(SIXEL);
    assert_eq!(t.screen().graphics().placements().len(), 1);
    // Kitty images stay under it.
    t.feed(IMAGE);
    t.feed(b"\x1b_Ga=p,i=1,C=1\x1b\\\x1b[1;1H");
    t.feed(SIXEL);
    assert_eq!(t.screen().graphics().placements().len(), 2);
}

#[test]
fn reports_sixel_support() {
    let mut t = term(80, 24);
    t.screen_mut().set_cell_size(9, 18);
    t.feed(b"\x1b[c\x1b[?1;1;0S\x1b[?2;1;0S\x1b[?2;4;0S\x1b[?1;3;0S\x1b[?3;1;0S");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b[?62;4;22c\x1b[?1;0;256S\x1b[?2;0;720;432S\x1b[?2;0;4096;4096S\x1b[?1;3;0S\x1b[?3;1;0S"
    );
}

#[test]
fn reports_name_and_version() {
    let mut t = term(80, 24);
    t.feed(b"\x1b[>q\x1b[>0q\x1b[>1q");
    let reply = concat!("\x1bP>|jotty ", env!("CARGO_PKG_VERSION"), "\x1b\\");
    assert_eq!(t.screen_mut().take_responses(), reply.repeat(2).as_bytes());
}

#[test]
fn reports_pixel_sizes() {
    let mut t = term(80, 24);
    t.screen_mut().set_cell_size(9, 18);
    t.feed(b"\x1b[16t\x1b[14t\x1b[18t");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b[6;18;9t\x1b[4;432;720t\x1b[8;24;80t"
    );
}

#[test]
fn modify_other_keys_is_set_queried_and_reset() {
    let mut t = term(10, 2);
    let level = |t: &Terminal| t.screen().modes.modify_other_keys;
    t.feed(b"\x1b[?4m");
    assert_eq!(t.screen_mut().take_responses(), b"\x1b[>4;0m");
    t.feed(b"\x1b[>4;2m");
    assert_eq!(level(&t), 2);
    t.feed(b"\x1b[?4m");
    assert_eq!(t.screen_mut().take_responses(), b"\x1b[>4;2m");
    // Other resources and unknown levels leave it alone.
    t.feed(b"\x1b[>1;2m\x1b[>4;7m");
    assert_eq!(level(&t), 2);
    t.feed(b"\x1b[>4m");
    assert_eq!(level(&t), 0);
    t.feed(b"\x1b[>4;1m\x1b[>m");
    assert_eq!(level(&t), 0);
    t.feed(b"\x1b[>4;1m\x1b[>4n");
    assert_eq!(level(&t), 0);
    t.feed(b"\x1b[>4;1m\x1bc");
    assert_eq!(level(&t), 0);
    // The SGR that `CSI > … m` resembles isn't applied.
    t.feed(b"\x1b[>4;1m");
    assert_eq!(cell(&t, 0, 0).flags, Cell::default().flags);
}

#[test]
fn keyboard_flags_push_pop_and_set() {
    let mut t = term(10, 2);
    t.feed(b"\x1b[?u");
    assert_eq!(t.screen_mut().take_responses(), b"\x1b[?0u");
    t.feed(b"\x1b[>1u\x1b[>29u");
    assert_eq!(t.screen().keyboard_flags(), 29);
    t.feed(b"\x1b[=2;3u");
    assert_eq!(t.screen().keyboard_flags(), 29);
    t.feed(b"\x1b[=2;2u");
    assert_eq!(t.screen().keyboard_flags(), 31);
    t.feed(b"\x1b[<u");
    assert_eq!(t.screen().keyboard_flags(), 1);
    t.feed(b"\x1b[<5u");
    assert_eq!(t.screen().keyboard_flags(), 0);
    // `CSI u` without a marker still restores the cursor.
    t.feed(b"ab\x1b[s\x1b[1;1H\x1b[u");
    assert_eq!(t.screen().cursor(), (0, 2));
}

#[test]
fn screens_have_their_own_keyboard_flags() {
    let mut t = term(10, 2);
    t.feed(b"\x1b[>1u\x1b[?1049h");
    assert_eq!(t.screen().keyboard_flags(), 0);
    t.feed(b"\x1b[>15u\x1b[?1049l");
    assert_eq!(t.screen().keyboard_flags(), 1);
}

#[test]
fn osc_9_notification() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]9;Build done; 3 warnings\x07");
    assert_eq!(
        t.screen_mut().take_notifications(),
        [NotifyRequest::Show(Notification::new(
            None,
            "Build done; 3 warnings".into()
        ))]
    );
    assert!(t.screen_mut().take_notifications().is_empty());
}

#[test]
fn osc_7700_password_sets_and_clears() {
    let mut t = term(10, 1);
    assert!(!t.screen().password_prompt());
    t.feed(b"\x1b]7700;password;1\x1b\\");
    assert!(t.screen().password_prompt());
    t.feed(b"\x1b]7700;password;0\x07");
    assert!(!t.screen().password_prompt());
    t.feed(b"\x1b]7700;password;1\x07");
    assert!(t.screen().password_prompt());
}

#[test]
fn osc_7700_password_ignores_other_values() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]7700;password;1\x07");
    for bad in [
        &b"\x1b]7700;password;2\x07"[..],
        b"\x1b]7700;password;\x07",
        b"\x1b]7700;password\x07",
        b"\x1b]7700;password;11\x07",
        b"\x1b]7700;other;0\x07",
        b"\x1b]7700;password;0;x\x07",
    ] {
        t.feed(bad);
        assert!(t.screen().password_prompt(), "{bad:?}");
    }
}

#[test]
fn osc_7700_password_change_marks_dirty() {
    let mut t = term(10, 1);
    let _ = t.screen_mut().take_dirty();
    t.feed(b"\x1b]7700;password;1\x07");
    assert!(t.screen_mut().take_dirty());
    t.feed(b"\x1b]7700;password;1\x07");
    assert!(!t.screen_mut().take_dirty());
}

#[test]
fn change_count_moves_with_output_and_not_without() {
    let mut t = term(10, 1);
    let _ = t.screen_mut().take_dirty();
    let before = t.screen().change_count();
    assert_eq!(t.screen().change_count(), before);
    t.feed(b"a");
    let fed = t.screen().change_count();
    assert_ne!(fed, before);
    // Taking the change doesn't make it look like a new one.
    let _ = t.screen_mut().take_dirty();
    assert_eq!(t.screen().change_count(), fed);
    t.feed(b"b");
    assert_ne!(t.screen().change_count(), fed);
}

#[test]
fn change_count_is_only_stable_while_clean() {
    let mut t = term(10, 1);
    let _ = t.screen_mut().take_dirty();
    let clean = t.screen().change_count();
    t.feed(b"a");
    // A count read now is shared by the changes that follow, so it is
    // flagged as unreliable.
    assert!(t.screen().is_dirty());
    let during = t.screen().change_count();
    t.feed(b"b");
    assert_eq!(t.screen().change_count(), during);
    let _ = t.screen_mut().take_dirty();
    assert!(!t.screen().is_dirty());
    // The settled screen differs from the one before the changes.
    assert_ne!(t.screen().change_count(), clean);
}

#[test]
fn soft_reset_on_the_alt_screen_keeps_the_primary_saved_cursor() {
    let mut t = term(10, 5);
    t.feed(b"\x1b[3;4H\x1b[?1049h\x1b[1;1H\x1b[!p\x1b[?1049l");
    assert_eq!(t.screen().cursor(), (2, 3));
}

#[test]
fn ris_clears_the_password_prompt() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]7700;password;1\x07\x1bc");
    assert!(!t.screen().password_prompt());
}

#[test]
fn leaving_the_alternate_screen_clears_the_password_prompt() {
    let mut t = term(10, 1);
    t.feed(b"\x1b[?1049h\x1b]7700;password;1\x07");
    assert!(t.screen().password_prompt());
    t.feed(b"\x1b[?1049l");
    assert!(!t.screen().password_prompt());
}

#[test]
fn osc_9_conemu_subcommands_are_not_notifications() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]9;4;1;50\x07\x1b]9;1;100\x1b\\\x1b]9;\x07");
    assert!(t.screen_mut().take_notifications().is_empty());
}

#[test]
fn osc_777_notification() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]777;notify;make;Done; all tests pass\x1b\\");
    t.feed(b"\x1b]777;notify;;No title\x07\x1b]777;notify;Only title\x07");
    assert_eq!(
        t.screen_mut().take_notifications(),
        [
            NotifyRequest::Show(Notification::new(
                Some("make".into()),
                "Done; all tests pass".into()
            )),
            NotifyRequest::Show(Notification::new(None, "No title".into())),
            NotifyRequest::Show(Notification::new(Some("Only title".into()), String::new())),
        ]
    );
}

#[test]
fn notifications_are_bounded() {
    let mut t = term(10, 1);
    let long = "é".repeat(5000);
    for _ in 0..10 {
        t.feed(format!("\x1b]9;{long}\x07").as_bytes());
    }
    let n = t.screen_mut().take_notifications();
    assert_eq!(n.len(), 4);
    let NotifyRequest::Show(first) = &n[0] else {
        panic!("not a notification: {:?}", n[0]);
    };
    assert_eq!(first.body.chars().count(), 1024);
}

/// Standard base64 with padding, for OSC 99 payloads.
fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The notifications a terminal was asked to show, failing on other
/// requests.
fn shown(t: &mut Terminal) -> Vec<Notification> {
    t.screen_mut()
        .take_notifications()
        .into_iter()
        .map(|r| match r {
            NotifyRequest::Show(n) => n,
            other => panic!("not a notification: {other:?}"),
        })
        .collect()
}

#[test]
fn osc_99_title_only() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]99;;Hello world\x1b\\");
    assert_eq!(
        shown(&mut t),
        [Notification::new(Some("Hello world".into()), String::new())]
    );
}

#[test]
fn osc_99_chunks_make_one_notification() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]99;i=1:d=0;Hello world\x1b\\");
    assert!(t.screen_mut().take_notifications().is_empty());
    t.feed(b"\x1b]99;i=1:p=body:d=0;This is\x1b\\\x1b]99;i=1:p=body; cool; really\x1b\\");
    assert_eq!(
        shown(&mut t),
        [Notification {
            id: Some("1".into()),
            ..Notification::new(Some("Hello world".into()), "This is cool; really".into())
        }]
    );
}

#[test]
fn osc_99_chunks_of_different_notifications_dont_mix() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]99;i=a:d=0;A\x1b\\\x1b]99;i=b:d=0;B\x1b\\");
    t.feed(b"\x1b]99;i=a:p=body;a\x1b\\\x1b]99;i=b:p=body;b\x1b\\");
    let titles: Vec<_> = shown(&mut t)
        .into_iter()
        .map(|n| (n.id.unwrap(), n.title.unwrap(), n.body))
        .collect();
    assert_eq!(
        titles,
        [
            ("a".into(), "A".into(), "a".into()),
            ("b".into(), "B".into(), "b".into())
        ]
    );
}

#[test]
fn osc_99_base64_chunks_are_decoded_one_by_one() {
    let mut t = term(10, 1);
    // Each chunk padded: decoding the joined text would garble the second.
    let (a, b) = (base64(b"hi"), base64("ünïcode".as_bytes()));
    t.feed(format!("\x1b]99;i=x:e=1:d=0;{a}\x1b\\\x1b]99;i=x:e=1;{b}\x1b\\").as_bytes());
    assert_eq!(shown(&mut t)[0].title.as_deref(), Some("hiünïcode"));
}

#[test]
fn osc_99_without_title_uses_the_body() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]99;p=body;Only a body\x1b\\\x1b]99;p=body;\x1b\\");
    assert_eq!(
        shown(&mut t),
        [Notification::new(Some("Only a body".into()), String::new())]
    );
}

#[test]
fn osc_99_metadata() {
    let mut t = term(10, 1);
    let (app, icon, sound, kind) = (
        base64(b"myapp"),
        base64(b"error"),
        base64(b"silent"),
        base64(b"im.received"),
    );
    t.feed(
        format!(
            "\x1b]99;i=n:d=0:a=report,-focus:c=1:u=2:w=5000:o=invisible:f={app}:n={icon}:\
             s={sound}:t={kind}:Z=unknown;Title\x1b\\"
        )
        .as_bytes(),
    );
    t.feed("\x1b]99;i=n:p=buttons;Yes\u{2028}No\u{2028}\x1b\\".as_bytes());
    let n = &shown(&mut t)[0];
    assert!(!n.focus && n.report && n.report_close && n.only_invisible);
    assert_eq!(n.urgency, Some(Urgency::Critical));
    assert_eq!(n.expire_ms, Some(5000));
    assert_eq!(n.app_name.as_deref(), Some("myapp"));
    assert_eq!(n.icon_name.as_deref(), Some("dialog-error"));
    assert_eq!(n.sound, Sound::Silent);
    assert_eq!(n.category.as_deref(), Some("im.received"));
    assert_eq!(n.buttons, ["Yes", "No"]);
}

#[test]
fn osc_99_report_keeps_focus_unless_turned_off() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]99;a=report;T\x1b\\\x1b]99;w=-1:u=7:o=sometimes;T\x1b\\");
    let n = shown(&mut t);
    assert!(n[0].focus && n[0].report);
    // Unknown values leave the defaults.
    assert_eq!(n[1].expire_ms, None);
    assert_eq!(n[1].urgency, None);
    assert!(!n[1].only_invisible);
}

#[test]
fn osc_99_identifiers_are_sanitized() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]99;i=a$b\\c!d+e.f_g-h;T\x1b\\");
    assert_eq!(shown(&mut t)[0].id.as_deref(), Some("abcd+e.f_g-h"));
}

#[test]
fn osc_99_close_and_alive() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]99;i=x:p=close;\x1b\\\x1b]99;p=close;\x1b\\");
    t.feed(b"\x1b]99;i=q:p=alive;\x1b\\\x1b]99;p=alive;\x1b\\");
    assert_eq!(
        t.screen_mut().take_notifications(),
        [
            NotifyRequest::Close("x".into()),
            NotifyRequest::Alive("q".into()),
            NotifyRequest::Alive("0".into()),
        ]
    );
}

#[test]
fn osc_99_query_reports_what_is_supported() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]99;i=q:p=?;\x1b\\");
    let reply = String::from_utf8(t.screen_mut().take_responses()).unwrap();
    assert!(reply.starts_with("\x1b]99;i=q:p=?;a=focus,report:c=1:o=unfocused,invisible:"));
    assert!(reply.contains(":p=title,body,?,close,alive,icon,buttons:"));
    assert!(reply.ends_with(":u=0,1,2:w=1\x1b\\"));
    t.feed(b"\x1b]99;p=?;\x07");
    let reply = String::from_utf8(t.screen_mut().take_responses()).unwrap();
    assert!(reply.starts_with("\x1b]99;i=0:p=?;") && reply.ends_with('\x07'));
    assert!(t.screen_mut().take_notifications().is_empty());
}

#[test]
fn osc_99_ignores_unknown_payload_types() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]99;p=sparkles;T\x1b\\\x1b]99;e=1;not base64!\x1b\\");
    assert!(t.screen_mut().take_notifications().is_empty());
}

#[test]
fn osc_99_icons_are_decoded_and_cached() {
    let mut t = term(10, 1);
    let png = super::icon::png(2, 1, [10, 20, 30, 255]);
    // An icon alone is only cached. It may come in chunks, each encoded on
    // its own.
    let (head, tail) = png.split_at(png.len() / 2 + 1);
    let (head, tail) = (base64(head), base64(tail));
    t.feed(format!("\x1b]99;i=i:g=logo:p=icon:e=1:d=0;{head}\x1b\\").as_bytes());
    t.feed(format!("\x1b]99;i=i:p=icon:e=1;{tail}\x1b\\").as_bytes());
    assert!(t.screen_mut().take_notifications().is_empty());
    t.feed(b"\x1b]99;g=logo;With the icon\x1b\\\x1b]99;g=other;Without\x1b\\");
    let n = shown(&mut t);
    let icon = n[0].icon.as_deref().unwrap().get().unwrap();
    assert_eq!((icon.width, icon.height), (2, 1));
    assert_eq!(icon.rgba, [10, 20, 30, 255, 10, 20, 30, 255]);
    assert!(n[1].icon.is_none());
    // A reset keeps the cache.
    t.feed(b"\x1bc\x1b]99;g=logo;Again\x1b\\");
    assert!(shown(&mut t)[0].icon.is_some());
}

#[test]
fn osc_99_bad_icons_are_dropped() {
    let mut t = term(10, 1);
    let junk = base64(b"not an image");
    t.feed(format!("\x1b]99;g=k:p=icon:e=1:d=0;{junk}\x1b\\\x1b]99;g=k;T\x1b\\").as_bytes());
    let n = shown(&mut t);
    assert_eq!(n.len(), 1);
    // Parsing doesn't decode it: that waits until it is shown.
    let icon = n[0].icon.as_deref().unwrap();
    assert_eq!(icon.size(), b"not an image".len());
    assert!(icon.get().is_none());
}

#[test]
fn osc_99_characters_split_across_chunks() {
    let mut t = term(10, 1);
    let text = "ünï".as_bytes();
    let (a, b) = (base64(&text[..1]), base64(&text[1..]));
    t.feed(format!("\x1b]99;i=s:e=1:d=0;{a}\x1b\\\x1b]99;i=s:e=1;{b}\x1b\\").as_bytes());
    assert_eq!(shown(&mut t)[0].title.as_deref(), Some("ünï"));
}

#[test]
fn osc_99_reset_drops_unfinished_chunks() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]99;i=r:d=0;Before\x1bc\x1b]99;i=r;After\x1b\\");
    assert_eq!(shown(&mut t)[0].title.as_deref(), Some("After"));
}

#[test]
fn long_titles_and_osc_strings_are_cut() {
    let mut t = term(10, 1);
    let long = "x".repeat(100_000);
    t.feed(format!("\x1b]0;{long}\x07").as_bytes());
    let title = t.screen_mut().take_title().unwrap();
    assert_eq!(title.len(), MAX_TITLE_CHARS);
    // A link that long is dropped rather than kept truncated.
    t.feed(format!("\x1b]8;;{long}\x1b\\a").as_bytes());
    assert_eq!(extra(&t, 0, 0).link, 0);
}

#[test]
fn combining_mark_floods_take_linear_time() {
    let mut t = term(10, 2);
    let mut input = b"a".to_vec();
    for _ in 0..200_000 {
        input.extend_from_slice("\u{301}".as_bytes());
    }
    let start = Instant::now();
    t.feed(&input);
    assert!(start.elapsed() < Duration::from_secs(5));
    let tail = t.screen().cluster(&cell(&t, 0, 0));
    assert_eq!(tail.chars().count(), MAX_CLUSTER_CHARS);
    assert_eq!(t.screen().cursor(), (0, 1));
}

#[test]
fn unused_clusters_are_dropped_when_the_table_fills() {
    // Without history, every cluster scrolls away and its id is freed.
    let mut t = Terminal::new(10, 2, 0);
    for i in 0..70_000u32 {
        let a = char::from_u32(0x300 + i % 0x70).unwrap();
        let b = char::from_u32(0x300 + (i / 0x70) % 0x70).unwrap();
        t.feed(format!("e{a}{b}\r\n").as_bytes());
    }
    t.feed("e\u{323}\u{302}".as_bytes());
    let c = cell(&t, 1, 0);
    assert_eq!(t.screen().cluster(&c), "\u{323}\u{302}");
}

#[test]
fn unused_hyperlinks_are_dropped_when_the_table_fills() {
    let mut t = Terminal::new(10, 2, 0);
    for i in 0..70_000 {
        t.feed(format!("\x1b]8;;https://x/{i}\x1b\\a\x1b]8;;\x1b\\\r\n").as_bytes());
    }
    t.feed(b"\x1b]8;;https://last\x1b\\b");
    let c = cell(&t, 1, 0);
    assert_eq!(
        t.screen().link(t.screen().extra(&c).link),
        Some("https://last")
    );
}

#[test]
fn a_cell_keeps_its_link_cluster_and_underline_color_together() {
    let mut t = term(10, 1);
    t.feed("\x1b]8;;https://x\x1b\\\x1b[4;58;5;1me\u{301}x".as_bytes());
    let e = extra(&t, 0, 0);
    assert_eq!(t.screen().link(e.link), Some("https://x"));
    assert_eq!(text_at(&t, 0, 0), "e\u{301}");
    assert_eq!(e.underline_color, Color::Indexed(1));
    // The next cell shares the link and color, but not the cluster.
    let next = extra(&t, 0, 1);
    assert_eq!(
        (next.link, next.underline_color),
        (e.link, e.underline_color)
    );
    assert_eq!(next.cluster, 0);
    // Ending the link keeps the underline color, and SGR 0 drops it.
    t.feed(b"\x1b]8;;\x1b\\y\x1b[0mz");
    assert_eq!(extra(&t, 0, 2).link, 0);
    assert_eq!(extra(&t, 0, 2).underline_color, Color::Indexed(1));
    assert_eq!(extra(&t, 0, 3), Extra::default());
    assert_eq!(cell(&t, 0, 3).extra, 0);
}

#[test]
fn a_new_link_replaces_one_only_the_cursor_had() {
    let mut t = term(10, 1);
    t.screen_mut().limit_tables(2);
    // `b` fills the link table, but no cell has it: `c` takes its place.
    t.feed(b"\x1b]8;;a\x1b\\x\x1b]8;;b\x1b\\\x1b]8;;c\x1b\\y");
    assert_eq!(t.screen().link(extra(&t, 0, 0).link), Some("a"));
    assert_eq!(t.screen().link(extra(&t, 0, 1).link), Some("c"));
}

#[test]
fn links_end_even_when_the_extra_table_is_full() {
    let mut t = term(10, 1);
    t.screen_mut().limit_tables(2);
    // Two extras in use fill the table; ending the link would need a
    // third, (no link, color 1). The color goes rather than the link stay.
    t.feed(b"\x1b]8;;L\x1b\\y\x1b[58;5;1mx\x1b]8;;\x1b\\z");
    assert_eq!(t.screen().link(extra(&t, 0, 1).link), Some("L"));
    assert_eq!(extra(&t, 0, 2), Extra::default());
}

#[test]
fn a_full_extra_table_is_not_collected_for_an_extra_it_has() {
    let mut t = term(10, 1);
    t.screen_mut().limit_tables(2);
    // `a` is overwritten, so its extra is unused, but the table is full.
    t.feed(b"\x1b]8;;a\x1b\\x\x1b]8;;\x1b\\\ry\x1b]8;;b\x1b\\z");
    let id = cell(&t, 0, 1).extra;
    // Starting `b` again needs no new extra, so nothing is collected and
    // ids stay as they are (a collection would renumber `z`'s).
    t.feed(b"\x1b]8;;b\x1b\\w");
    assert_eq!(cell(&t, 0, 1).extra, id);
    assert_eq!(cell(&t, 0, 2).extra, id);
    assert_eq!(t.screen().link(extra(&t, 0, 2).link), Some("b"));
}

#[test]
fn a_collection_that_frees_nothing_is_not_repeated_until_a_screen_scrolls() {
    let mut t = Terminal::new(10, 2, 0);
    t.screen_mut().limit_tables(2);
    // Both extras are in use: collecting for `c` frees nothing.
    t.feed(b"\x1b[58:5:1ma\x1b[58:5:2mb\x1b[58:5:3mc");
    assert_eq!(extra(&t, 0, 2).underline_color, Color::Default);
    // Overwriting `a` frees its extra, but the collection is on hold.
    t.feed(b"\x1b[59m\x1b[1;1Hx\x1b[1;4H\x1b[58:5:4md");
    assert_eq!(extra(&t, 0, 3).underline_color, Color::Default);
    // Once a screenful scrolled off, it runs again.
    t.feed(b"\r\n\r\n\r\n\x1b[58:5:5me");
    assert_eq!(extra(&t, 1, 0).underline_color, Color::Indexed(5));
}

#[test]
fn collections_resume_after_the_alternate_screen_scrolls() {
    // The alternate screen keeps no history, but its rows scroll off too.
    let mut t = Terminal::new(10, 2, 0);
    t.screen_mut().limit_tables(2);
    t.feed(b"\x1b[?1049h\x1b[58:5:1ma\x1b[58:5:2mb\x1b[58:5:3mc");
    assert_eq!(extra(&t, 0, 2).underline_color, Color::Default);
    t.feed(b"\r\n\r\n\r\n\x1b[58:5:5me");
    assert_eq!(extra(&t, 1, 0).underline_color, Color::Indexed(5));
}

#[test]
fn overlong_hyperlinks_are_ignored() {
    let mut t = term(10, 1);
    let long = "x".repeat(3000);
    let fits = "y".repeat(2048);
    t.feed(format!("\x1b]8;;{long}\x1b\\a\x1b]8;;{fits}\x1b\\b").as_bytes());
    assert_eq!(extra(&t, 0, 0).link, 0);
    assert_eq!(t.screen().link(extra(&t, 0, 1).link), Some(fits.as_str()));
}

#[test]
fn unused_extras_are_dropped_when_the_table_fills() {
    // Every line gets an underline color of its own, so each takes an
    // extra; without history they scroll away and their ids are freed.
    let mut t = Terminal::new(10, 2, 0);
    t.feed("\x1b]8;;https://kept\x1b\\".as_bytes());
    for i in 0..70_000u32 {
        let (r, g, b) = (i >> 16, (i >> 8) & 0xff, i & 0xff);
        t.feed(format!("\x1b[58:2::{r}:{g}:{b}me\u{301}\r\n").as_bytes());
    }
    // The cursor's link and color survive being renumbered.
    t.feed("a".as_bytes());
    let e = extra(&t, 1, 0);
    assert_eq!(t.screen().link(e.link), Some("https://kept"));
    assert_eq!(e.underline_color, Color::Rgb(Rgb::new(1, 17, 111)));
    assert_eq!(text_at(&t, 0, 0), "e\u{301}");
    assert_eq!(
        extra(&t, 0, 0).underline_color,
        Color::Rgb(Rgb::new(1, 17, 111))
    );
}

#[test]
fn erased_rows_are_not_joined_by_reflow() {
    let mut t = term(10, 4);
    t.feed(b"aaaaaaaaaaBBBB\x1b[1;1H\x1b[2Kx");
    assert!(!t.screen().grid().rows[0].wrapped);
    t.screen_mut().resize(20, 4);
    assert_eq!(lines(&t)[..2], ["x".to_string(), "BBBB".to_string()]);
}

#[test]
fn cursor_report_stays_sane_when_restored_above_the_region() {
    let mut t = term(10, 10);
    // Saved in origin mode, then the region moves below the saved row.
    t.feed(b"\x1b[?6h\x1b7\x1b[?6l\x1b[5;10r\x1b8\x1b[6n");
    assert_eq!(t.screen_mut().take_responses(), b"\x1b[1;1R");
    assert_eq!(t.screen().cursor().0, 4);
}

#[test]
fn inserting_at_a_wide_character_moves_it_whole() {
    let mut t = term(10, 1);
    t.feed("a中b\x1b[1;2H\x1b[2@".as_bytes());
    assert_eq!(cell(&t, 0, 3).c, '中');
    assert!(cell(&t, 0, 3).flags.contains(Flags::WIDE));
    assert!(cell(&t, 0, 4).flags.contains(Flags::WIDE_SPACER));
    assert_eq!(cell(&t, 0, 5).c, 'b');
}

#[test]
fn inserting_clears_a_pending_wrap() {
    let mut t = term(3, 2);
    t.feed(b"abc\x1b[@d");
    assert_eq!(lines(&t), ["abd", ""]);
    assert_eq!(t.screen().cursor().0, 0);
}

#[test]
fn a_saved_pending_wrap_does_not_survive_a_resize() {
    let mut t = term(3, 2);
    t.feed(b"abc\x1b7");
    t.screen_mut().resize(6, 2);
    t.feed(b"\x1b8x");
    assert_eq!(t.screen().cursor().0, 0);
}

#[test]
fn decaln_homes_the_cursor_and_resets_the_margins() {
    let mut t = term(4, 4);
    t.feed(b"\x1b[2;3r\x1b[3;3H\x1b#8");
    assert_eq!(t.screen().cursor(), (0, 0));
    assert_eq!(lines(&t)[3], "EEEE");
    t.feed(b"\x1b[4;1H\n");
    assert_eq!(t.screen().cursor(), (3, 0));
    assert_eq!(lines(&t)[0], "EEEE");
}

#[test]
fn reset_keeps_replies_that_are_due() {
    let mut t = term(4, 2);
    t.feed(b"\x1b[5n\x1bc");
    assert_eq!(t.screen_mut().take_responses(), b"\x1b[0n");
}

#[test]
fn sequences_with_too_many_parameters_are_ignored() {
    let mut t = term(10, 1);
    let many = "0;".repeat(40);
    t.feed(format!("\x1b[1m\x1b[{many}1;31mx").as_bytes());
    assert!(cell(&t, 0, 0).flags.contains(Flags::BOLD));
    assert_eq!(cell(&t, 0, 0).fg, Color::Default);
}

#[test]
fn can_and_sub_cancel_an_apc_string() {
    let mut t = term(10, 1);
    t.feed(b"\x1b_Gjunk\x18ok");
    assert_eq!(lines(&t), ["ok"]);
    let mut t = term(10, 1);
    t.feed(b"\x1b_Gjunk\x1aok");
    assert_eq!(lines(&t), ["ok"]);
}

#[test]
fn an_apc_string_ends_the_sequence_it_interrupts() {
    let mut t = term(10, 1);
    t.feed(b"\x1b[1\x1b_Gx\x1b\\mA");
    assert_eq!(lines(&t), ["mA"]);
    assert!(!cell(&t, 0, 0).flags.contains(Flags::BOLD));
}

#[test]
fn a_second_apc_string_cuts_the_first_short() {
    let mut t = term(10, 1);
    t.feed(b"\x1b_Gfirst\x1b_Gi=7,a=q,s=1,v=1,f=24;AAAA\x1b\\ok");
    assert_eq!(lines(&t), ["ok"]);
    assert_eq!(t.screen_mut().take_responses(), b"\x1b_Gi=7;OK\x1b\\");
}

fn clipboard_write(text: &str, clipboard: bool, primary: bool) -> Option<ClipboardWrite> {
    Some(ClipboardWrite {
        clipboard: clipboard.then(|| text.to_owned()),
        primary: primary.then(|| text.to_owned()),
    })
}

#[test]
fn osc_52_writes_to_each_selection_are_kept_apart() {
    let mut t = term(10, 1);
    // "one" to both, then "two" to the clipboard, then "three" to primary.
    t.feed(b"\x1b]52;pc;b25l\x07\x1b]52;c;dHdv\x07\x1b]52;p;dGhyZWU=\x07");
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        Some(ClipboardWrite {
            clipboard: Some("two".to_owned()),
            primary: Some("three".to_owned()),
        })
    );
}

#[test]
fn osc_52_writes_the_clipboard() {
    let mut t = term(10, 1);
    // "xin chào", ended by BEL.
    t.feed(b"a\x1b]52;c;eGluIGNow6Bv\x07b");
    assert_eq!(lines(&t), ["ab"]);
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        clipboard_write("xin chào", true, false)
    );
    assert_eq!(t.screen_mut().take_clipboard_write(), None);
    // Ended by ST, and split anywhere.
    let mut t = term(10, 1);
    for byte in b"a\x1b]52;c;aGk=\x1b\\b\x1b[1mc" {
        t.feed(&[*byte]);
    }
    assert_eq!(lines(&t), ["abc"]);
    assert!(cell(&t, 0, 2).flags.contains(Flags::BOLD));
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        clipboard_write("hi", true, false)
    );
}

#[test]
fn osc_52_targets_pick_the_selections() {
    let cases: [(&[u8], bool, bool); 5] = [
        (b"c", true, false),
        (b"p", false, true),
        (b"s", false, true),
        (b"pc", true, true),
        // Empty, or only targets Wayland lacks: the clipboard.
        (b"", true, false),
    ];
    for (targets, clipboard, primary) in cases {
        let mut t = term(10, 1);
        t.feed(&[b"\x1b]52;", targets, b";aGk=\x07"].concat());
        assert_eq!(
            t.screen_mut().take_clipboard_write(),
            clipboard_write("hi", clipboard, primary),
            "targets {:?}",
            String::from_utf8_lossy(targets)
        );
    }
    let mut t = term(10, 1);
    t.feed(b"\x1b]52;q0;aGk=\x07");
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        clipboard_write("hi", true, false)
    );
}

#[test]
fn osc_52_queries_are_not_answered() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]52;c;?\x07ok");
    assert_eq!(lines(&t), ["ok"]);
    assert_eq!(t.screen_mut().take_clipboard_write(), None);
    assert!(t.screen_mut().take_responses().is_empty());
}

#[test]
fn osc_52_without_a_payload_is_ignored() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]52;c\x07ok");
    assert_eq!(lines(&t), ["ok"]);
    assert_eq!(t.screen_mut().take_clipboard_write(), None);
}

#[test]
fn osc_52_skips_bytes_outside_base64() {
    // As in xterm: the rest is decoded, and nothing left clears.
    let mut t = term(10, 1);
    t.feed(b"\x1b]52;c;a!G*k\x07ok");
    assert_eq!(lines(&t), ["ok"]);
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        clipboard_write("hi", true, false)
    );
    t.feed(b"\x1b]52;c;!!!\x07");
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        clipboard_write("", true, false)
    );
}

#[test]
fn empty_osc_52_payloads_clear_the_selections() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]52;c;\x07");
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        clipboard_write("", true, false)
    );
    t.feed(b"\x1b]52;pc;\x07");
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        clipboard_write("", true, true)
    );
    t.feed(b"\x1b]52;p;\x07");
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        clipboard_write("", false, true)
    );
    // The last write in one read wins, a clear like any other.
    t.feed(b"\x1b]52;c;b25l\x07\x1b]52;c;\x07");
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        clipboard_write("", true, false)
    );
    t.feed(b"\x1b]52;c;\x07\x1b]52;c;b25l\x07");
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        clipboard_write("one", true, false)
    );
}

#[test]
fn osc_52_takes_more_than_other_osc_strings() {
    // Longer than the parser keeps of an OSC string.
    let text = "x".repeat(100_000);
    let encoded = "eHh4".repeat(100_000 / 3) + "eA==";
    let mut t = term(10, 1);
    t.feed(format!("\x1b]52;c;{encoded}\x07").as_bytes());
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        clipboard_write(&text, true, false)
    );
}

#[test]
fn an_overlong_osc_52_is_dropped() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]52;c;");
    let chunk = vec![b'A'; 1 << 20];
    for _ in 0..=MAX_CLIPBOARD_BYTES >> 20 {
        t.feed(&chunk);
    }
    t.feed(b"\x07ok");
    assert_eq!(lines(&t), ["ok"]);
    assert_eq!(t.screen_mut().take_clipboard_write(), None);
}

#[test]
fn other_osc_strings_still_reach_the_parser() {
    let mut t = term(10, 1);
    for byte in b"\x1b]5;x\x07\x1b]53;x\x07\x1b]2;title\x07ok" {
        t.feed(&[*byte]);
    }
    assert_eq!(lines(&t), ["ok"]);
    assert_eq!(t.screen_mut().take_title().as_deref(), Some("title"));
    assert_eq!(t.screen_mut().take_clipboard_write(), None);
}

#[test]
fn escapes_and_cancels_end_an_osc_52() {
    // An escape sequence ends it, as it does any OSC string.
    let mut t = term(10, 1);
    t.feed(b"\x1b]52;c;aGk=\x1b[1mx");
    assert_eq!(lines(&t), ["x"]);
    assert!(cell(&t, 0, 0).flags.contains(Flags::BOLD));
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        clipboard_write("hi", true, false)
    );
    // CAN and SUB cancel it.
    let mut t = term(10, 1);
    t.feed(b"\x1b]52;c;aGk=\x18ok");
    assert_eq!(lines(&t), ["ok"]);
    assert_eq!(t.screen_mut().take_clipboard_write(), None);
    // An APC string can follow at once.
    let mut t = term(10, 1);
    t.feed(b"\x1b]52;c;aGk=\x1b_Gi=7,a=q,s=1,v=1,f=24;AAAA\x1b\\ok");
    assert_eq!(lines(&t), ["ok"]);
    assert_eq!(t.screen_mut().take_responses(), b"\x1b_Gi=7;OK\x1b\\");
}

#[test]
fn a_reset_keeps_a_pending_clipboard_write() {
    let mut t = term(10, 1);
    t.feed(b"\x1b]52;c;aGk=\x07\x1bc");
    assert_eq!(
        t.screen_mut().take_clipboard_write(),
        clipboard_write("hi", true, false)
    );
}

/// The command and exit code of the command that finished, checking that
/// it took no time.
fn finished(t: &mut Terminal) -> Option<(Option<String>, Option<i32>)> {
    let done: FinishedCommand = t.screen_mut().take_finished_command()?;
    assert!(
        done.duration < Duration::from_secs(5),
        "{:?}",
        done.duration
    );
    Some((done.command, done.exit_code))
}

#[test]
fn a_finished_command_is_reported_with_its_exit_code() {
    let mut t = term(20, 4);
    // As fish 4 marks it, with the command line in the C mark.
    t.feed(b"\x1b]133;A;click_events=1\x07$ \x1b]133;B\x07echo hi\r\n");
    t.feed(b"\x1b]133;C;cmdline_url=echo%20h%C3%AC\x07hi\r\n\x1b]133;D;0\x07");
    assert_eq!(finished(&mut t), Some((Some("echo hì".into()), Some(0))));
    assert_eq!(finished(&mut t), None);
    t.feed(b"\x1b]133;C;cmdline_url=false\x07\x1b]133;D;1\x07");
    assert_eq!(finished(&mut t), Some((Some("false".into()), Some(1))));
}

#[test]
fn a_click_at_the_prompt_goes_to_a_shell_that_asked_for_clicks() {
    let mut t = term(20, 6);
    t.feed(b"out\r\n\x1b]133;A;click_events=1\x07$ \x1b]133;B\x07echo hi");
    let click = |t: &Terminal, row, col| t.screen().prompt_click(row, col);
    // An SGR press of the left button, counting from 1, from the top of the
    // screen.
    assert_eq!(click(&t, 1, 3), Some(b"\x1b[<0;4;2M".to_vec()));
    // Below the prompt (fish's completion pager), but not above it.
    assert_eq!(click(&t, 4, 0), Some(b"\x1b[<0;1;5M".to_vec()));
    assert_eq!(click(&t, 0, 0), None);
    // Not while a command runs, nor at a prompt that didn't ask.
    t.feed(b"\r\n\x1b]133;C\x07hi\r\n\x1b]133;D;0\x07");
    assert_eq!(click(&t, 3, 0), None);
    t.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    assert_eq!(click(&t, 4, 0), None);
}

#[test]
fn prompt_clicks_count_rows_from_the_prompt_in_relative_mode() {
    let mut t = term(20, 6);
    t.feed(b"out\r\n\x1b]133;A;click_events=2\x07$ \x1b]133;B\x07echo \\\r\n");
    // A secondary prompt keeps the mode, and rows count from it.
    t.feed(b"\x1b]133;A;k=s\x07> \x1b]133;B\x07hi");
    assert_eq!(
        t.screen().prompt_click(2, 2),
        Some(b"\x1b[<0;3;1M".to_vec())
    );
    assert_eq!(t.screen().prompt_click(1, 0), None);
}

#[test]
fn a_prompt_on_two_rows_starts_at_its_first_row() {
    let mut t = term(20, 6);
    // An empty command line, then a prompt with a line of its own above
    // the command line.
    let prompt = b"\x1b]133;A;click_events=2\x07~/src\r\n$ \x1b]133;B\x07";
    t.feed(prompt);
    t.feed(b"\r\n");
    t.feed(prompt);
    assert_eq!(
        t.screen().prompt_click(2, 0),
        Some(b"\x1b[<0;1;1M".to_vec())
    );
    assert_eq!(
        t.screen().prompt_click(3, 4),
        Some(b"\x1b[<0;5;2M".to_vec())
    );
    assert_eq!(t.screen().prompt_click(1, 0), None);
}

#[test]
fn prompt_clicks_need_the_cursor_on_the_normal_screen() {
    let mut t = term(20, 4);
    t.feed(b"\x1b]133;A;click_events=1\x07$ \x1b]133;B\x07");
    t.feed(b"\x1b[?25l");
    assert_eq!(t.screen().prompt_click(0, 2), None);
    t.feed(b"\x1b[?25h\x1b[?1049h");
    assert_eq!(t.screen().prompt_click(0, 2), None);
    t.feed(b"\x1b[?1049l");
    assert!(t.screen().prompt_click(0, 2).is_some());
    // A reset forgets that the shell asked.
    t.feed(b"\x1bc");
    assert_eq!(t.screen().prompt_click(0, 0), None);
}

#[test]
fn a_finished_command_is_read_from_the_screen_without_a_command_line() {
    let mut t = term(10, 4);
    // As the bash snippet marks it: B after the prompt, C in PS0.
    t.feed(b"$ \x1b]133;B\x07sleep 5\r\n\x1b]133;C\x07\x1b]133;D;130\x07");
    assert_eq!(finished(&mut t), Some((Some("sleep 5".into()), Some(130))));
    // A command line that wraps is one line.
    t.feed(b"$ \x1b]133;B\x07echo abcdefg\r\n\x1b]133;C\x07\x1b]133;D\x07");
    assert_eq!(finished(&mut t), Some((Some("echo abcdefg".into()), None)));
    // Without B, the command is unknown.
    let mut t = term(10, 4);
    t.feed(b"$ sleep 5\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
    assert_eq!(finished(&mut t), Some((None, Some(0))));
}

#[test]
fn the_longest_command_since_the_last_read_is_kept() {
    let mut t = term(10, 4);
    t.feed(b"\x1b]133;C;cmdline_url=long\x07");
    std::thread::sleep(Duration::from_millis(20));
    t.feed(b"\x1b]133;D;0\x07\x1b]133;C;cmdline_url=short\x07\x1b]133;D;0\x07");
    let done = t.screen_mut().take_finished_command().unwrap();
    assert_eq!(done.command.as_deref(), Some("long"));
    assert!(done.duration >= Duration::from_millis(20));
}

#[test]
fn a_reset_keeps_the_running_command() {
    let mut t = term(10, 4);
    t.feed(b"\x1b]133;C;cmdline_url=make\x07\x1bc\x1b]133;D;0\x07");
    assert_eq!(finished(&mut t), Some((Some("make".into()), Some(0))));
}

#[test]
fn the_command_line_ends_at_a_pending_wrap() {
    let mut t = term(10, 4);
    // The cursor waits past the last column.
    t.feed(b"$ \x1b]133;B\x07sleep 10\x1b]133;C\x07\x1b]133;D;0\x07");
    assert_eq!(finished(&mut t), Some((Some("sleep 10".into()), Some(0))));
}

#[test]
fn the_command_line_is_not_read_from_the_alternate_screen() {
    let mut t = term(10, 4);
    t.feed(b"$ \x1b]133;B\x07vim\x1b[?1049hfoo\x1b]133;C\x07\x1b]133;D;0\x07");
    assert_eq!(finished(&mut t), Some((None, Some(0))));
}

#[test]
fn control_characters_in_a_command_line_become_spaces() {
    let mut t = term(10, 4);
    t.feed(b"\x1b]133;C;cmdline_url=a%0Ab%1B[1m\x07\x1b]133;D;0\x07");
    assert_eq!(finished(&mut t), Some((Some("a b [1m".into()), Some(0))));
}

#[test]
fn only_a_command_that_started_finishes() {
    let mut t = term(10, 4);
    // An empty command line: the prompt comes back without C.
    t.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07\r\n\x1b]133;D;0\x07");
    assert_eq!(finished(&mut t), None);
    // Each C finishes once.
    t.feed(b"\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;D;0\x07");
    assert!(finished(&mut t).is_some());
    assert_eq!(finished(&mut t), None);
}

#[test]
fn a_wide_character_at_a_wrap_leaves_no_text_behind() {
    let mut t = term(5, 2);
    t.feed("abcd中e".as_bytes());
    assert!(cell(&t, 0, 4).flags.contains(Flags::WRAP_GAP));
    assert_eq!(lines(&t), ["abcd", "中e"]);
    // Reflow keeps treating it as a gap, in both directions.
    t.screen_mut().resize(10, 2);
    assert_eq!(lines(&t)[0], "abcd中e");
    t.screen_mut().resize(5, 2);
    assert!(cell(&t, 0, 4).flags.contains(Flags::WRAP_GAP));
    // A real space before the wide character is text, and stays.
    let mut t = term(5, 2);
    t.feed("abc 中".as_bytes());
    t.screen_mut().resize(10, 2);
    assert_eq!(lines(&t)[0], "abc 中");
}

#[test]
fn growing_brings_rows_back_from_the_history() {
    let mut t = term(4, 4);
    t.feed(b"1\r\n2\r\n3\r\n4");
    t.screen_mut().resize(4, 2);
    assert_eq!(lines(&t), ["3", "4"]);
    assert_eq!(t.screen().cursor().0, 1);
    t.screen_mut().resize(4, 4);
    assert_eq!(lines(&t), ["1", "2", "3", "4"]);
    assert_eq!(t.screen().cursor().0, 3);
    assert!(t.screen().grid().history.is_empty());
    assert_eq!(t.screen().grid().scrolled, 0);
    // Without history, blank rows go below.
    t.screen_mut().resize(4, 5);
    assert_eq!(lines(&t), ["1", "2", "3", "4", ""]);
}

#[test]
fn the_prompt_end_follows_rows_moved_by_line_edits() {
    let mut t = term(10, 4);
    t.feed(b"\x1b[2;1H$ \x1b]133;B\x07");
    assert_eq!(t.screen().prompt_end, Some((1, 2)));
    t.feed(b"\x1b[1;1H\x1b[L");
    assert_eq!(t.screen().prompt_end, Some((2, 2)));
    t.feed(b"\x1b[1;1H\x1b[M");
    assert_eq!(t.screen().prompt_end, Some((1, 2)));
    t.feed(b"\x1b[T");
    assert_eq!(t.screen().prompt_end, Some((2, 2)));
    t.feed(b"\x1b[5T");
    assert_eq!(t.screen().prompt_end, None);
}

/// A small deterministic generator, so that a failure can be repeated.
struct Random(u64);

impl Random {
    fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 as usize
    }
}

fn assert_grid_shape(t: &Terminal, seed: u64) {
    let screen = t.screen();
    let (cols, rows) = (screen.cols(), screen.rows());
    let grid = screen.grid();
    assert_eq!(grid.rows.len(), rows, "seed {seed}");
    for row in &grid.rows {
        assert_eq!(row.cells().len(), cols, "seed {seed}");
        assert_eq!(row.view().width(), cols, "seed {seed}");
    }
    for row in grid.history.iter() {
        assert!(row.cells().len() <= row.width(), "seed {seed}");
    }
    let (row, col) = screen.cursor();
    assert!(row < rows && col < cols, "seed {seed}");
}

#[test]
fn random_sequences_keep_the_grid_consistent() {
    const FRAGMENTS: &[&str] = &[
        "a",
        "中",
        "e\u{301}",
        "👍🏽",
        "\u{200d}",
        "\u{fe0f}",
        "\r\n",
        "\n",
        "\t",
        "\x08",
        "\x18",
        "\x1b",
        "\x1b[",
        "\x1b]",
        "\x1bP",
        "\x1b_G",
        "\x1b\\",
        "\x07",
        ";",
        "?",
        "1",
        "0",
        "65535",
        "\x1b[5;20r",
        "\x1b[r",
        "\x1b[?6h",
        "\x1b[?6l",
        "\x1b7",
        "\x1b8",
        "\x1b[3;3H",
        "\x1b[2J",
        "\x1b[K",
        "\x1b[2@",
        "\x1b[3P",
        "\x1b[2L",
        "\x1b[2M",
        "\x1b[2S",
        "\x1b[2T",
        "\x1b[9b",
        "\x1b[?1049h",
        "\x1b[?1049l",
        "\x1b[4h",
        "\x1b[4l",
        "\x1b[?7l",
        "\x1b[?7h",
        "\x1bc",
        "\x1b#8",
        "\x1b[6n",
        "\x1b[c",
        "\x1b]0;title\x07",
        "\x1b]8;;http://x\x1b\\",
        "\x1b]133;A\x07",
        "\x1b]133;B\x07",
        "\x1b]4;1;?\x07",
        "\x1b]9;hi\x07",
        "\x1bP$qm\x1b\\",
        "\x1b_Ga=T,f=24,s=1,v=1;AAAA\x1b\\",
        "\x1b_Ga=p,i=1\x1b\\",
        "\x1b_Ga=d\x1b\\",
        "\x1b(0",
        "\x1b(B",
        "q",
        "\x1b[38:5:1m",
        "\x1b[0m",
        "\x1b[4:3m",
        "\x1b[>1u",
        "\x1b[<u",
    ];
    for seed in 1..=60u64 {
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut t = Terminal::new(1 + random.next() % 30, 1 + random.next() % 12, 20);
        for step in 0..1500 {
            let fragment = FRAGMENTS[random.next() % FRAGMENTS.len()];
            t.feed(fragment.as_bytes());
            if step % 100 == 0 {
                let (cols, rows) = (1 + random.next() % 30, 1 + random.next() % 12);
                t.screen_mut().resize(cols, rows);
            }
            assert_grid_shape(&t, seed);
        }
    }
}

/// Output for `feed_throughput`: `lines` lines made by `line`, each ended
/// with CR LF as the pty sends them.
fn workload(lines: usize, line: impl Fn(usize) -> String) -> Vec<u8> {
    let mut out = Vec::new();
    for i in 0..lines {
        out.extend_from_slice(line(i).as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// Parsing throughput, for comparing changes to the hot path. Run with
/// `cargo test --release feed_throughput -- --ignored --nocapture`; set
/// `FEED_WORKLOAD` to run only one workload (to profile it).
#[test]
#[ignore = "a benchmark"]
fn feed_throughput() {
    const WORDS: [&str; 8] = ["let", "mut", "screen", "=", "self.grid()", "{", "}", "rows"];
    let ascii = workload(400_000, |i| {
        let n = 4 + i % 9;
        (0..n)
            .map(|w| WORDS[(i + w) % 8])
            .collect::<Vec<_>>()
            .join(" ")
    });
    let colored = workload(400_000, |i| {
        format!(
            "\x1b[35msrc/terminal/mod.rs\x1b[0m:\x1b[32m{i}\x1b[0m:    \x1b[1;31mlet\x1b[0m screen = self.grid();"
        )
    });
    let unicode = workload(300_000, |i| {
        let text = [
            "Tiếng Việt có dấu, ",
            "chữ Hán 漢字 ",
            "emoji 👍🏽 ",
            "kết thúc dòng",
        ];
        (0..4).map(|w| text[(i + w) % 4]).collect()
    });
    let only = std::env::var("FEED_WORKLOAD").ok();
    for (name, data) in [
        ("ascii", &ascii),
        ("colored", &colored),
        ("unicode", &unicode),
    ] {
        if only.as_ref().is_some_and(|only| only != name) {
            continue;
        }
        let mut best = f64::MAX;
        for _ in 0..3 {
            let mut t = Terminal::new(200, 50, 10_000);
            let start = Instant::now();
            for chunk in data.chunks(4096) {
                t.feed(chunk);
            }
            best = best.min(start.elapsed().as_secs_f64());
        }
        let mb = data.len() as f64 / 1e6;
        eprintln!(
            "{name:>8}: {mb:5.1} MB in {best:.3}s, {:6.0} MB/s",
            mb / best
        );
    }
}

#[test]
fn insert_mode_in_right_half_of_wide_char_leaves_no_orphan_spacer() {
    let mut t = term(10, 2);
    t.feed("中\x1b[1;2H\x1b[4hab".as_bytes());
    assert_eq!(lines(&t), [" ab", ""]);
}

#[test]
fn ich_in_right_half_of_wide_char_leaves_no_orphan_spacer() {
    let mut t = term(10, 2);
    t.feed("中\x1b[1;2H\x1b[@\x1b[1;2Hab".as_bytes());
    assert_eq!(lines(&t), [" ab", ""]);
}

#[test]
fn resizing_rows_keeps_custom_tab_stops() {
    let mut t = term(20, 3);
    t.feed(b"\x1b[3g\x1b[1;5H\x1bH");
    t.screen_mut().resize(20, 5);
    t.feed(b"\x1b[1;1H\t");
    assert_eq!(t.screen().cursor(), (0, 4));
}

#[test]
fn widening_adds_default_tab_stops_after_the_old_columns() {
    let mut t = term(10, 2);
    t.feed(b"\x1b[3g\x1b[1;5H\x1bH");
    t.screen_mut().resize(30, 2);
    t.feed(b"\x1b[1;1H\t");
    assert_eq!(t.screen().cursor(), (0, 4));
    t.feed(b"\t");
    assert_eq!(t.screen().cursor(), (0, 16));
}

#[test]
fn osc_9_and_777_notifications_drop_control_characters() {
    let mut t = term(10, 1);
    t.feed("\x1b]9;a\u{85}b\u{9b}c\x07".as_bytes());
    t.feed("\x1b]777;notify;ti\u{90}tle;bo\u{9d}dy\x07".as_bytes());
    assert_eq!(
        t.screen_mut().take_notifications(),
        [
            NotifyRequest::Show(Notification::new(None, "a b c".into())),
            NotifyRequest::Show(Notification::new(Some("ti tle".into()), "bo dy".into())),
        ]
    );
}

#[test]
fn prompt_end_marked_on_the_alternate_screen_does_not_outlive_it() {
    let mut t = term(20, 3);
    t.feed(b"\x1b[?1049h\x1b[1;6H\x1b]133;B\x07\x1b[?1049l");
    assert_eq!(t.screen().input_start(), 0);
}

#[test]
fn full_reset_keeps_counting_synchronized_updates() {
    let mut t = term(10, 2);
    t.feed(b"\x1b[?2026h");
    let before = t.screen().synchronized_updates();
    t.feed(b"\x1bc");
    assert_eq!(t.screen().synchronized_updates(), before);
    t.feed(b"\x1b[?2026h");
    assert_eq!(t.screen().synchronized_updates(), before + 1);
}

#[test]
fn every_entry_to_the_alternate_screen_starts_without_keyboard_flags() {
    for enter in ["\x1b[?47h", "\x1b[?1047h", "\x1b[?1049h"] {
        let mut t = term(10, 2);
        t.feed(enter.as_bytes());
        t.feed(b"\x1b[>15u");
        assert_eq!(t.screen().keyboard_flags(), 15);
        t.feed(enter.replace('h', "l").as_bytes());
        t.feed(enter.as_bytes());
        assert_eq!(t.screen().keyboard_flags(), 0, "{enter:?}");
    }
}

#[test]
fn soft_reset_restores_modes_but_keeps_the_screen() {
    let mut t = term(10, 4);
    t.feed(b"abc\x1b[4h\x1b[?6h\x1b[?7l\x1b[?25l\x1b[2;3r\x1b[1m\x1b(0\x1b[!p");
    t.feed(b"\x1b[4$p\x1b[?6$p\x1b[?7$p\x1b[?25$p");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b[4;2$y\x1b[?6;2$y\x1b[?7;1$y\x1b[?25;1$y"
    );
    assert_eq!(lines(&t)[0], "abc");
    // Margins, attributes and charset are back to their defaults.
    t.feed(b"\x1b[4;1Hq\r\n");
    assert_eq!(lines(&t)[2], "q");
    assert_eq!(cell(&t, 2, 0).c, 'q');
    assert!(!cell(&t, 2, 0).flags.contains(Flags::BOLD));
}

#[test]
fn soft_reset_forgets_the_saved_cursor() {
    let mut t = term(10, 4);
    t.feed(b"\x1b[3;4H\x1b7\x1b[!p\x1b8");
    assert_eq!(t.screen().cursor(), (0, 0));
}

#[test]
fn title_stack_pushes_and_pops_the_window_title() {
    let mut t = term(10, 2);
    t.feed(b"\x1b]2;shell\x07\x1b[22;2t\x1b]2;vim\x07");
    assert_eq!(t.screen_mut().take_title().as_deref(), Some("vim"));
    t.feed(b"\x1b[23;2t");
    assert_eq!(t.screen_mut().take_title().as_deref(), Some("shell"));
    // Nothing left to pop.
    t.feed(b"\x1b[23;2t");
    assert_eq!(t.screen_mut().take_title(), None);
}

#[test]
fn title_stack_takes_both_title_forms_and_ignores_the_icon_title() {
    let mut t = term(10, 2);
    t.feed(b"\x1b]2;a\x07\x1b[22t\x1b[22;1t\x1b]2;b\x07\x1b[23;1t");
    assert_eq!(t.screen_mut().take_title().as_deref(), Some("b"));
    t.feed(b"\x1b[23t");
    assert_eq!(t.screen_mut().take_title().as_deref(), Some("a"));
}

#[test]
fn title_stack_is_capped() {
    let mut t = term(10, 2);
    for i in 0..12 {
        t.feed(format!("\x1b]2;t{i}\x07\x1b[22;2t").as_bytes());
    }
    t.feed(b"\x1b]2;now\x07");
    for _ in 0..12 {
        t.feed(b"\x1b[23;2t");
    }
    // The pushes past the tenth were dropped, so the oldest, t0, is still there.
    assert_eq!(t.screen_mut().take_title().as_deref(), Some("t0"));
}

#[test]
fn hts_sets_and_tbc_clears_tab_stops() {
    let mut t = term(20, 2);
    t.feed(b"\x1b[1;4H\x1bH\r\t");
    assert_eq!(t.screen().cursor(), (0, 3));
    // TBC 0 clears the stop at the cursor; the default one at 8 is next.
    t.feed(b"\x1b[0g\r\t");
    assert_eq!(t.screen().cursor(), (0, 8));
    // TBC 3 clears all of them: a tab goes to the last column.
    t.feed(b"\x1b[3g\r\t");
    assert_eq!(t.screen().cursor(), (0, 19));
}

#[test]
fn cht_and_cbt_move_by_tab_stops() {
    let mut t = term(30, 1);
    t.feed(b"\x1b[2I");
    assert_eq!(t.screen().cursor(), (0, 16));
    t.feed(b"\x1b[Z");
    assert_eq!(t.screen().cursor(), (0, 8));
    t.feed(b"\x1b[1;11H\x1b[2Z");
    assert_eq!(t.screen().cursor(), (0, 0));
    // Past the last stop: the last column.
    t.feed(b"\x1b[9I");
    assert_eq!(t.screen().cursor(), (0, 29));
}

#[test]
fn lnm_makes_a_line_feed_return_the_carriage() {
    let mut t = term(10, 3);
    t.feed(b"ab\ncd");
    assert_eq!(lines(&t), ["ab", "  cd", ""]);
    t.feed(b"\x1b[2J\x1b[H\x1b[20h\x1b[20$p");
    assert_eq!(t.screen_mut().take_responses(), b"\x1b[20;1$y");
    t.feed(b"ab\ncd");
    assert_eq!(lines(&t), ["ab", "cd", ""]);
}

#[test]
fn mode_1047_clears_the_alternate_screen_on_the_way_out() {
    let mut t = term(10, 2);
    t.feed(b"main\x1b[?1047h");
    t.feed(b"alt");
    assert_eq!(lines(&t), ["    alt", ""]);
    t.feed(b"\x1b[?1047l");
    assert_eq!(lines(&t), ["main", ""]);
    t.feed(b"\x1b[?1047h");
    assert_eq!(lines(&t), ["", ""]);
}

#[test]
fn mode_1048_saves_and_restores_the_cursor() {
    let mut t = term(10, 3);
    t.feed(b"\x1b[2;3H\x1b[?1048h\x1b[1;1H");
    t.feed(b"\x1b[?1048l");
    assert_eq!(t.screen().cursor(), (1, 2));
}

#[test]
fn a_width_change_on_the_alternate_screen_reflows_the_saved_primary_cursor() {
    let mut t = term(8, 3);
    t.feed(b"abcdef\x1b[?1049h");
    t.screen_mut().resize(4, 3);
    t.feed(b"\x1b[?1049l");
    assert_eq!(lines(&t), ["abcd", "ef", ""]);
    assert_eq!(t.screen().cursor(), (1, 2));
}

#[test]
fn the_keyboard_flag_stack_drops_its_oldest_entry_when_full() {
    let mut t = term(10, 2);
    t.feed(b"\x1b[=7u");
    for flags in 1..=17 {
        t.feed(format!("\x1b[>{flags}u").as_bytes());
    }
    assert_eq!(t.screen().keyboard_flags(), 17);
    // 16 entries come back, newest first; the first push (of 7) was dropped.
    for flags in (1..=16).rev() {
        t.feed(b"\x1b[<u");
        assert_eq!(t.screen().keyboard_flags(), flags);
    }
    t.feed(b"\x1b[<u");
    assert_eq!(t.screen().keyboard_flags(), 0);
}

#[test]
fn pixel_scrolling_carries_whole_rows_and_keeps_the_rest() {
    // 20 px rows, 5 rows of history.
    assert_eq!(scrolled_by_pixels(0, 0, 45, 20, 5), (2, 5));
    assert_eq!(scrolled_by_pixels(2, 5, -10, 20, 5), (1, 15));
    assert_eq!(scrolled_by_pixels(1, 15, 10, 20, 5), (2, 5));
}

#[test]
fn collecting_strings_keeps_the_links_of_lines_a_region_holds() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4");
    // A link nothing refers to any more comes first, so that ids shift.
    t.feed(b"\x1b[6;1H\x1b]8;;junk\x1b\\J\x1b]8;;\x1b\\\x1b[6;1Hz");
    t.feed(b"\x1b[2;1H\x1b]8;;keep\x1b\\K\x1b]8;;\x1b\\");
    // The line with the link scrolls out of the region and is kept.
    osc2254(&mut t, "a=s:i=1:d=20");
    t.screen_mut().collect_strings();
    osc2254(&mut t, "a=s:i=1:d=-20");
    assert_eq!(text_at(&t, 1, 0), "K");
    assert_eq!(t.screen().link(extra(&t, 1, 0).link), Some("keep"));
}

#[test]
fn pixel_scrolling_stops_at_the_bottom_and_the_top() {
    assert_eq!(scrolled_by_pixels(0, 7, -30, 20, 5), (0, 0));
    assert_eq!(scrolled_by_pixels(4, 10, 500, 20, 5), (5, 0));
    assert_eq!(scrolled_by_pixels(0, 0, 10, 20, 0), (0, 0));
}

#[test]
fn row_scrolling_drops_the_pixel_offset() {
    let mut t = term(4, 2);
    t.feed(b"1\r\n2\r\n3\r\n4\r\n");
    t.screen_mut().scroll_pixels(25, 10);
    assert_eq!(
        (t.screen().display_offset(), t.screen().scroll_px()),
        (2, 5)
    );
    t.screen_mut().scroll_display(1);
    assert_eq!(
        (t.screen().display_offset(), t.screen().scroll_px()),
        (3, 0)
    );
    t.screen_mut().scroll_pixels(-5, 10);
    t.screen_mut().reset_display();
    assert_eq!(
        (t.screen().display_offset(), t.screen().scroll_px()),
        (0, 0)
    );
}

#[test]
fn a_view_scrolled_by_pixels_only_is_scrolled_until_reset() {
    let mut t = term(4, 2);
    t.feed(b"1\r\n2\r\n3\r\n");
    assert!(!t.screen().is_scrolled());
    t.screen_mut().scroll_pixels(5, 10);
    assert_eq!(t.screen().display_offset(), 0);
    assert!(t.screen().is_scrolled());
    t.screen_mut().reset_display();
    assert!(!t.screen().is_scrolled());
}

#[test]
fn output_keeps_a_view_scrolled_by_pixels_only_still() {
    let mut t = term(4, 2);
    t.feed(b"1\r\n2\r\n3\r\n");
    t.screen_mut().scroll_pixels(5, 10);
    assert_eq!(
        (t.screen().display_offset(), t.screen().scroll_px()),
        (0, 5)
    );
    t.feed(b"4\r\n");
    // The view moved up with the line that arrived, by a whole row.
    assert_eq!(
        (t.screen().display_offset(), t.screen().scroll_px()),
        (1, 5)
    );
}

#[test]
fn output_in_margins_keeps_the_pixel_offset() {
    let mut t = term(4, 4);
    t.feed(b"1\r\n2\r\n3\r\n4\r\n5\r\n");
    t.screen_mut().scroll_pixels(15, 10);
    let view = (t.screen().display_offset(), t.screen().scroll_px());
    assert_eq!(view, (1, 5));
    t.feed(b"\x1b[2;3r\x1b[3;1H\n");
    assert_eq!((t.screen().display_offset(), t.screen().scroll_px()), view);
}

// ---- Smooth scroll regions (OSC 2254) ----------------------------------

/// A terminal with cells of 10 by 20 pixels whose rows hold the letters
/// `A`, `B`, ... one each.
fn lettered(cols: usize, rows: usize) -> Terminal {
    let mut t = Terminal::new(cols, rows, 100);
    for row in 0..rows {
        let letter = (b'A' + row as u8) as char;
        t.feed(format!("\x1b[{};1H{letter}", row + 1).as_bytes());
    }
    t.feed(b"\x1b[1;1H");
    t
}

fn osc2254(t: &mut Terminal, keys: &str) {
    t.feed(format!("\x1b]2254;{keys}\x1b\\").as_bytes());
}

/// What the terminal replies to a query for region `id`.
fn region_state(t: &mut Terminal, id: u32) -> String {
    t.screen_mut().take_responses();
    osc2254(t, &format!("a=q:i={id}"));
    let reply = String::from_utf8(t.screen_mut().take_responses()).unwrap();
    reply
        .strip_prefix("\x1b]2254;a=q:")
        .and_then(|r| r.strip_suffix("\x1b\\"))
        .unwrap()
        .to_string()
}

fn reply_to(t: &mut Terminal, keys: &str) -> String {
    t.screen_mut().take_responses();
    osc2254(t, keys);
    String::from_utf8(t.screen_mut().take_responses()).unwrap()
}

#[test]
fn malformed_region_commands_are_ignored_entirely() {
    let mut t = lettered(6, 6);
    for keys in [
        "",
        "i=1:y=2:h=4",
        "a=d",
        "a=d:i=0",
        "a=d:i=-1",
        "a=d:i=1:z=1",
        "a=d:i=1:n=4",
        "a=d:i=1:x=0",
        "a=d:i=1:y=0",
        "a=d:i=1:w=-1",
        "a=d:i=1:o=x",
        "a=d:i=1:k=0",
        "a=d:i=1:p=2",
        "a=d:i=1:P=2147483648",
        "a=d:i=1:e=1",
        "a=d:i=1::y=2",
        "a=d:i=1:y",
        "a=x:i=1",
        "a=dd:i=1",
        "a=d:i=1.5",
        "a=s:i=1",
        "a=d:i=1:y=2;h=3",
    ] {
        osc2254(&mut t, keys);
        assert!(t.screen().scroll_regions().is_empty(), "{keys:?}");
    }
    osc2254(&mut t, "a=d:i=1:y=2:h=4");
    assert_eq!(t.screen().scroll_regions().len(), 1);
    // A scroll with an unknown key does nothing, nor does an unknown id.
    osc2254(&mut t, "a=s:i=1:d=7:z=1");
    osc2254(&mut t, "a=s:i=2:d=7");
    assert_eq!(region_state(&mut t, 1), "i=1:P=0:r=0:b=0:f=0");
    assert!(t.screen_mut().take_responses().is_empty());
}

#[test]
fn commands_are_silent_except_queries() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4");
    osc2254(&mut t, "a=s:i=1:d=7");
    osc2254(&mut t, "a=r:i=1");
    osc2254(&mut t, "a=d:i=1:y=9");
    assert!(t.screen_mut().take_responses().is_empty());
}

#[test]
fn defining_a_region_checks_it_fits_and_does_not_overlap() {
    let mut t = lettered(6, 6);
    // Off the screen.
    for keys in [
        "a=d:i=1:y=5:h=4",
        "a=d:i=1:x=5:w=3",
        "a=d:i=1:y=7",
        "a=d:i=1:x=7",
    ] {
        osc2254(&mut t, keys);
        assert!(t.screen().scroll_regions().is_empty(), "{keys}");
    }
    // The position must be a multiple of the cell.
    osc2254(&mut t, "a=d:i=1:y=1:h=2:P=5");
    assert!(t.screen().scroll_regions().is_empty());
    osc2254(&mut t, "a=d:i=1:y=1:h=2:P=40");
    assert_eq!(region_state(&mut t, 1), "i=1:P=40:r=0:b=0:f=0");
    // Zero width and height reach the edge.
    osc2254(&mut t, "a=d:i=2:x=4:y=3");
    let rect = t.screen().scroll_regions()[1].rect();
    assert_eq!((rect.col, rect.row, rect.cols, rect.rows), (3, 2, 3, 4));
    // Overlapping another region.
    osc2254(&mut t, "a=d:i=3:x=5:y=1:h=3");
    assert_eq!(t.screen().scroll_regions().len(), 2);
    // At most four.
    osc2254(&mut t, "a=d:i=3:x=1:y=3:w=2:h=1");
    osc2254(&mut t, "a=d:i=4:x=1:y=4:w=2:h=1");
    osc2254(&mut t, "a=d:i=5:x=1:y=5:w=2:h=1");
    assert_eq!(t.screen().scroll_regions().len(), 4);
}

#[test]
fn redefining_a_region_replaces_it_and_an_invalid_one_keeps_it() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4:k=2");
    osc2254(&mut t, "a=s:i=1:d=7");
    assert_eq!(region_state(&mut t, 1), "i=1:P=7:r=13:b=1:f=0");
    assert_eq!(lines(&t), ["A", "C", "D", "E", "", "F"]);
    // Invalid: the old region stays as it was.
    osc2254(&mut t, "a=d:i=1:y=2:h=9");
    assert_eq!(region_state(&mut t, 1), "i=1:P=7:r=13:b=1:f=0");
    // Valid, overlapping the old rectangle: offset and kept rows are reset.
    osc2254(&mut t, "a=d:i=1:y=3:h=3:P=60");
    assert_eq!(region_state(&mut t, 1), "i=1:P=60:r=0:b=0:f=0");
    assert_eq!(t.screen().scroll_regions().len(), 1);
}

#[test]
fn scrolling_by_a_pixel_moves_a_row_and_back_again() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4");
    osc2254(&mut t, "a=s:i=1:d=1");
    assert_eq!(region_state(&mut t, 1), "i=1:P=1:r=19:b=1:f=0");
    assert_eq!(lines(&t), ["A", "C", "D", "E", "", "F"]);
    osc2254(&mut t, "a=s:i=1:d=-1");
    assert_eq!(region_state(&mut t, 1), "i=1:P=0:r=0:b=0:f=1");
    assert_eq!(lines(&t), ["A", "B", "C", "D", "E", "F"]);
    // Scrolling the other way: a blank row, then the offset goes negative.
    osc2254(&mut t, "a=s:i=1:d=-1");
    assert_eq!(region_state(&mut t, 1), "i=1:P=-1:r=-19:b=0:f=1");
    assert_eq!(lines(&t), ["A", "", "B", "C", "D", "F"]);
}

#[test]
fn scrolling_by_many_rows_moves_them_all() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4:k=2");
    osc2254(&mut t, "a=s:i=1:d=45");
    assert_eq!(region_state(&mut t, 1), "i=1:P=45:r=15:b=2:f=0");
    assert_eq!(lines(&t), ["A", "E", "", "", "", "F"]);
    // More than the region: everything moves in blank.
    osc2254(&mut t, "a=s:i=1:d=1000");
    assert_eq!(lines(&t), ["A", "", "", "", "", "F"]);
    assert_eq!(region_state(&mut t, 1), "i=1:P=1045:r=15:b=0:f=0");
    osc2254(&mut t, "a=s:i=1:d=-1000");
    assert_eq!(lines(&t), ["A", "", "", "", "", "F"]);
    assert_eq!(region_state(&mut t, 1), "i=1:P=45:r=-5:b=0:f=0");
}

#[test]
fn absolute_scrolling_rounds_by_direction_and_restores_the_offset() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4:k=3");
    osc2254(&mut t, "a=s:i=1:P=45");
    assert_eq!(region_state(&mut t, 1), "i=1:P=45:r=15:b=3:f=0");
    assert_eq!(lines(&t), ["A", "E", "", "", "", "F"]);
    // Backwards: down to the row below, offset negative.
    osc2254(&mut t, "a=s:i=1:P=30");
    assert_eq!(region_state(&mut t, 1), "i=1:P=30:r=-10:b=1:f=2");
    assert_eq!(lines(&t), ["A", "C", "D", "E", "", "F"]);
    // The same position leaves the cells alone.
    osc2254(&mut t, "a=s:i=1:P=30");
    assert_eq!(region_state(&mut t, 1), "i=1:P=30:r=-10:b=1:f=2");

    // The terminal reset the offset: an absolute scroll to the position
    // restores it.
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4");
    osc2254(&mut t, "a=s:i=1:d=7");
    t.feed(b"\x1b[2J");
    assert_eq!(region_state(&mut t, 1), "i=1:P=7:r=0:b=0:f=0");
    osc2254(&mut t, "a=s:i=1:P=7");
    assert_eq!(region_state(&mut t, 1), "i=1:P=7:r=13:b=0:f=0");
}

#[test]
fn kept_rows_come_back_up_to_the_capacity() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4:k=2");
    osc2254(&mut t, "a=s:i=1:d=60");
    // B, C and D left; only the two nearest are kept.
    assert_eq!(lines(&t), ["A", "E", "", "", "", "F"]);
    assert_eq!(region_state(&mut t, 1), "i=1:P=60:r=0:b=2:f=0");
    let region = &t.screen().scroll_regions()[0];
    assert_eq!(region.offset(), 0);
    osc2254(&mut t, "a=s:i=1:d=-60");
    // C and D are back, B was discarded and comes back blank.
    assert_eq!(lines(&t), ["A", "", "C", "D", "E", "F"]);
}

#[test]
fn rows_moving_in_are_blank_and_the_edge_row_is_the_kept_one() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4");
    osc2254(&mut t, "a=s:i=1:d=1");
    let screen = t.screen();
    let region = &screen.scroll_regions()[0];
    assert_eq!(region.offset(), 19);
    let edge = screen.scroll_region_edge(region).unwrap();
    assert_eq!(edge[0].c, 'B');
    assert_eq!(edge.len(), 6);
    // Drawing into the new row doesn't change the offset.
    t.feed(b"\x1b[5;1HX");
    assert_eq!(lines(&t), ["A", "C", "D", "E", "X", "F"]);
    assert_eq!(region_state(&mut t, 1), "i=1:P=1:r=19:b=1:f=0");
    // Scrolling the other way by three rows: the nearest of the rows that
    // moved out below is the edge.
    osc2254(&mut t, "a=s:i=1:d=-40");
    let screen = t.screen();
    let region = &screen.scroll_regions()[0];
    assert!(region.offset() < 0);
    assert_eq!(screen.scroll_region_edge(region).unwrap()[0].c, 'D');
}

#[test]
fn a_full_width_region_at_the_top_uses_the_scrollback() {
    let mut t = Terminal::new(6, 4, 100);
    t.feed(b"o1\r\no2\r\no3\r\no4\r\no5\r\no6");
    assert_eq!(lines(&t), ["o3", "o4", "o5", "o6"]);
    osc2254(&mut t, "a=d:i=1:k=2");
    osc2254(&mut t, "a=s:i=1:d=40");
    assert_eq!(lines(&t), ["o5", "o6", "", ""]);
    let history = |t: &Terminal| -> Vec<String> {
        t.screen().grid().history.iter().map(|r| r.text()).collect()
    };
    assert_eq!(history(&t), ["o1", "o2", "o3", "o4"]);
    assert_eq!(region_state(&mut t, 1), "i=1:P=40:r=0:b=2:f=0");
    // Back: o4 and o3 are taken, not o2 and o1, which were there before.
    osc2254(&mut t, "a=s:i=1:d=-60");
    assert_eq!(lines(&t), ["", "o3", "o4", "o5"]);
    assert_eq!(history(&t), ["o1", "o2"]);
    assert_eq!(region_state(&mut t, 1), "i=1:P=-20:r=0:b=0:f=2");
}

#[test]
fn a_scrolled_back_view_keeps_its_lines_when_a_region_pulls_rows_from_the_history() {
    let mut t = Terminal::new(6, 4, 100);
    t.feed(b"o1\r\no2\r\no3\r\no4\r\no5\r\no6\r\no7\r\no8\r\no9\r\no10");
    osc2254(&mut t, "a=d:i=1:h=3:k=2");
    osc2254(&mut t, "a=s:i=1:d=40");
    t.screen_mut().scroll_display(3);
    let top = |t: &Terminal| t.screen().visible_row(0).text();
    assert_eq!(top(&t), "o6");
    osc2254(&mut t, "a=s:i=1:d=-20");
    assert_eq!(top(&t), "o6");
    assert_eq!(t.screen().display_offset(), 2);
}

#[test]
fn a_pixel_scroll_hidden_at_the_top_of_the_history_does_not_come_back() {
    // The history is full: output pushes the view to its top.
    let mut t = Terminal::new(6, 4, 2);
    t.feed(b"o1\r\no2\r\no3\r\no4\r\no5\r\no6");
    t.screen_mut().scroll_pixels(30, 20);
    assert_eq!(
        (t.screen().display_offset(), t.screen().scroll_px()),
        (1, 10)
    );
    t.feed(b"\r\nx");
    assert_eq!(t.screen().display_offset(), 2);
    assert_eq!(t.screen().scroll_px, 0);

    // The same when a region pulls a row back that ends the view's range.
    let mut t = Terminal::new(6, 4, 100);
    t.feed(b"o1\r\no2\r\no3\r\no4\r\no5\r\no6");
    osc2254(&mut t, "a=d:i=1:h=3:k=2");
    osc2254(&mut t, "a=s:i=1:d=20");
    // At the top of three rows of history, with 10 pixels stored.
    t.screen_mut().scroll_display(3);
    t.screen_mut().scroll_px = 10;
    osc2254(&mut t, "a=s:i=1:d=-20");
    assert_eq!(t.screen().display_offset(), 2);
    assert_eq!(t.screen().scroll_px, 0);
}

#[test]
fn a_cell_size_change_drops_the_pixel_scroll() {
    let mut t = Terminal::new(6, 4, 100);
    t.feed(b"o1\r\no2\r\no3\r\no4\r\no5\r\no6");
    t.screen_mut().set_cell_size(10, 20);
    t.screen_mut().scroll_pixels(30, 20);
    assert_eq!(t.screen().scroll_px(), 10);
    t.screen_mut().set_cell_size(10, 40);
    assert_eq!(t.screen().scroll_px(), 0);
}

#[test]
fn private_regions_keep_their_rows_out_of_the_scrollback() {
    let mut t = lettered(6, 4);
    osc2254(&mut t, "a=d:i=1:p=1:k=2");
    osc2254(&mut t, "a=s:i=1:d=20");
    assert!(t.screen().grid().history.is_empty());
    assert_eq!(lines(&t), ["B", "C", "D", ""]);
    osc2254(&mut t, "a=s:i=1:d=-20");
    assert_eq!(lines(&t), ["A", "B", "C", "D"]);
    // Not full width, or not at the top: not for the scrollback either.
    let mut t = lettered(6, 4);
    osc2254(&mut t, "a=d:i=1:x=2");
    osc2254(&mut t, "a=s:i=1:d=20");
    assert!(t.screen().grid().history.is_empty());
}

#[test]
fn scrolling_the_screen_into_the_scrollback_scrolls_a_region_at_the_top() {
    let mut t = lettered(6, 4);
    osc2254(&mut t, "a=d:i=1:k=2");
    t.feed(b"\x1b[4;1H\n");
    assert_eq!(lines(&t), ["B", "C", "D", ""]);
    assert_eq!(region_state(&mut t, 1), "i=1:P=20:r=0:b=1:f=0");
    // The row comes back from the scrollback with the others.
    osc2254(&mut t, "a=s:i=1:d=-20");
    assert_eq!(lines(&t), ["A", "B", "C", "D"]);
    assert!(t.screen().grid().history.is_empty());
}

#[test]
fn clearing_the_scrollback_forgets_the_rows_a_region_could_take_back() {
    let mut t = lettered(6, 4);
    osc2254(&mut t, "a=d:i=1:k=2");
    osc2254(&mut t, "a=s:i=1:d=20");
    assert_eq!(region_state(&mut t, 1), "i=1:P=20:r=0:b=1:f=0");
    t.feed(b"\x1b[3J");
    assert_eq!(region_state(&mut t, 1), "i=1:P=20:r=0:b=0:f=0");
}

#[test]
fn clearing_the_scrollback_keeps_what_regions_not_using_it_kept() {
    // Private: the rows stay out of the scrollback, so nothing depends on it.
    let mut t = lettered(6, 4);
    osc2254(&mut t, "a=d:i=1:p=1:k=2");
    osc2254(&mut t, "a=s:i=1:d=25");
    assert_eq!(region_state(&mut t, 1), "i=1:P=25:r=15:b=2:f=0");
    t.feed(b"\x1b[3J");
    assert_eq!(region_state(&mut t, 1), "i=1:P=25:r=15:b=2:f=0");
}

/// A terminal with a region over rows 2 to 5 that was scrolled by a row.
fn scrolled_region() -> Terminal {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4");
    osc2254(&mut t, "a=s:i=1:d=7");
    assert_eq!(region_state(&mut t, 1), "i=1:P=7:r=13:b=1:f=0");
    t
}

#[test]
fn rows_moving_under_a_region_discard_what_it_kept() {
    for (what, bytes) in [
        ("line feed at the bottom", &b"\x1b[6;1H\n"[..]),
        ("SU", b"\x1b[S"),
        ("SD", b"\x1b[T"),
        ("reverse index at the top", b"\x1b[1;1H\x1bM"),
        ("IL", b"\x1b[3;1H\x1b[L"),
        ("DL", b"\x1b[3;1H\x1b[M"),
        ("ED 2", b"\x1b[2J"),
        ("ED 22", b"\x1b[22J"),
        ("DECALN", b"\x1b#8"),
    ] {
        let mut t = scrolled_region();
        t.feed(bytes);
        // The position stays, the offset and the kept rows are gone.
        assert_eq!(region_state(&mut t, 1), "i=1:P=7:r=0:b=0:f=0", "{what}");
    }
}

#[test]
fn unrelated_changes_keep_what_a_region_kept() {
    for (what, bytes) in [
        ("IL below it", &b"\x1b[6;1H\x1b[L"[..]),
        ("ICH", b"\x1b[3;1H\x1b[@"),
        ("DCH", b"\x1b[3;1H\x1b[P"),
        ("IRM", b"\x1b[3;1H\x1b[4hx\x1b[4l"),
        ("ED 0", b"\x1b[6;1H\x1b[J"),
        ("ED 3", b"\x1b[3J"),
        ("EL", b"\x1b[3;1H\x1b[2K"),
    ] {
        let mut t = scrolled_region();
        t.feed(bytes);
        assert_eq!(region_state(&mut t, 1), "i=1:P=7:r=13:b=1:f=0", "{what}");
    }
}

#[test]
fn inserting_and_deleting_characters_discards_horizontal_regions() {
    for (what, bytes) in [
        ("ICH", &b"\x1b[2;1H\x1b[@"[..]),
        ("DCH", b"\x1b[2;1H\x1b[P"),
        ("IRM", b"\x1b[2;1H\x1b[4hx"),
    ] {
        let mut t = Terminal::new(10, 3, 100);
        t.feed(b"abcdefghij\r\n0123456789");
        osc2254(&mut t, "a=d:i=1:o=h:x=3:w=4:y=1:h=2:k=2");
        osc2254(&mut t, "a=s:i=1:d=3");
        assert_eq!(region_state(&mut t, 1), "i=1:P=3:r=7:b=1:f=0");
        t.feed(bytes);
        assert_eq!(region_state(&mut t, 1), "i=1:P=3:r=0:b=0:f=0", "{what}");
    }
}

#[test]
fn horizontal_regions_scroll_columns() {
    let mut t = Terminal::new(10, 3, 100);
    t.feed(b"abcdefghij\r\n0123456789");
    osc2254(&mut t, "a=d:i=1:o=h:x=3:w=4:y=1:h=2:k=2");
    osc2254(&mut t, "a=s:i=1:d=3");
    // Columns 3 to 6 moved left, a blank one came in at the right edge.
    assert_eq!(lines(&t), ["abdef ghij", "01345 6789", ""]);
    assert_eq!(region_state(&mut t, 1), "i=1:P=3:r=7:b=1:f=0");
    let screen = t.screen();
    let edge = screen
        .scroll_region_edge(&screen.scroll_regions()[0])
        .unwrap();
    assert_eq!(edge.iter().map(|c| c.c).collect::<String>(), "c2");
    // The kept column comes back.
    osc2254(&mut t, "a=s:i=1:d=-3");
    assert_eq!(lines(&t), ["abcdefghij", "0123456789", ""]);
    assert_eq!(region_state(&mut t, 1), "i=1:P=0:r=0:b=0:f=1");
    // The cell width is the unit.
    osc2254(&mut t, "a=s:i=1:d=10");
    assert_eq!(region_state(&mut t, 1), "i=1:P=10:r=0:b=1:f=0");
}

#[test]
fn wide_characters_crossing_the_rectangle_are_removed_when_it_scrolls() {
    let mut t = Terminal::new(8, 3, 100);
    // Cells 3 and 4: the rectangle ends after column 4 (index 3).
    t.feed("\x1b[2;4H\u{65e5}\x1b[3;1Hxy".as_bytes());
    osc2254(&mut t, "a=d:i=1:x=1:w=4:y=1:h=3");
    assert!(lines(&t)[1].contains('\u{65e5}'));
    osc2254(&mut t, "a=s:i=1:d=1");
    assert!(lines(&t).iter().all(|l| !l.contains('\u{65e5}')));
    let spacer = cell(&t, 1, 4);
    assert!(!spacer.flags.contains(Flags::WIDE_SPACER));
    // One entirely inside stays.
    let mut t = Terminal::new(8, 3, 100);
    t.feed("\x1b[2;2H\u{65e5}".as_bytes());
    osc2254(&mut t, "a=d:i=1:x=1:w=4:y=1:h=3");
    osc2254(&mut t, "a=s:i=1:d=1");
    assert!(lines(&t)[0].contains('\u{65e5}'));
}

#[test]
fn removing_regions() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=2");
    osc2254(&mut t, "a=d:i=2:y=4:h=2");
    osc2254(&mut t, "a=s:i=1:d=7");
    osc2254(&mut t, "a=r:i=1");
    assert_eq!(region_state(&mut t, 1), "i=1");
    assert_eq!(region_state(&mut t, 2), "i=2:P=0:r=0:b=0:f=0");
    osc2254(&mut t, "a=r:i=7");
    assert_eq!(t.screen().scroll_regions().len(), 1);
    osc2254(&mut t, "a=r");
    assert!(t.screen().scroll_regions().is_empty());
    // The id can be used again, with nothing kept.
    osc2254(&mut t, "a=d:i=1:y=2:h=2");
    assert_eq!(region_state(&mut t, 1), "i=1:P=0:r=0:b=0:f=0");
}

#[test]
fn resets_and_screen_switches_remove_regions() {
    let define = |t: &mut Terminal| {
        osc2254(t, "a=d:i=1:y=2:h=2");
        assert_eq!(t.screen().scroll_regions().len(), 1);
    };
    let mut t = lettered(6, 6);
    define(&mut t);
    t.feed(b"\x1bc");
    assert!(t.screen().scroll_regions().is_empty());
    define(&mut t);
    t.feed(b"\x1b[!p");
    assert!(t.screen().scroll_regions().is_empty());
    define(&mut t);
    t.feed(b"\x1b[?1049h");
    assert!(t.screen().scroll_regions().is_empty());
    define(&mut t);
    t.feed(b"\x1b[?1049l");
    assert!(t.screen().scroll_regions().is_empty());
    define(&mut t);
    t.feed(b"\x1b[?47h");
    assert!(t.screen().scroll_regions().is_empty());
    t.feed(b"\x1b[?47l");
    define(&mut t);
    // Removing them explicitly, as the application can.
    define(&mut t);
    t.screen_mut().remove_scroll_regions();
    assert!(t.screen().scroll_regions().is_empty());
}

#[test]
fn a_resize_keeps_the_regions_that_fit_without_what_they_kept() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=2:x=2:w=3");
    osc2254(&mut t, "a=d:i=2:y=4:h=3");
    osc2254(&mut t, "a=s:i=1:d=7");
    assert_eq!(region_state(&mut t, 1), "i=1:P=7:r=13:b=1:f=0");
    // Region 2 reaches past the last row, region 1 fits.
    t.screen_mut().resize(6, 5);
    assert_eq!(region_state(&mut t, 2), "i=2");
    assert_eq!(region_state(&mut t, 1), "i=1:P=7:r=0:b=0:f=0");
    // Narrower than the region's columns.
    t.screen_mut().resize(3, 5);
    assert!(t.screen().scroll_regions().is_empty());
    // The same size is no change.
    osc2254(&mut t, "a=d:i=1:y=2:h=2");
    osc2254(&mut t, "a=s:i=1:d=7");
    t.screen_mut().resize(3, 5);
    assert_eq!(region_state(&mut t, 1), "i=1:P=7:r=13:b=1:f=0");
    // Growing keeps it too.
    t.screen_mut().resize(8, 9);
    assert_eq!(region_state(&mut t, 1), "i=1:P=7:r=0:b=0:f=0");
}

#[test]
fn a_resize_keeps_a_scrollback_region_only_as_wide_as_the_screen() {
    let mut t = Terminal::new(6, 4, 100);
    t.feed(b"o1\r\no2\r\no3\r\no4\r\no5\r\no6");
    osc2254(&mut t, "a=d:i=1:h=3:k=2");
    osc2254(&mut t, "a=s:i=1:d=40");
    assert_eq!(region_state(&mut t, 1), "i=1:P=40:r=0:b=2:f=0");
    // Taller: the rows it took from the history are not its own any more.
    t.screen_mut().resize(6, 5);
    assert_eq!(region_state(&mut t, 1), "i=1:P=40:r=0:b=0:f=0");
    assert_eq!(t.screen().scroll_regions().len(), 1);
    t.screen_mut().resize(8, 5);
    assert!(t.screen().scroll_regions().is_empty());
}

#[test]
fn a_resize_cuts_the_images_of_a_region_that_stays() {
    let mut t = Terminal::new(6, 6, 100);
    osc2254(&mut t, "a=d:i=1:y=3:h=2");
    t.feed(b"\x1b[2;1H");
    t.feed(TALL);
    assert_eq!(placement_rows(&t), [(1, 3, [0, 0, 1, 3], 1)]);
    t.screen_mut().resize(6, 7);
    let placements = t.screen().graphics().placements();
    assert_eq!(placements.len(), 1);
    assert_eq!(placements[0].region, 0);
    assert_eq!(placements[0].rows, 2);
}

#[test]
fn a_cell_size_change_scales_the_offset_and_the_position_of_the_regions() {
    let mut t = lettered(6, 6);
    t.screen_mut().set_cell_size(10, 20);
    osc2254(&mut t, "a=d:i=1:y=2:h=4");
    osc2254(&mut t, "a=d:i=2:o=h:x=1:w=3:y=1:h=1");
    osc2254(&mut t, "a=s:i=1:d=7");
    osc2254(&mut t, "a=s:i=2:d=3");
    assert_eq!(region_state(&mut t, 1), "i=1:P=7:r=13:b=1:f=0");
    assert_eq!(region_state(&mut t, 2), "i=2:P=3:r=7:b=1:f=0");
    // Taller cells: the offset scales and the line stays.
    t.screen_mut().set_cell_size(10, 40);
    assert_eq!(region_state(&mut t, 1), "i=1:P=14:r=26:b=1:f=0");
    assert_eq!(region_state(&mut t, 2), "i=2:P=3:r=7:b=1:f=0");
    assert_eq!(t.screen().scroll_regions()[0].offset(), 26);
    // Wider cells scale the horizontal region.
    t.screen_mut().set_cell_size(20, 40);
    assert_eq!(region_state(&mut t, 2), "i=2:P=6:r=14:b=1:f=0");
    // Back: the offset stays below a cell, and scrolling goes on from it.
    t.screen_mut().set_cell_size(10, 20);
    assert_eq!(region_state(&mut t, 1), "i=1:P=7:r=13:b=1:f=0");
    osc2254(&mut t, "a=s:i=1:d=7");
    assert_eq!(region_state(&mut t, 1), "i=1:P=14:r=6:b=1:f=0");
}

#[test]
fn replies_to_a_plain_query_come_before_the_device_attributes() {
    let mut t = term(10, 3);
    t.feed(b"\x1b]2254;a=q\x1b\\\x1b[c");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b]2254;a=q:n=4\x1b\\\x1b[?62;4;22c"
    );
    // The reply ends as the query did.
    t.feed(b"\x1b]2254;a=q\x07");
    assert_eq!(t.screen_mut().take_responses(), b"\x1b]2254;a=q:n=4\x07");
    // i=0 is a plain query.
    assert_eq!(reply_to(&mut t, "a=q:i=0"), "\x1b]2254;a=q:n=4\x1b\\");
}

#[test]
fn feature_queries_echo_what_is_supported_with_non_default_values() {
    let mut t = term(10, 3);
    let mut features = |keys: &str| reply_to(&mut t, keys);
    assert_eq!(
        features("a=q:e=d:o=h:k=3"),
        "\x1b]2254;a=q:e=d:o=h:k=3\x1b\\"
    );
    assert_eq!(features("a=q:e=s:P=0"), "\x1b]2254;a=q:e=s:P=0\x1b\\");
    // Defaults, the id and what the action doesn't take are left out.
    assert_eq!(
        features("a=q:e=d:i=3:x=1:y=4:o=v:d=5"),
        "\x1b]2254;a=q:e=d:y=4\x1b\\"
    );
    // Not supported: invalid values, unknown keys, unknown actions.
    assert_eq!(
        features("a=q:e=d:o=x:z=1:w=2"),
        "\x1b]2254;a=q:e=d:w=2\x1b\\"
    );
    assert_eq!(
        features("a=q:e=s:d=5:P=7"),
        "\x1b]2254;a=q:e=s:d=5:P=7\x1b\\"
    );
    assert_eq!(features("a=q:e=z:o=h"), "\x1b]2254;a=q\x1b\\");
    assert_eq!(features("a=q:e=r"), "\x1b]2254;a=q:e=r\x1b\\");
    assert_eq!(features("a=q:e=q"), "\x1b]2254;a=q:e=q\x1b\\");
}

#[test]
fn region_queries_report_the_state_or_just_the_id() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4:k=3:P=20");
    osc2254(&mut t, "a=s:i=1:d=13");
    t.screen_mut().take_responses();
    t.feed(b"\x1b]2254;a=q:i=1\x07");
    assert_eq!(
        t.screen_mut().take_responses(),
        b"\x1b]2254;a=q:i=1:P=33:r=7:b=1:f=0\x07"
    );
    assert_eq!(reply_to(&mut t, "a=q:i=9"), "\x1b]2254;a=q:i=9\x1b\\");
}

#[test]
fn images_in_a_region_move_with_it_and_go_when_past_what_is_kept() {
    let mut t = Terminal::new(6, 6, 100);
    t.feed(b"\x1b[3;1H\x1b_Ga=T,f=24,s=1,v=1,c=2,r=1;AAAA\x1b\\\x1b[1;1H");
    assert_eq!(t.screen().graphics().placements().len(), 1);
    let line = t.screen().graphics().placements()[0].line;
    osc2254(&mut t, "a=d:i=1:y=2:h=3");
    // Defining doesn't move anything.
    assert_eq!(t.screen().graphics().placements()[0].line, line);
    osc2254(&mut t, "a=s:i=1:d=20");
    let p = t.screen().graphics().placements()[0];
    assert_eq!((p.line, p.region), (line - 1, 1));
    osc2254(&mut t, "a=s:i=1:d=20");
    assert_eq!(t.screen().graphics().placements()[0].line, line - 2);
    osc2254(&mut t, "a=s:i=1:d=20");
    assert!(t.screen().graphics().placements().is_empty());
}

#[test]
fn images_in_other_columns_stay_and_removing_cuts_the_rest() {
    let mut t = Terminal::new(6, 6, 100);
    t.feed(b"\x1b[3;1H\x1b_Ga=T,f=24,s=1,v=1,c=4,r=1;AAAA\x1b\\\x1b[1;1H");
    // Wider than the region: not moved.
    osc2254(&mut t, "a=d:i=1:x=1:w=2:y=2:h=3");
    let line = t.screen().graphics().placements()[0].line;
    osc2254(&mut t, "a=s:i=1:d=20");
    let p = t.screen().graphics().placements()[0];
    assert_eq!((p.line, p.region), (line, 0));
    // An image inside the columns that goes out of the rows is cut when
    // the region is removed.
    let mut t = Terminal::new(6, 6, 100);
    t.feed(b"\x1b[5;1H\x1b_Ga=T,f=24,s=1,v=1,c=1,r=3;AAAA\x1b\\\x1b[1;1H");
    osc2254(&mut t, "a=d:i=1:y=2:h=3");
    osc2254(&mut t, "a=s:i=1:d=20");
    assert_eq!(t.screen().graphics().placements()[0].region, 1);
    osc2254(&mut t, "a=r:i=1");
    let p = t.screen().graphics().placements()[0];
    assert_eq!((p.line, p.rows, p.region), (3, 2, 0));
}

#[test]
fn images_taller_than_a_region_move_as_far_as_it_scrolls() {
    let mut t = Terminal::new(6, 6, 100);
    t.feed(b"\x1b[2;1H\x1b_Ga=T,f=24,s=1,v=1,c=1,r=40,C=1;AAAA\x1b\\\x1b[1;1H");
    osc2254(&mut t, "a=d:i=1:y=2:h=3:k=1");
    let line = t.screen().graphics().placements()[0].line;
    // Ten rows, more than the region and its kept rows hold.
    osc2254(&mut t, "a=s:i=1:d=200");
    let p = t.screen().graphics().placements()[0];
    assert_eq!((p.line, p.region), (line - 10, 1));
}

/// The moves of cells regions made since the last call.
fn region_moves(t: &mut Terminal) -> Vec<RegionMove> {
    let mut moves = Vec::new();
    t.screen_mut().take_region_moves(&mut moves);
    moves
}

fn region_move(
    (scrolled, scrolled_after): (u64, u64),
    lines: RangeInclusive<isize>,
    cols: RangeInclusive<usize>,
    (down, right): (isize, isize),
) -> RegionMove {
    RegionMove {
        scrolled,
        scrolled_after,
        lines,
        cols,
        down,
        right,
    }
}

#[test]
fn moving_cells_is_logged_for_what_follows_the_text() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4");
    assert!(region_moves(&mut t).is_empty());
    osc2254(&mut t, "a=s:i=1:d=60");
    assert_eq!(
        region_moves(&mut t),
        [region_move((0, 0), 1..=4, 0..=5, (-3, 0))]
    );
    // Taking them leaves none.
    assert!(region_moves(&mut t).is_empty());
    osc2254(&mut t, "a=s:i=1:d=-20");
    assert_eq!(
        region_moves(&mut t),
        [region_move((0, 0), 1..=4, 0..=5, (1, 0))]
    );
    // A little more takes the next row, and a little more still only
    // changes the offset.
    osc2254(&mut t, "a=s:i=1:d=3");
    assert_eq!(region_moves(&mut t).len(), 1);
    osc2254(&mut t, "a=s:i=1:d=3");
    assert!(region_moves(&mut t).is_empty());
}

#[test]
fn a_horizontal_region_logs_the_columns_it_moves() {
    let mut t = lettered(8, 4);
    osc2254(&mut t, "a=d:i=1:o=h:x=2:w=4:y=1:h=2");
    osc2254(&mut t, "a=s:i=1:d=20");
    assert_eq!(
        region_moves(&mut t),
        [region_move((0, 0), 0..=1, 1..=4, (0, -2))]
    );
}

#[test]
fn a_scrollback_region_logs_the_rows_it_takes_from_and_gives_to_the_history() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:h=3:k=1");
    osc2254(&mut t, "a=s:i=1:d=40");
    // The rows of the region and the history go up; those below stay.
    assert_eq!(
        region_moves(&mut t),
        [region_move((0, 2), isize::MIN..=2, 0..=5, (-2, 0))]
    );
    // One pulled row comes back, the others are blank.
    osc2254(&mut t, "a=s:i=1:d=-60");
    assert_eq!(
        region_moves(&mut t),
        [
            region_move((2, 0), isize::MIN..=2, 0..=5, (2, 0)),
            region_move((0, 0), 0..=2, 0..=5, (1, 0)),
        ]
    );
}

#[test]
fn the_steps_of_following_text_alternate_between_scrolls_and_moves() {
    let a = region_move((2, 4), isize::MIN..=2, 0..=5, (-2, 0));
    let b = region_move((6, 6), 1..=3, 0..=5, (1, 0));
    let moves = [a.clone(), b.clone()];
    let steps: Vec<_> = FollowSteps::new(&moves, 0, 9).collect();
    assert_eq!(
        steps,
        [
            Follow::Scroll(2),
            Follow::Move(&a),
            Follow::Scroll(2),
            Follow::Move(&b),
            Follow::Scroll(3),
        ]
    );
    let steps: Vec<_> = FollowSteps::new(&[], 5, 3).collect();
    assert_eq!(steps, [Follow::Scroll(-2)]);
    assert_eq!(FollowSteps::new(&[], 5, 5).count(), 0);
}

#[test]
fn a_reset_a_resize_and_a_switch_of_screens_forget_the_moves() {
    for what in ["\x1bc", "\x1b[?1049h"] {
        let mut t = lettered(6, 6);
        osc2254(&mut t, "a=d:i=1:y=2:h=4");
        osc2254(&mut t, "a=s:i=1:d=60");
        t.feed(what.as_bytes());
        assert!(region_moves(&mut t).is_empty(), "{what:?}");
    }
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4");
    osc2254(&mut t, "a=s:i=1:d=60");
    t.screen_mut().resize(6, 8);
    assert!(region_moves(&mut t).is_empty());
}

#[test]
fn the_cell_under_the_pointer_is_the_one_drawn_there() {
    use super::scroll_region::drawn_cell;
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:x=2:w=3:y=2:h=4");
    osc2254(&mut t, "a=s:i=1:d=5");
    let regions = t.screen().scroll_regions();
    assert_eq!(regions[0].offset(), 15);
    let size = (10.0, 20.0);
    // The cells drawn 15 pixels down: row 2's cell is at y 55 to 75.
    assert_eq!(drawn_cell(regions, (2, 3), (25.0, 70.0), size, 0), (2, 2));
    assert_eq!(drawn_cell(regions, (2, 2), (25.0, 55.0), size, 0), (2, 2));
    // In the edge line at the top of the rectangle: its first row.
    assert_eq!(drawn_cell(regions, (2, 1), (25.0, 30.0), size, 0), (2, 1));
    // At the bottom of the rectangle, the cell drawn there is the one above.
    assert_eq!(drawn_cell(regions, (2, 4), (25.0, 79.0), size, 0), (2, 3));
    // Outside the rectangle: where the pointer is.
    assert_eq!(drawn_cell(regions, (0, 3), (5.0, 70.0), size, 0), (0, 3));
    assert_eq!(drawn_cell(regions, (2, 0), (25.0, 10.0), size, 0), (2, 0));
    assert_eq!(drawn_cell(&[], (2, 3), (25.0, 70.0), size, 0), (2, 3));
}

#[test]
fn the_cell_under_the_pointer_of_a_horizontal_region() {
    use super::scroll_region::drawn_cell;
    let mut t = Terminal::new(10, 3, 100);
    osc2254(&mut t, "a=d:i=1:o=h:x=3:w=4:y=1:h=2");
    osc2254(&mut t, "a=s:i=1:d=3");
    let regions = t.screen().scroll_regions();
    // Offset 7: the cell in column 4 is drawn at x 47 to 57.
    assert_eq!(
        drawn_cell(regions, (5, 1), (52.0, 25.0), (10.0, 20.0), 0),
        (4, 1)
    );
    assert_eq!(
        drawn_cell(regions, (2, 1), (22.0, 25.0), (10.0, 20.0), 0),
        (2, 1)
    );
}

#[test]
fn the_cell_under_the_pointer_of_a_region_while_the_view_is_scrolled() {
    use super::scroll_region::drawn_cell;
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:x=2:w=3:y=2:h=4");
    osc2254(&mut t, "a=s:i=1:d=5");
    let regions = t.screen().scroll_regions();
    let size = (10.0, 20.0);
    // Scrolled back 2 rows, the rectangle (rows 1 to 4) is drawn at rows 3
    // to 6, and the cells in it 15 pixels lower: line 2's is at y 95 to 115.
    assert_eq!(drawn_cell(regions, (2, 5), (25.0, 100.0), size, 2), (2, 4));
    assert_eq!(drawn_cell(regions, (2, 6), (25.0, 130.0), size, 2), (2, 5));
    // At the edges of the rectangle, the cell at the edge.
    assert_eq!(drawn_cell(regions, (2, 4), (25.0, 85.0), size, 2), (2, 3));
    assert_eq!(drawn_cell(regions, (2, 6), (25.0, 135.0), size, 2), (2, 6));
    // Above the drawn rectangle and beside it: where the pointer is.
    assert_eq!(drawn_cell(regions, (2, 2), (25.0, 50.0), size, 2), (2, 2));
    assert_eq!(drawn_cell(regions, (0, 5), (5.0, 100.0), size, 2), (0, 5));
    // The row of a line above the screen: unchanged.
    assert_eq!(drawn_cell(regions, (2, 1), (25.0, 30.0), size, 2), (2, 1));
}

#[test]
fn scrolling_a_scrollback_region_by_huge_amounts_costs_little() {
    let mut t = lettered(6, 4);
    osc2254(&mut t, "a=d:i=1:k=2");
    let start = Instant::now();
    for _ in 0..40 {
        osc2254(&mut t, "a=s:i=1:d=1099511627776");
    }
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(t.screen().grid().history.len() <= 100);
    let state = region_state(&mut t, 1);
    let kept: usize = state
        .split(':')
        .find_map(|kv| kv.strip_prefix("b="))
        .unwrap()
        .parse()
        .unwrap();
    assert!(kept <= t.screen().grid().history.len(), "{state}");
    for _ in 0..40 {
        osc2254(&mut t, "a=s:i=1:d=-1099511627776");
    }
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn scrolling_past_everything_kept_leaves_nothing_kept() {
    let mut t = lettered(5, 5);
    osc2254(&mut t, "a=d:i=1:y=2:h=3:k=1");
    osc2254(&mut t, "a=s:i=1:d=20");
    assert_eq!(region_state(&mut t, 1), "i=1:P=20:r=0:b=1:f=0");
    osc2254(&mut t, "a=s:i=1:d=-1000");
    assert_eq!(lines(&t), ["A", "", "", "", "E"]);
    assert_eq!(region_state(&mut t, 1), "i=1:P=-980:r=0:b=0:f=0");
    // And the other way.
    osc2254(&mut t, "a=s:i=1:d=2000");
    assert_eq!(region_state(&mut t, 1), "i=1:P=1020:r=0:b=0:f=0");
}

#[test]
fn halves_of_wide_characters_left_by_a_scroll_do_not_erase_their_neighbors() {
    let mut t = Terminal::new(10, 1, 100);
    t.feed("a|\u{65e5}xy".as_bytes());
    osc2254(&mut t, "a=d:i=1:o=h:x=3:w=4:y=1:h=1");
    // The character moves left, leaving its second half at the edge.
    osc2254(&mut t, "a=s:i=1:d=10");
    assert!(cell(&t, 0, 2).flags.contains(Flags::WIDE_SPACER));
    // Scrolling again, or printing over the half, leaves the border.
    osc2254(&mut t, "a=s:i=1:d=10");
    assert_eq!(cell(&t, 0, 1).c, '|');
    t.feed(b"\x1b[1;4Hz");
    assert_eq!(cell(&t, 0, 1).c, '|');
    osc2254(&mut t, "a=s:i=1:d=-10");
    t.feed(b"\x1b[1;3Hq");
    assert_eq!(cell(&t, 0, 1).c, '|');
}

/// A 1×3 pixel image, three rows high, placed at the cursor without moving it.
const TALL: &[u8] = b"\x1b_Ga=T,f=24,s=1,v=3,c=1,r=3,C=1;AAAAAAAAAAAA\x1b\\";

fn placement_rows(t: &Terminal) -> Vec<(i64, u32, [u32; 4], u32)> {
    let top = t.screen().grid().scrolled as i64;
    let placements = t.screen().graphics().placements();
    placements
        .iter()
        .map(|p| (p.line - top, p.rows, p.source, p.region))
        .collect()
}

#[test]
fn pulling_a_row_back_keeps_the_images_that_leave_the_region() {
    let mut t = Terminal::new(6, 4, 100);
    t.feed(b"a\r\nb\r\nc\r\nd\r\ne");
    osc2254(&mut t, "a=d:i=1:h=3:k=1");
    osc2254(&mut t, "a=s:i=1:d=20");
    // One in the last row of the region, one in the row below it.
    let one = b"\x1b_Ga=T,f=24,s=1,v=1,c=1,r=1,C=1;AAAA\x1b\\";
    t.feed(b"\x1b[3;1H");
    t.feed(one);
    t.feed(b"\x1b[4;1H");
    t.feed(one);
    let top = t.screen().grid().scrolled as i64;
    let lines = |t: &Terminal| -> Vec<(i64, u32)> {
        let placements = t.screen().graphics().placements();
        placements.iter().map(|p| (p.line, p.region)).collect()
    };
    assert_eq!(lines(&t), [(top + 2, 0), (top + 3, 0)]);
    osc2254(&mut t, "a=s:i=1:d=-20");
    // The first one is kept after the region, unseen; the other stays in
    // its row of the screen.
    let top = t.screen().grid().scrolled as i64;
    assert_eq!(lines(&t), [(top + 3, 1), (top + 3, 0)]);
    // The row comes back with its image.
    osc2254(&mut t, "a=s:i=1:d=20");
    let top = t.screen().grid().scrolled as i64;
    assert_eq!(lines(&t), [(top + 2, 1), (top + 3, 0)]);
}

#[test]
fn rows_pulled_past_what_the_region_keeps_lose_their_images() {
    let mut t = Terminal::new(6, 4, 100);
    t.feed(b"a\r\nb\r\nc\r\nd\r\ne\r\nf");
    osc2254(&mut t, "a=d:i=1:h=3:k=1");
    osc2254(&mut t, "a=s:i=1:d=40");
    t.feed(b"\x1b[3;1H\x1b_Ga=T,f=24,s=1,v=1,c=1,r=1,C=1;AAAA\x1b\\");
    osc2254(&mut t, "a=s:i=1:d=-40");
    assert!(t.screen().graphics().placements().is_empty());
    assert!(t.screen().graphics().is_empty());
}

#[test]
fn images_kept_after_a_scrollback_region_go_when_the_screen_scrolls_into_the_history() {
    let mut t = Terminal::new(6, 4, 100);
    t.feed(b"a\r\nb\r\nc\r\nd\r\ne");
    osc2254(&mut t, "a=d:i=1:h=3:k=2");
    osc2254(&mut t, "a=s:i=1:d=20");
    t.feed(b"\x1b[3;1H\x1b_Ga=T,f=24,s=1,v=1,c=1,r=1,C=1;AAAA\x1b\\");
    osc2254(&mut t, "a=s:i=1:d=-20");
    assert_eq!(t.screen().graphics().placements().len(), 1);
    // The rows kept after the region are dropped, with their images.
    t.feed(b"\x1b[4;1H\n");
    assert!(t.screen().graphics().placements().is_empty());
}

#[test]
fn an_image_a_scrollback_region_kept_leaves_it_when_the_screen_scrolls_it_into_the_history() {
    let mut t = Terminal::new(6, 4, 100);
    t.feed(b"a\r\nb\r\nc\r\nd\r\ne");
    osc2254(&mut t, "a=d:i=1:h=3:k=1");
    osc2254(&mut t, "a=s:i=1:d=20");
    t.feed(b"\x1b[3;1H\x1b_Ga=T,f=24,s=1,v=1,c=1,r=1,C=1;AAAA\x1b\\");
    // The image is kept after the region, and comes back into it.
    osc2254(&mut t, "a=s:i=1:d=-20");
    osc2254(&mut t, "a=s:i=1:d=20");
    assert_eq!(t.screen().graphics().placements()[0].region, 1);
    // Line feeds scroll it into the history, where it moves with the rows.
    t.feed(b"\x1b[4;1H\n\n\n");
    let top = t.screen().grid().scrolled as i64;
    let p = t.screen().graphics().placements()[0];
    assert!(p.line < top);
    assert_eq!(p.region, 0);
    // Discarding what the region kept leaves it alone.
    osc2254(&mut t, "a=r:i=1");
    assert_eq!(t.screen().graphics().placements().len(), 1);
}

#[test]
fn an_image_a_scrollback_region_kept_leaves_it_when_part_of_it_goes_into_the_history() {
    let mut t = terminal_with_a_kept_image(TALL);
    // The image comes back into the region, and line feeds scroll the first
    // row of it into the history.
    osc2254(&mut t, "a=s:i=1:d=20");
    t.feed(b"\x1b[6;1H\n\n\n");
    let top = t.screen().grid().scrolled as i64;
    let p = t.screen().graphics().placements()[0];
    assert!(p.line < top && p.line + i64::from(p.rows) > top);
    assert_eq!(p.region, 0);
    // Discarding what the region kept leaves all of it.
    osc2254(&mut t, "a=r:i=1");
    assert_eq!(t.screen().graphics().placements()[0].rows, 3);
}

/// A 6×6 screen with a region on rows 1 to 3 that uses the scrollback,
/// and `image` placed in its last row and kept after it, at the screen's
/// fourth row, by pulling a row back from the history.
fn terminal_with_a_kept_image(image: &[u8]) -> Terminal {
    let mut t = Terminal::new(6, 6, 100);
    t.screen_mut().set_cell_size(10, 20);
    t.feed(b"a\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng");
    osc2254(&mut t, "a=d:i=1:h=3:k=1");
    osc2254(&mut t, "a=s:i=1:d=20");
    t.feed(b"\x1b[3;1H");
    t.feed(image);
    osc2254(&mut t, "a=s:i=1:d=-20");
    let top = t.screen().grid().scrolled as i64;
    let p = t.screen().graphics().placements()[0];
    assert_eq!((p.line - top, p.region), (3, 1));
    t
}

const ONE: &[u8] = b"\x1b_Ga=T,f=24,s=1,v=1,c=1,r=1,C=1;AAAA\x1b\\";

#[test]
fn text_on_the_rows_below_a_region_leaves_the_sixel_images_it_kept() {
    let mut t = terminal_with_a_kept_image(SIXEL);
    let before = placement_rows(&t);
    t.feed(b"\x1b[4;1Hxx\x1b[5;1Hxx");
    assert_eq!(placement_rows(&t), before);
}

#[test]
fn scrolling_the_rows_below_a_region_leaves_the_images_it_kept() {
    let mut t = terminal_with_a_kept_image(ONE);
    let before = placement_rows(&t);
    // A margin scroll over rows 4 to 6.
    t.feed(b"\x1b[4;6r\x1b[6;1H\n\n");
    assert_eq!(placement_rows(&t), before);
    t.feed(b"\x1b[4;1H\x1b[M\x1b[L");
    assert_eq!(placement_rows(&t), before);
}

#[test]
fn deleting_images_by_position_leaves_those_a_region_kept() {
    let mut t = terminal_with_a_kept_image(ONE);
    let before = placement_rows(&t);
    for delete in ["d=p,x=1,y=4", "d=c", "d=y,y=4", "d=x,x=1", "d=a"] {
        t.feed(b"\x1b[4;1H");
        t.feed(format!("\x1b_Ga=d,{delete}\x1b\\").as_bytes());
        assert_eq!(placement_rows(&t), before, "{delete}");
    }
}

/// A 6×6 screen with a region on rows 2 to 4 that keeps a row on each
/// side, and `image` placed in its last row and kept after it, at the
/// screen's fifth row, by scrolling the region down.
fn terminal_with_an_image_kept_after_a_region(image: &[u8]) -> Terminal {
    let mut t = Terminal::new(6, 6, 100);
    t.screen_mut().set_cell_size(10, 20);
    osc2254(&mut t, "a=d:i=1:y=2:h=3:k=1");
    t.feed(b"\x1b[4;1H");
    t.feed(image);
    osc2254(&mut t, "a=s:i=1:d=-20");
    let top = t.screen().grid().scrolled as i64;
    let p = t.screen().graphics().placements()[0];
    assert_eq!((p.line - top, p.region), (4, 1));
    t
}

#[test]
fn text_on_the_rows_next_to_a_region_leaves_the_sixel_images_it_kept() {
    let mut t = terminal_with_an_image_kept_after_a_region(SIXEL);
    let before = placement_rows(&t);
    t.feed(b"\x1b[5;1Hxx\x1b[6;1Hxx");
    assert_eq!(placement_rows(&t), before);
}

#[test]
fn scrolling_the_rows_next_to_a_region_leaves_the_images_it_kept() {
    let mut t = terminal_with_an_image_kept_after_a_region(ONE);
    let before = placement_rows(&t);
    // A margin scroll over rows 5 and 6.
    t.feed(b"\x1b[5;6r\x1b[6;1H\n\n");
    assert_eq!(placement_rows(&t), before);
    t.feed(b"\x1b[5;1H\x1b[M\x1b[L");
    assert_eq!(placement_rows(&t), before);
}

#[test]
fn deleting_images_by_position_leaves_those_kept_next_to_a_region() {
    let mut t = terminal_with_an_image_kept_after_a_region(ONE);
    let before = placement_rows(&t);
    for delete in ["d=p,x=1,y=5", "d=c", "d=y,y=5", "d=x,x=1", "d=a"] {
        t.feed(b"\x1b[5;1H");
        t.feed(format!("\x1b_Ga=d,{delete}\x1b\\").as_bytes());
        assert_eq!(placement_rows(&t), before, "{delete}");
    }
}

#[test]
fn an_image_placed_in_a_region_moves_with_it_from_the_start() {
    let mut t = Terminal::new(6, 6, 100);
    osc2254(&mut t, "a=d:i=1:y=2:h=3");
    t.feed(b"\x1b[3;1H\x1b_Ga=T,f=24,s=1,v=1,c=1,r=1;AAAA\x1b\\");
    // Outside of its rows: not.
    t.feed(b"\x1b[6;1H\x1b_Ga=T,f=24,s=1,v=1,c=1,r=1;AAAA\x1b\\");
    t.feed(b"\x1b[3;1H\x1b_Ga=T,f=24,s=1,v=1,c=1,r=1;AAAA\x1b\\");
    let regions: Vec<_> = t
        .screen()
        .graphics()
        .placements()
        .iter()
        .map(|p| p.region)
        .collect();
    assert_eq!(regions, [1, 0, 1]);
    // A sixel image too.
    let mut t = Terminal::new(10, 6, 100);
    t.screen_mut().set_cell_size(10, 20);
    osc2254(&mut t, "a=d:i=1:y=2:h=3");
    t.feed(b"\x1b[3;1H");
    t.feed(SIXEL);
    assert_eq!(t.screen().graphics().placements()[0].region, 1);
}

#[test]
fn only_a_command_that_places_an_image_adopts_it_into_a_region() {
    let mut t = Terminal::new(6, 6, 100);
    t.feed(b"\x1b[3;1H\x1b_Ga=T,i=9,p=4,f=24,s=1,v=1,c=1,r=1;AAAA\x1b\\");
    osc2254(&mut t, "a=d:i=1:y=2:h=3");
    // Transmitting or deleting places nothing: the old placement waits for
    // the region's next scroll.
    t.feed(b"\x1b_Ga=t,i=5,f=24,s=1,v=1;AAAA\x1b\\");
    t.feed(b"\x1b_Ga=d,d=i,i=77\x1b\\");
    assert_eq!(t.screen().graphics().placements()[0].region, 0);
    // Placing again with the same id replaces it, and adopts the new one.
    t.feed(b"\x1b[4;1H\x1b_Ga=p,i=9,p=4,c=1,r=1\x1b\\");
    let placements = t.screen().graphics().placements();
    assert_eq!(placements.len(), 1);
    assert_eq!(placements[0].region, 1);
}

#[test]
fn images_reaching_out_of_a_region_are_cut_to_it_when_it_goes() {
    // Below the rectangle (lines 1 to 3): the last row stays.
    let mut t = Terminal::new(6, 6, 100);
    osc2254(&mut t, "a=d:i=1:y=2:h=3");
    t.feed(b"\x1b[4;1H");
    t.feed(TALL);
    assert_eq!(placement_rows(&t), [(3, 3, [0, 0, 1, 3], 1)]);
    osc2254(&mut t, "a=r:i=1");
    assert_eq!(placement_rows(&t), [(3, 1, [0, 0, 1, 1], 0)]);
    // Above the rectangle (lines 2 to 3): the first row goes.
    let mut t = Terminal::new(6, 6, 100);
    osc2254(&mut t, "a=d:i=1:y=3:h=2");
    t.feed(b"\x1b[2;1H");
    t.feed(TALL);
    osc2254(&mut t, "a=r:i=1");
    assert_eq!(placement_rows(&t), [(2, 2, [0, 1, 1, 2], 0)]);
    // Discarding what a region kept cuts them as well, before the rows move.
    let mut t = Terminal::new(6, 6, 100);
    osc2254(&mut t, "a=d:i=1:y=3:h=2");
    t.feed(b"\x1b[2;1H");
    t.feed(TALL);
    t.feed(b"\x1b[T");
    assert_eq!(placement_rows(&t), [(3, 2, [0, 1, 1, 2], 0)]);
}

#[test]
fn a_feature_query_echoes_the_last_of_a_key_given_twice() {
    let mut t = term(10, 3);
    assert_eq!(
        reply_to(&mut t, "a=q:e=d:k=2:k=3"),
        "\x1b]2254;a=q:e=d:k=3\x1b\\"
    );
}

#[test]
fn positions_and_lines_saturate() {
    let mut t = lettered(6, 6);
    osc2254(&mut t, "a=d:i=1:y=2:h=4:P=2147483640");
    for _ in 0..4 {
        osc2254(&mut t, "a=s:i=1:d=1099511627776");
    }
    assert!(region_state(&mut t, 1).contains("P=2147483647"));
}

#[test]
fn scrolling_a_little_past_what_was_kept_keeps_the_last_lines_that_moved_out() {
    let mut t = lettered(5, 5);
    osc2254(&mut t, "a=d:i=1:y=2:h=3:k=2");
    // Three rows and one more: B, C and D move out and then a blank one.
    osc2254(&mut t, "a=s:i=1:d=80");
    assert_eq!(lines(&t), ["A", "", "", "", "E"]);
    assert_eq!(region_state(&mut t, 1), "i=1:P=80:r=0:b=2:f=0");
    osc2254(&mut t, "a=s:i=1:d=-40");
    assert_eq!(lines(&t), ["A", "D", "", "", "E"]);
}
