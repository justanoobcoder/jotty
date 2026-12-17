//! Searching the scrollback and the screen.

use crate::selection::Point;
use crate::terminal::Screen;
use crate::text::LineText;

/// Which way a search goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Toward the top of the history.
    Older,
    /// Toward the bottom of the screen.
    Newer,
}

impl Direction {
    #[must_use]
    pub fn reversed(self) -> Direction {
        match self {
            Direction::Older => Direction::Newer,
            Direction::Newer => Direction::Older,
        }
    }
}

/// Like [`find`], but past the last match in `direction` it continues from
/// the other end, as vim does.
#[must_use]
pub fn find_wrapping(
    screen: &Screen,
    query: &str,
    from: Point,
    direction: Direction,
    inclusive: bool,
) -> Option<(Point, Point)> {
    find(screen, query, from, direction, inclusive).or_else(|| {
        let edge = match direction {
            Direction::Older => Point {
                line: screen.rows() as isize - 1,
                col: usize::MAX,
            },
            Direction::Newer => Point {
                line: screen.first_line(),
                col: 0,
            },
        };
        // The lines past `from` were just searched; its own line may still
        // hold a match on the other side of it.
        find_until(
            screen,
            query,
            edge,
            direction,
            /* inclusive= */ true,
            Some(from.line),
        )
    })
}

/// Finds `query` from `from` in `direction`: the nearest match that starts
/// before `from` (Older) or after it (Newer), or at it with `inclusive`.
/// Matches may span soft-wrapped rows. The search ignores case unless the
/// query has an uppercase letter, and compares the first character of
/// each cell (combining marks are ignored). Returns the first and last
/// cell.
fn find(
    screen: &Screen,
    query: &str,
    from: Point,
    direction: Direction,
    inclusive: bool,
) -> Option<(Point, Point)> {
    find_until(screen, query, from, direction, inclusive, None)
}

/// [`find`], giving up after the line `stop` (when given) instead of at
/// the end of the history or screen.
fn find_until(
    screen: &Screen,
    query: &str,
    from: Point,
    direction: Direction,
    inclusive: bool,
    stop: Option<isize>,
) -> Option<(Point, Point)> {
    let needle = Needle::new(query)?;
    let before = |p: Point| p < from || (inclusive && p == from);
    let after = |p: Point| p > from || (inclusive && p == from);

    let top = screen.first_line();
    let bottom = screen.rows() as isize - 1;
    let mut line = from.line.clamp(top, bottom);
    loop {
        let text = LineText::new(screen, Point { line, col: 0 })?;
        let mut matches = needle.matches(&text);
        let found = match direction {
            Direction::Older => matches.rfind(|m| before(m.0)),
            Direction::Newer => matches.find(|m| after(m.0)),
        };
        if found.is_some() {
            return found;
        }
        line = match direction {
            Direction::Older if text.first > top && stop.is_none_or(|s| text.first > s) => {
                text.first - 1
            }
            Direction::Newer if text.last < bottom && stop.is_none_or(|s| text.last < s) => {
                text.last + 1
            }
            _ => return None,
        };
    }
}

/// A query, ready to be compared with the text of a line.
struct Needle {
    chars: Vec<char>,
    case_sensitive: bool,
}

impl Needle {
    /// `None` when the query has nothing to look for.
    fn new(query: &str) -> Option<Needle> {
        use unicode_normalization::UnicodeNormalization;
        use unicode_width::UnicodeWidthChar;
        let mut needle = Needle {
            chars: Vec::new(),
            case_sensitive: query.chars().any(char::is_uppercase),
        };
        // Composed, so that both forms of a letter with a mark match; marks
        // that don't compose are ignored, as they are on screen.
        needle.chars = query
            .nfc()
            .filter(|c| c.width() != Some(0))
            .map(|c| needle.fold(c))
            .collect();
        (!needle.chars.is_empty()).then_some(needle)
    }

    fn fold(&self, c: char) -> char {
        if self.case_sensitive {
            c
        } else {
            c.to_lowercase().next().unwrap_or(c)
        }
    }

    /// The first and last cell of each match in `text`, in order. They may
    /// overlap.
    fn matches(&self, text: &LineText) -> impl DoubleEndedIterator<Item = (Point, Point)> {
        // One character per cell: the cluster's first one.
        let hay: Vec<char> = (0..text.cells.len())
            .map(|i| self.fold(cell_char(text, i)))
            .collect();
        (0..=hay.len().saturating_sub(self.chars.len()))
            .filter(move |&i| hay[i..].starts_with(&self.chars))
            .map(|i| {
                let last = i + self.chars.len() - 1;
                (text.cells[i].point, text.cells[last].point)
            })
    }
}

/// How a cell is part of the matches in view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matched {
    /// In the match the search is at.
    Current,
    /// In another one.
    Other,
}

/// The matches in view, to highlight.
pub struct Matches {
    /// The first and last cell of each, in order: as they all have as many
    /// characters, both their starts and their ends only go forward.
    all: Vec<(Point, Point)>,
    current: Option<(Point, Point)>,
}

impl Matches {
    /// Finds the matches of `query` in the rows of `screen` in view and the
    /// line above them, the
    /// search being at `current`. That one counts only where it still
    /// matches: output may have changed its text.
    #[must_use]
    pub fn in_view(screen: &Screen, query: &str, current: Option<(Point, Point)>) -> Matches {
        let mut all = Vec::new();
        let rows = screen.rows() as isize;
        let view_top = -(screen.display_offset() as isize);
        // The line above the view shows in part while the grid is shifted
        // by a pixel scroll, when it exists.
        let top = if screen.row_at(view_top - 1).is_some() {
            view_top - 1
        } else {
            view_top
        };
        let bottom = view_top + rows - 1;
        if let Some(needle) = Needle::new(query) {
            // A line can wrap over the whole history. Enough of it to find
            // the matches that reach into view: each character takes at
            // most a row.
            let reach = rows + needle.chars.len() as isize;
            let mut line = top;
            while line <= bottom
                && let Some(text) = LineText::around(screen, Point { line, col: 0 }, reach)
            {
                all.extend(
                    needle
                        .matches(&text)
                        .filter(|(start, end)| end.line >= top && start.line <= bottom),
                );
                line = text.last + 1;
            }
        }
        let current = current.filter(|m| all.binary_search(m).is_ok());
        Matches { all, current }
    }

    /// Whether the cell at `point` is in a match, and which.
    #[must_use]
    pub fn at(&self, point: Point) -> Option<Matched> {
        if self
            .current
            .is_some_and(|(start, end)| (start..=end).contains(&point))
        {
            return Some(Matched::Current);
        }
        // Of the matches that don't end before the cell, the first starts
        // first.
        let i = self.all.partition_point(|&(_, end)| end < point);
        let &(start, _) = self.all.get(i)?;
        (start <= point).then_some(Matched::Other)
    }
}

/// The character cell `i` stands for in a search: the one its cluster
/// composes into, or else its first.
fn cell_char(text: &LineText, i: usize) -> char {
    use unicode_normalization::UnicodeNormalization;
    let cell = &text.cells[i];
    let end = text.cells.get(i + 1).map_or(text.text.len(), |c| c.offset);
    let cluster = &text.text[cell.offset..end];
    if cluster.len() == cell.c.len_utf8() {
        return cell.c;
    }
    let mut composed = cluster.nfc();
    match (composed.next(), composed.next()) {
        (Some(c), None) => c,
        _ => cell.c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_forms_of_a_marked_letter_match() {
        let mut t = Terminal::new(20, 1, 0);
        t.feed("cafe\u{301} ha\u{300} ha".as_bytes());
        let from = Point { line: 0, col: 19 };
        for query in ["caf\u{e9}", "cafe\u{301}", "h\u{e0}"] {
            assert!(
                find(
                    t.screen(),
                    query,
                    from,
                    Direction::Older,
                    /* inclusive= */ true
                )
                .is_some(),
                "{query}"
            );
        }
        // The plain letter is another one.
        let found = find(
            t.screen(),
            "ha",
            from,
            Direction::Older,
            /* inclusive= */ true,
        )
        .unwrap();
        assert_eq!(found.0.col, 8);
        let first = Point { line: 0, col: 7 };
        assert_eq!(
            find(
                t.screen(),
                "ha",
                first,
                Direction::Older,
                /* inclusive= */ true
            ),
            None
        );
    }
    use crate::terminal::Terminal;

    fn p(line: isize, col: usize) -> Point {
        Point { line, col }
    }

    /// "foo" twice in history, once wrapped across rows on screen.
    fn terminal() -> Terminal {
        let mut t = Terminal::new(8, 3, 10);
        t.feed(b"a foo\r\nFoo b\r\nxx\r\nyyyyyyfoo\r\nzz");
        t
    }

    #[test]
    fn finds_older_matches_in_order() {
        let t = terminal();
        let s = t.screen();
        // History: -3 "a foo", -2 "Foo b", -1 "xx"; screen: 0-1
        // "yyyyyyfo|o", 2 "zz".
        let end = p(2, 7);
        let m = find(s, "foo", end, Direction::Older, /* inclusive= */ true).unwrap();
        assert_eq!(m, (p(0, 6), p(1, 0)));
        let m = find(s, "foo", m.0, Direction::Older, /* inclusive= */ false).unwrap();
        assert_eq!(m, (p(-2, 0), p(-2, 2)));
        let m = find(s, "foo", m.0, Direction::Older, /* inclusive= */ false).unwrap();
        assert_eq!(m, (p(-3, 2), p(-3, 4)));
        assert_eq!(
            find(s, "foo", m.0, Direction::Older, /* inclusive= */ false),
            None
        );
        // And back.
        let m = find(s, "foo", m.0, Direction::Newer, /* inclusive= */ false).unwrap();
        assert_eq!(m, (p(-2, 0), p(-2, 2)));
    }

    #[test]
    fn uppercase_makes_it_case_sensitive() {
        let t = terminal();
        let m = find(
            t.screen(),
            "Foo",
            p(2, 7),
            Direction::Older,
            /* inclusive= */ true,
        )
        .unwrap();
        assert_eq!(m, (p(-2, 0), p(-2, 2)));
    }

    #[test]
    fn wraps_around() {
        let t = terminal();
        let s = t.screen();
        // Past the oldest match, the newest one.
        let m = find_wrapping(
            s,
            "foo",
            p(-3, 2),
            Direction::Older,
            /* inclusive= */ false,
        )
        .unwrap();
        assert_eq!(m, (p(0, 6), p(1, 0)));
        let m = find_wrapping(s, "foo", m.0, Direction::Newer, /* inclusive= */ false).unwrap();
        assert_eq!(m, (p(-3, 2), p(-3, 4)));
    }

    /// The cells in view that match, as rows of `.` for none, `o` for a
    /// match and `c` for the current one.
    fn shown(screen: &Screen, query: &str, current: Option<(Point, Point)>) -> Vec<String> {
        let matches = Matches::in_view(screen, query, current);
        let offset = screen.display_offset() as isize;
        (0..screen.rows() as isize)
            .map(|row| {
                (0..screen.cols())
                    .map(|col| match matches.at(p(row - offset, col)) {
                        None => '.',
                        Some(Matched::Other) => 'o',
                        Some(Matched::Current) => 'c',
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn matches_in_view_are_marked() {
        let mut t = terminal();
        assert_eq!(
            shown(t.screen(), "foo", None),
            ["......oo", "o.......", "........"]
        );
        // Scrolled back: "a foo", "Foo b" and "xx".
        t.screen_mut().scroll_display(isize::MAX);
        let current = Some((p(-2, 0), p(-2, 2)));
        assert_eq!(
            shown(t.screen(), "foo", current),
            ["..ooo...", "ccc.....", "........"]
        );
        assert_eq!(shown(t.screen(), "Foo", None)[0], "........");
        for query in ["", "nope"] {
            assert_eq!(shown(t.screen(), query, None), ["........"; 3]);
        }
    }

    #[test]
    fn a_match_that_starts_or_ends_out_of_view_is_marked_in_it() {
        let mut t = Terminal::new(4, 2, 10);
        t.feed(b"abcdefghijkl");
        // History: "abcd"; screen: "efgh", "ijkl".
        assert_eq!(shown(t.screen(), "cdef", None), ["oo..", "...."]);
        assert_eq!(shown(t.screen(), "bcdefghij", None), ["oooo", "oo.."]);
        t.screen_mut().scroll_display(1);
        assert_eq!(shown(t.screen(), "ghij", None), ["....", "..oo"]);
    }

    #[test]
    fn the_line_above_the_view_is_marked_for_a_pixel_scroll() {
        let mut t = Terminal::new(4, 2, 10);
        t.feed(b"abcdefghijkl");
        // History: "abcd"; screen: "efgh", "ijkl".
        let matches = Matches::in_view(t.screen(), "abcd", None);
        assert_eq!(matches.at(p(-1, 2)), Some(Matched::Other));
        // With nothing above the view, there is nothing more to find.
        t.screen_mut().scroll_display(isize::MAX);
        let matches = Matches::in_view(t.screen(), "efgh", None);
        assert_eq!(matches.at(p(0, 0)), Some(Matched::Other));
    }

    #[test]
    fn the_current_match_shows_over_those_it_overlaps() {
        let mut t = Terminal::new(6, 1, 0);
        t.feed(b"aaaa b");
        let at = |col| Some((p(0, col), p(0, col + 1)));
        assert_eq!(shown(t.screen(), "aa", at(1)), ["occo.."]);
        // Text that no longer matches isn't the current match.
        assert_eq!(shown(t.screen(), "aa", at(3)), ["oooo.."]);
    }

    #[test]
    fn nothing_found() {
        let t = terminal();
        assert_eq!(
            find(
                t.screen(),
                "nope",
                p(2, 7),
                Direction::Older,
                /* inclusive= */ true
            ),
            None
        );
        assert_eq!(
            find(
                t.screen(),
                "",
                p(2, 7),
                Direction::Older,
                /* inclusive= */ true
            ),
            None
        );
    }
}
