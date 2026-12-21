//! Mouse text selection.
//!
//! Points use "screen lines": 0 is the top row of the live screen, negative
//! lines are in the scrollback history. Scrolling the view therefore does
//! not move a selection; new output clears it.

use std::ops::Range;

use crate::terminal::scroll_region::{Follow, FollowSteps, RegionMove};
use crate::terminal::{Cell, Flags, Screen};

/// Characters that end a word for double-click selection by default,
/// besides whitespace. Paths, URLs and options stay in one piece.
pub const DEFAULT_WORD_DELIMITERS: &str = "\"'`()[]{}<>|,;";

fn is_word(cell: &Cell, delimiters: &str) -> bool {
    // The spacer of a wide character belongs to that character.
    cell.flags.contains(Flags::WIDE_SPACER)
        || !(cell.c.is_whitespace() || delimiters.contains(cell.c))
}

/// A fingerprint of the text of the row at `line`. Trailing blanks are
/// left out: the history doesn't store them.
pub(crate) fn row_hash(screen: &Screen, line: isize) -> Option<u64> {
    use std::hash::{BuildHasher, Hash, Hasher};
    let row = screen.row_at(line)?;
    let mut hasher = foldhash::fast::FixedState::default().build_hasher();
    row.wrapped.hash(&mut hasher);
    let cells = row.cells();
    let end = cells.iter().rposition(|c| c.c != ' ').map_or(0, |i| i + 1);
    for cell in &cells[..end] {
        cell.c.hash(&mut hasher);
    }
    Some(hasher.finish())
}

/// What to know of the selected text before output, see
/// [`Selection::live_rows`].
#[derive(Debug, Clone, Default)]
pub struct LiveRows {
    /// A fingerprint of each selected row.
    rows: Vec<LiveRow>,
    /// The characters of the cells of the rows that a region may move,
    /// row after row.
    chars: Vec<char>,
}

impl LiveRows {
    /// Forgets every row, keeping the room.
    pub fn clear(&mut self) {
        self.rows.clear();
        self.chars.clear();
    }

    /// Adds the rows from `start` to `end` that are on the screen or in the
    /// history, as [`Selection::live_rows`] does for what it selects, except
    /// those already there: spans added one after another, each starting
    /// no earlier than the one before, share their rows. Returns which of
    /// the rows are the span's, for [`Selection::follow_output_in`].
    pub fn push_span(&mut self, screen: &Screen, start: Point, end: Point) -> Range<usize> {
        let regions = screen.scroll_regions();
        let lo = start.line.max(0);
        let mut from = lo;
        if let Some(last) = self.rows.last() {
            from = from.max(last.line + 1);
        }
        let lines = from..=end.line.min(screen.rows() as isize - 1);
        for line in lines {
            let Some(hash) = row_hash(screen, line) else {
                continue;
            };
            let mut cells = None;
            if regions.iter().any(|r| r.reaches(line))
                && let Some(row) = screen.row_at(line)
            {
                let first = self.chars.len();
                self.chars.extend(row.cells().iter().map(|c| c.c));
                cells = Some(first..self.chars.len());
            }
            self.rows.push(LiveRow { line, hash, cells });
        }
        // The rows it shares with the span before come first.
        self.rows.partition_point(|r| r.line < lo)..self.rows.len()
    }
}

/// A selected row before output.
#[derive(Debug, Clone)]
struct LiveRow {
    line: isize,
    hash: u64,
    /// Where the characters of the row's cells are in [`LiveRows::chars`],
    /// when a region reached the row.
    cells: Option<Range<usize>>,
}

/// Whether the cell that was at `(line, col)` with the character `c` still
/// has it where the `steps` took it. Only cells of rows a region moved
/// cells in are looked at, as the fingerprint of the row can't tell moved
/// cells from changed ones; one the region moved out of its rectangle is
/// gone.
fn cell_kept(
    screen: &Screen,
    (mut line, mut col): (isize, usize),
    c: char,
    steps: FollowSteps<'_>,
) -> bool {
    for step in steps {
        match step {
            Follow::Scroll(lines) => line -= lines,
            Follow::Move(mv) => {
                if mv.contains(line, col) {
                    let to_line = line.saturating_add(mv.down);
                    let to_col = col.saturating_add_signed(mv.right);
                    if !mv.contains(to_line, to_col) {
                        return true;
                    }
                    (line, col) = (to_line, to_col);
                }
            }
        }
    }
    screen
        .row_at(line)
        .is_some_and(|r| r.cells().get(col).map_or(' ', |cell| cell.c) == c)
}

/// A cell position in screen lines (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Point {
    pub line: isize,
    pub col: usize,
}

/// Where `p` goes when a region moves cells: along with them when it is
/// one, kept in the rectangle (a position whose text went out of it stays at
/// its edge), or where it was.
#[must_use]
pub fn land(p: Point, mv: &RegionMove) -> Point {
    if !mv.contains(p.line, p.col) {
        return p;
    }
    let (line, col) = mv.land(p.line, p.col);
    Point { line, col }
}

/// Follows the text from `start` to `end` over the `steps` output took it,
/// given the `before` of its rows. Returns where it is now, or `None` when
/// its text changed, was cut by a region's edge, or is gone.
#[must_use]
pub fn follow_span(
    screen: &Screen,
    span: (Point, Point),
    before: &LiveRows,
    steps: FollowSteps<'_>,
) -> Option<(Point, Point)> {
    follow_span_in(screen, span, before, 0..before.rows.len(), steps)
}

/// Like [`follow_span`], with only the `rows` of `before` the span's (see
/// [`LiveRows::push_span`]).
#[must_use]
pub fn follow_span_in(
    screen: &Screen,
    (start, end): (Point, Point),
    before: &LiveRows,
    rows: Range<usize>,
    steps: FollowSteps<'_>,
) -> Option<(Point, Point)> {
    let mut span = Selection::span(start, end, Unit::Fixed);
    if !span.follow_output_in(screen, before, rows, steps) {
        return None;
    }
    let (new_start, new_end) = span.range();
    // Moving doesn't change the size of the text: a cut does.
    let same_lines = new_end.line - new_start.line == end.line - start.line;
    let same_width = start.line != end.line || new_end.col - new_start.col == end.col - start.col;
    (same_lines && same_width).then_some((new_start, new_end))
}

/// First and last cell of the word under `at`, following soft-wrapped
/// lines, or `None` on whitespace and `delimiters`.
fn word_bounds(screen: &Screen, at: Point, delimiters: &str) -> Option<(Point, Point)> {
    let word_at = |p: Point| {
        screen
            .row_at(p.line)
            .and_then(|r| r.cells().get(p.col))
            .is_some_and(|cell| is_word(cell, delimiters))
    };
    if !word_at(at) {
        return None;
    }
    let mut start = at;
    loop {
        let prev = if start.col > 0 {
            Point {
                line: start.line,
                col: start.col - 1,
            }
        } else {
            match screen.row_at(start.line - 1) {
                Some(row) if row.wrapped => Point {
                    line: start.line - 1,
                    col: row.width().saturating_sub(1),
                },
                _ => break,
            }
        };
        if !word_at(prev) {
            break;
        }
        start = prev;
    }
    let mut end = at;
    loop {
        let row = screen.row_at(end.line)?;
        let next = if end.col + 1 < row.width() {
            Point {
                line: end.line,
                col: end.col + 1,
            }
        } else if row.wrapped {
            Point {
                line: end.line + 1,
                col: 0,
            }
        } else {
            break;
        };
        if !word_at(next) {
            break;
        }
        end = next;
    }
    Some((start, end))
}

/// First and last cell of the line under `at`, including the rows it
/// soft-wraps onto.
#[must_use]
pub fn line_bounds(screen: &Screen, at: Point) -> (Point, Point) {
    let mut first = at.line;
    while screen.row_at(first - 1).is_some_and(|r| r.wrapped) {
        first -= 1;
    }
    let mut last = at.line;
    // The last row can be marked as wrapped: what it wraps into isn't there
    // yet.
    while screen.row_at(last).is_some_and(|r| r.wrapped) && screen.row_at(last + 1).is_some() {
        last += 1;
    }
    let end = screen
        .row_at(last)
        .map_or(at.col, |r| r.width().saturating_sub(1));
    (
        Point {
            line: first,
            col: 0,
        },
        Point {
            line: last,
            col: end,
        },
    )
}

/// What a selection grows by while dragging: cells after a single click,
/// words after a double click, lines after a triple click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Cell,
    Word,
    Line,
    /// Made with the keyboard (vi mode): never empty, and dragging doesn't
    /// change it.
    Fixed,
}

/// A selection between two points, by cell, word or line, or a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    anchor: Point,
    head: Point,
    unit: Unit,
    /// What the click itself selected (a word, a line, or command output);
    /// dragging extends from it and never shrinks below it.
    origin: (Point, Point),
    /// A rectangle: the columns between the two corners on every line,
    /// rather than running text.
    block: bool,
}

impl Selection {
    /// An empty selection by cell, started by a click at `at`.
    #[must_use]
    pub fn new(at: Point) -> Self {
        Selection {
            anchor: at,
            head: at,
            unit: Unit::Cell,
            origin: (at, at),
            block: false,
        }
    }

    /// A selection of `start..=end` that is never empty and, when dragged,
    /// grows by `unit`.
    #[must_use]
    pub fn span(start: Point, end: Point, unit: Unit) -> Self {
        Selection {
            anchor: start,
            head: end,
            unit,
            origin: (start, end),
            block: false,
        }
    }

    /// A rectangle with corners `a` and `b`, made with the keyboard.
    #[must_use]
    pub fn block(a: Point, b: Point) -> Self {
        Selection {
            block: true,
            ..Selection::span(a, b, Unit::Fixed)
        }
    }

    /// The word under `at`, following soft-wrapped lines, or `None` on
    /// whitespace and `delimiters`.
    #[must_use]
    pub fn word(screen: &Screen, at: Point, delimiters: &str) -> Option<Self> {
        let (start, end) = word_bounds(screen, at, delimiters)?;
        Some(Selection::span(start, end, Unit::Word))
    }

    /// The whole line under `at`, including the rows it soft-wraps onto.
    #[must_use]
    pub fn line(screen: &Screen, at: Point) -> Self {
        let (start, end) = line_bounds(screen, at);
        Selection::span(start, end, Unit::Line)
    }

    /// Moves the end being dragged to `to`.
    pub fn update(&mut self, to: Point) {
        self.head = to;
    }

    /// Extends the selection to `to` while dragging, by whole words (ended
    /// by whitespace and `delimiters`) or lines if it was started by a
    /// double or triple click.
    pub fn extend(&mut self, screen: &Screen, to: Point, delimiters: &str) {
        let (start, end) = match self.unit {
            Unit::Cell => return self.update(to),
            Unit::Fixed => return,
            Unit::Word => word_bounds(screen, to, delimiters).unwrap_or((to, to)),
            Unit::Line => line_bounds(screen, to),
        };
        let (origin_start, origin_end) = self.origin;
        if start < origin_start {
            self.anchor = origin_end;
            self.head = start;
        } else {
            self.anchor = origin_start;
            self.head = end.max(origin_end);
        }
    }

    /// Moves the selection up by `lines`, after that many rows scrolled into
    /// the history.
    pub fn scroll(&mut self, lines: isize) {
        for p in [
            &mut self.anchor,
            &mut self.head,
            &mut self.origin.0,
            &mut self.origin.1,
        ] {
            p.line -= lines;
        }
    }

    /// A fingerprint of each selected row on the live screen, to tell later
    /// whether output changed the selected text, written to `live` (whose
    /// buffers are reused). Where a region may move cells it also takes the
    /// characters of the row's cells, as moved cells are told apart by where
    /// they went.
    pub fn live_rows(&self, screen: &Screen, live: &mut LiveRows) {
        live.clear();
        let (start, end) = self.range();
        live.push_span(screen, start, end);
    }

    /// Updates the selection after output, given the `live_rows` from
    /// before it and the `steps` the text took: scrolls into the history
    /// and cells that regions moved. The selection follows its rows; it is
    /// dropped (`false`) when selected text changed (also where a region
    /// moved cells: they are compared where they went, and a row that a
    /// region only reached with the output can't be), scrolled out of the
    /// history, or a region moved only a part of it (see `follow_move`).
    pub fn follow_output(
        &mut self,
        screen: &Screen,
        before: &LiveRows,
        steps: FollowSteps<'_>,
    ) -> bool {
        self.follow_output_in(screen, before, 0..before.rows.len(), steps)
    }

    /// Like [`Selection::follow_output`], with only the `rows` of `before`
    /// the selection's (see [`LiveRows::push_span`]).
    pub fn follow_output_in(
        &mut self,
        screen: &Screen,
        before: &LiveRows,
        rows: Range<usize>,
        steps: FollowSteps<'_>,
    ) -> bool {
        for step in steps.clone() {
            match step {
                Follow::Scroll(lines) => self.scroll(lines),
                Follow::Move(mv) => {
                    if !self.follow_move(mv, screen.cols()) {
                        return false;
                    }
                }
            }
        }
        if screen.row_at(self.range().0.line).is_none() {
            return false;
        }
        let Some(rows) = before.rows.get(rows) else {
            return false;
        };
        rows.iter().all(|row| {
            let mut line = row.line;
            let mut moved = false;
            for step in steps.clone() {
                match step {
                    Follow::Scroll(lines) => line -= lines,
                    Follow::Move(mv) => moved |= mv.lines.contains(&line),
                }
            }
            if !moved {
                return row_hash(screen, line) == Some(row.hash);
            }
            // The cells of what a region moved are compared where they
            // went. Without them (the region came with the output) there
            // is nothing to compare.
            row.cells.as_ref().is_some_and(|cells| {
                before.chars[cells.clone()]
                    .iter()
                    .enumerate()
                    .all(|(col, &c)| cell_kept(screen, (row.line, col), c, steps.clone()))
            })
        })
    }

    /// Follows the cells a region moved, on a screen `width` columns wide.
    /// Without any selected cell in the moved rectangle it stays as it is.
    /// With all of them, it moves along, and what goes out of the rectangle
    /// is cut off. Otherwise (or when nothing is left) it can't be told
    /// where the text went, and this returns `false`.
    fn follow_move(&mut self, mv: &RegionMove, width: usize) -> bool {
        let (start, end) = self.range();
        let lo = start.line.max(*mv.lines.start());
        let hi = end.line.min(*mv.lines.end());
        if lo > hi {
            return true;
        }
        // The columns selected on `line`.
        let (left, right) = if self.block {
            self.columns()
        } else {
            (0, width.saturating_sub(1))
        };
        let selected = |line: isize| {
            if self.block {
                (left, right)
            } else {
                (
                    if line == start.line { start.col } else { left },
                    if line == end.line { end.col } else { right },
                )
            }
        };
        // Only the first and last lines, and one between, can differ.
        let samples = [Some(lo), Some(hi), (lo + 1 < hi).then_some(lo + 1)];
        let (first, last) = (*mv.cols.start(), *mv.cols.end());
        let touched = samples
            .iter()
            .flatten()
            .any(|&line| selected(line).0 <= last && selected(line).1 >= first);
        if !touched {
            return true;
        }
        let inside = lo == start.line
            && hi == end.line
            && samples
                .iter()
                .flatten()
                .all(|&line| first <= selected(line).0 && selected(line).1 <= last);
        if !inside {
            return false;
        }
        let multiline = start.line != end.line;
        if mv.right != 0 {
            // Only a row of cells can slide along its row.
            if multiline && !self.block {
                return false;
            }
            let (from, to) = selected(start.line);
            let slid = (
                from.saturating_add_signed(mv.right),
                to.saturating_add_signed(mv.right),
            );
            if slid.1 < first || slid.0 > last {
                return false;
            }
        } else {
            let (first_line, last_line) = (*mv.lines.start(), *mv.lines.end());
            if end.line.saturating_add(mv.down) < first_line
                || start.line.saturating_add(mv.down) > last_line
            {
                return false;
            }
        }
        let (first_line, last_line) = (*mv.lines.start(), *mv.lines.end());
        let block = self.block;
        for p in [
            &mut self.anchor,
            &mut self.head,
            &mut self.origin.0,
            &mut self.origin.1,
        ] {
            let line = p.line.saturating_add(mv.down);
            let col = p.col.saturating_add_signed(mv.right).clamp(first, last);
            *p = if line < first_line {
                // Cut off at the start of the rectangle.
                Point {
                    line: first_line,
                    col: if block { p.col } else { first },
                }
            } else if line > last_line {
                Point {
                    line: last_line,
                    col: if block { p.col } else { last },
                }
            } else {
                Point { line, col }
            };
        }
        true
    }

    /// Whether nothing is selected: a click that didn't drag.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.anchor == self.head && self.unit == Unit::Cell
    }

    /// Start and end, inclusive, in reading order.
    #[must_use]
    pub fn range(&self) -> (Point, Point) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    #[must_use]
    pub fn contains(&self, p: Point) -> bool {
        let (start, end) = self.range();
        if self.block {
            let (left, right) = self.columns();
            return (start.line..=end.line).contains(&p.line) && (left..=right).contains(&p.col);
        }
        !self.is_empty() && start <= p && p <= end
    }

    /// The first and last column of a block selection.
    fn columns(&self) -> (usize, usize) {
        let (a, b) = (self.anchor.col, self.head.col);
        (a.min(b), a.max(b))
    }

    /// The selected text, without trailing blanks. Soft-wrapped rows are
    /// joined; other rows end with a newline.
    #[must_use]
    pub fn text(&self, screen: &Screen) -> String {
        let (start, end) = self.range();
        let mut out = String::new();
        if self.block {
            let (left, right) = self.columns();
            for line in start.line..=end.line {
                let mut text = String::new();
                if let Some(row) = screen.row_at(line) {
                    for cell in row.cells().iter().take(right + 1).skip(left) {
                        if !cell.flags.contains(Flags::WIDE_SPACER) {
                            screen.cell_text(cell, &mut text);
                        }
                    }
                }
                out.push_str(text.trim_end_matches(' '));
                if line != end.line {
                    out.push('\n');
                }
            }
            return out;
        }
        for line in start.line..=end.line {
            let Some(row) = screen.row_at(line) else {
                continue;
            };
            let first = if line == start.line { start.col } else { 0 };
            let last = if line == end.line {
                end.col + 1
            } else {
                row.cells().len()
            };
            let mut text = String::new();
            for cell in row.cells().iter().take(last).skip(first) {
                if !cell.flags.intersects(Flags::WIDE_SPACER | Flags::WRAP_GAP) {
                    screen.cell_text(cell, &mut text);
                }
            }
            let joined = row.wrapped && line != end.line;
            if !joined {
                text.truncate(text.trim_end_matches(' ').len());
            }
            out.push_str(&text);
            if !joined && line != end.line {
                out.push('\n');
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::Terminal;

    fn p(line: isize, col: usize) -> Point {
        Point { line, col }
    }

    #[test]
    fn range_is_ordered() {
        let mut s = Selection::new(p(2, 5));
        s.update(p(1, 3));
        assert_eq!(s.range(), (p(1, 3), p(2, 5)));
        assert!(s.contains(p(1, 80)));
        assert!(s.contains(p(2, 0)));
        assert!(!s.contains(p(2, 6)));
        assert!(!s.contains(p(1, 2)));
    }

    #[test]
    fn empty_selection_contains_nothing() {
        let s = Selection::new(p(0, 0));
        assert!(s.is_empty());
        assert!(!s.contains(p(0, 0)));
    }

    #[test]
    fn text_across_lines() {
        let mut t = Terminal::new(10, 3, 10);
        t.feed(b"hello   \r\nworld");
        let mut s = Selection::new(p(0, 2));
        s.update(p(1, 2));
        assert_eq!(s.text(t.screen()), "llo\nwor");
    }

    #[test]
    fn wrapped_lines_are_joined() {
        let mut t = Terminal::new(4, 3, 10);
        t.feed(b"abcdefg");
        let mut s = Selection::new(p(0, 0));
        s.update(p(1, 3));
        assert_eq!(s.text(t.screen()), "abcdefg");
    }

    #[test]
    fn text_from_history() {
        let mut t = Terminal::new(4, 1, 10);
        t.feed(b"one\r\ntwo");
        let mut s = Selection::new(p(-1, 0));
        s.update(p(0, 3));
        assert_eq!(s.text(t.screen()), "one\ntwo");
    }

    fn word_text(t: &Terminal, at: Point) -> Option<String> {
        Selection::word(t.screen(), at, DEFAULT_WORD_DELIMITERS).map(|s| s.text(t.screen()))
    }

    #[test]
    fn word_under_point() {
        let mut t = Terminal::new(40, 1, 10);
        t.feed(b"ls -la ~/src/foo.rs (x)");
        assert_eq!(word_text(&t, p(0, 1)).as_deref(), Some("ls"));
        assert_eq!(word_text(&t, p(0, 4)).as_deref(), Some("-la"));
        assert_eq!(word_text(&t, p(0, 10)).as_deref(), Some("~/src/foo.rs"));
        assert_eq!(word_text(&t, p(0, 21)).as_deref(), Some("x"));
        // Whitespace, delimiters and cells past the text.
        assert_eq!(word_text(&t, p(0, 2)), None);
        assert_eq!(word_text(&t, p(0, 20)), None);
        assert_eq!(word_text(&t, p(0, 30)), None);
    }

    #[test]
    fn words_end_at_the_given_delimiters() {
        let mut t = Terminal::new(40, 1, 10);
        t.feed(b"a/b:c (d)");
        let word = |col, delimiters| {
            Selection::word(t.screen(), p(0, col), delimiters).map(|s| s.text(t.screen()))
        };
        assert_eq!(word(2, "/:").as_deref(), Some("b"));
        assert_eq!(word(2, "").as_deref(), Some("a/b:c"));
        assert_eq!(word(7, "").as_deref(), Some("(d)"));
    }

    #[test]
    fn single_character_word_is_not_empty() {
        let mut t = Terminal::new(10, 1, 10);
        t.feed(b"a b");
        let s = Selection::word(t.screen(), p(0, 0), DEFAULT_WORD_DELIMITERS).unwrap();
        assert!(!s.is_empty());
        assert!(s.contains(p(0, 0)));
        assert_eq!(s.text(t.screen()), "a");
    }

    #[test]
    fn word_across_wrapped_lines() {
        let mut t = Terminal::new(4, 3, 10);
        t.feed(b"x abcdef y");
        assert_eq!(word_text(&t, p(0, 3)).as_deref(), Some("abcdef"));
        assert_eq!(word_text(&t, p(1, 2)).as_deref(), Some("abcdef"));
    }

    #[test]
    fn word_with_wide_characters() {
        let mut t = Terminal::new(10, 1, 10);
        t.feed("a中文b c".as_bytes());
        assert_eq!(word_text(&t, p(0, 2)).as_deref(), Some("a中文b"));
    }

    #[test]
    fn line_includes_wrapped_rows() {
        let mut t = Terminal::new(4, 4, 10);
        t.feed(b"one\r\nabcdefg\r\nz");
        let s = Selection::line(t.screen(), p(2, 1));
        assert_eq!(s.range(), (p(1, 0), p(2, 3)));
        assert_eq!(s.text(t.screen()), "abcdefg");
        assert_eq!(Selection::line(t.screen(), p(0, 3)).text(t.screen()), "one");
    }

    #[test]
    fn dragging_extends_by_words() {
        let mut t = Terminal::new(40, 2, 10);
        t.feed(b"alpha beta gamma\r\ndelta");
        let screen = t.screen();
        let mut s = Selection::word(screen, p(0, 7), DEFAULT_WORD_DELIMITERS).unwrap();
        s.extend(screen, p(0, 12), DEFAULT_WORD_DELIMITERS);
        assert_eq!(s.text(screen), "beta gamma");
        s.extend(screen, p(0, 1), DEFAULT_WORD_DELIMITERS);
        assert_eq!(s.text(screen), "alpha beta");
        // Dragging back into the clicked word keeps just that word.
        s.extend(screen, p(0, 8), DEFAULT_WORD_DELIMITERS);
        assert_eq!(s.text(screen), "beta");
        s.extend(screen, p(1, 2), DEFAULT_WORD_DELIMITERS);
        assert_eq!(s.text(screen), "beta gamma\ndelta");
    }

    #[test]
    fn dragging_extends_by_lines() {
        let mut t = Terminal::new(10, 3, 10);
        t.feed(b"one\r\ntwo\r\nthree");
        let screen = t.screen();
        let mut s = Selection::line(screen, p(1, 1));
        s.extend(screen, p(2, 0), DEFAULT_WORD_DELIMITERS);
        assert_eq!(s.text(screen), "two\nthree");
        s.extend(screen, p(0, 5), DEFAULT_WORD_DELIMITERS);
        assert_eq!(s.text(screen), "one\ntwo");
    }

    #[test]
    fn selection_follows_scrolled_output() {
        let mut t = Terminal::new(10, 3, 10);
        t.feed(b"one\r\ntwo\r\n");
        let mut s = Selection::word(t.screen(), p(1, 0), DEFAULT_WORD_DELIMITERS).unwrap();
        let before = live(&s, t.screen());
        let scrolled = t.screen().grid().scrolled;
        t.feed(b"x\r\ny\r\n");
        let delta = (t.screen().grid().scrolled - scrolled) as isize;
        assert_eq!(delta, 2);
        assert!(s.follow_output(t.screen(), &before, FollowSteps::new(&[], 0, delta as u64)));
        assert_eq!(s.text(t.screen()), "two");
        assert_eq!(s.range().0.line, -1);
    }

    #[test]
    fn selection_is_dropped_when_its_text_changes() {
        let mut t = Terminal::new(10, 3, 10);
        t.feed(b"one\r\ntwo");
        let mut s = Selection::word(t.screen(), p(1, 0), DEFAULT_WORD_DELIMITERS).unwrap();
        let before = live(&s, t.screen());
        t.feed(b"\rTWO");
        assert!(!s.follow_output(t.screen(), &before, FollowSteps::new(&[], 0, 0)));
        // Output elsewhere keeps it.
        let mut s = Selection::word(t.screen(), p(0, 0), DEFAULT_WORD_DELIMITERS).unwrap();
        let before = live(&s, t.screen());
        t.feed(b"!");
        assert!(s.follow_output(t.screen(), &before, FollowSteps::new(&[], 0, 0)));
    }

    #[test]
    fn selection_is_dropped_when_it_leaves_the_history() {
        let mut t = Terminal::new(10, 2, 1);
        t.feed(b"one\r\n");
        let mut s = Selection::word(t.screen(), p(0, 0), DEFAULT_WORD_DELIMITERS).unwrap();
        let before = live(&s, t.screen());
        t.feed(b"a\r\nb\r\nc\r\n");
        assert!(!s.follow_output(t.screen(), &before, FollowSteps::new(&[], 0, 3)));
    }

    #[test]
    fn a_line_in_the_history_spans_its_width() {
        let mut t = Terminal::new(6, 1, 10);
        t.feed(b"ab\r\ncd");
        assert_eq!(line_bounds(t.screen(), p(-1, 1)), (p(-1, 0), p(-1, 5)));
    }

    #[test]
    fn a_line_never_extends_past_the_screen() {
        let mut t = Terminal::new(3, 2, 0);
        t.feed(b"abcdef");
        // The bottom row is full and marked as wrapped by the next print.
        t.feed(b"g");
        let (_, end) = line_bounds(t.screen(), p(0, 0));
        assert!(t.screen().row_at(end.line).is_some());
    }

    #[test]
    fn wide_characters_at_a_wrap_are_copied_without_a_gap() {
        let mut t = Terminal::new(5, 2, 0);
        t.feed("abcd中e".as_bytes());
        let selection = Selection::line(t.screen(), Point { line: 0, col: 0 });
        assert_eq!(selection.text(t.screen()), "abcd中e");
    }

    #[test]
    fn clusters_are_copied_whole() {
        let mut t = Terminal::new(20, 1, 10);
        t.feed("ca\u{301}fe\u{301} 🇻🇳!".as_bytes());
        let mut s = Selection::new(p(0, 0));
        s.update(p(0, 10));
        assert_eq!(s.text(t.screen()), "ca\u{301}fe\u{301} 🇻🇳!");
    }

    #[test]
    fn block_selection() {
        let mut t = Terminal::new(10, 3, 10);
        t.feed(b"abcdef\r\nghijkl\r\nmn");
        let s = Selection::block(p(2, 3), p(0, 1));
        assert_eq!(s.text(t.screen()), "bcd\nhij\nn");
        assert!(s.contains(p(1, 2)));
        assert!(!s.contains(p(1, 4)));
        assert!(!s.contains(p(1, 0)));
        // A single cell is still selected.
        assert!(!Selection::block(p(0, 0), p(0, 0)).is_empty());
    }

    #[test]
    fn wide_characters() {
        let mut t = Terminal::new(10, 1, 10);
        t.feed("a中b".as_bytes());
        let mut s = Selection::new(p(0, 0));
        s.update(p(0, 3));
        assert_eq!(s.text(t.screen()), "a中b");
    }

    fn live(s: &Selection, screen: &Screen) -> LiveRows {
        let mut live = LiveRows::default();
        s.live_rows(screen, &mut live);
        live
    }

    /// A screen of rows "row0" to "row5".
    fn rows_terminal() -> Terminal {
        let mut t = Terminal::new(6, 6, 100);
        for row in 0..6 {
            t.feed(format!("\x1b[{};1Hrow{row}", row + 1).as_bytes());
        }
        t
    }

    /// Feeds `output` and follows `s` over it, as the window does after
    /// output: whether the selection is kept.
    fn follow_bytes(t: &mut Terminal, s: &mut Selection, output: &str) -> bool {
        let before = live(s, t.screen());
        let scrolled = t.screen().grid().scrolled;
        t.feed(output.as_bytes());
        let mut moves = Vec::new();
        t.screen_mut().take_region_moves(&mut moves);
        let steps = FollowSteps::new(&moves, scrolled, t.screen().grid().scrolled);
        s.follow_output(t.screen(), &before, steps)
    }

    /// Runs the OSC 2254 command `keys` and follows `s` over it.
    fn follow_region(t: &mut Terminal, s: &mut Selection, keys: &str) -> bool {
        follow_bytes(t, s, &format!("\x1b]2254;{keys}\x1b\\"))
    }

    #[test]
    fn a_selection_outside_a_moved_region_stays() {
        let mut t = rows_terminal();
        // Rows 2 to 4, and the selection is on row 0, row 5 and the history.
        follow_region(&mut t, &mut Selection::new(p(0, 0)), "a=d:i=1:y=3:h=3");
        for row in [0, 5] {
            let mut s = Selection::word(t.screen(), p(row, 1), DEFAULT_WORD_DELIMITERS).unwrap();
            assert!(follow_region(&mut t, &mut s, "a=s:i=1:d=20"));
            assert_eq!(s.range().0.line, row);
            assert_eq!(s.text(t.screen()), format!("row{row}"));
            follow_region(&mut t, &mut Selection::new(p(0, 0)), "a=s:i=1:d=-20");
        }
    }

    #[test]
    fn a_selection_inside_a_moved_region_moves_with_it() {
        let mut t = rows_terminal();
        follow_region(&mut t, &mut Selection::new(p(0, 0)), "a=d:i=1:y=3:h=3");
        let mut s = Selection::word(t.screen(), p(3, 1), DEFAULT_WORD_DELIMITERS).unwrap();
        // Up one row.
        assert!(follow_region(&mut t, &mut s, "a=s:i=1:d=20"));
        assert_eq!(s.range(), (p(2, 0), p(2, 3)));
        assert_eq!(s.text(t.screen()), "row3");
        // And back down.
        assert!(follow_region(&mut t, &mut s, "a=s:i=1:d=-20"));
        assert_eq!(s.range(), (p(3, 0), p(3, 3)));
    }

    #[test]
    fn a_selection_in_a_region_that_came_with_the_output_is_dropped_when_the_output_changes_its_text()
     {
        let mut t = rows_terminal();
        let mut s = Selection::word(t.screen(), p(3, 1), DEFAULT_WORD_DELIMITERS).unwrap();
        // One read defines the region, scrolls it and writes over row 3.
        assert!(!follow_bytes(
            &mut t,
            &mut s,
            "\x1b]2254;a=d:i=1:y=3:h=3\x1b\\\x1b]2254;a=s:i=1:d=20\x1b\\\x1b[3;1HXXXX"
        ));
    }

    #[test]
    fn a_selection_in_a_moved_region_is_dropped_when_output_changes_its_text() {
        let mut t = rows_terminal();
        follow_region(&mut t, &mut Selection::new(p(0, 0)), "a=d:i=1:y=3:h=3");
        // Up one row, then a program rewrites the cells the text went to.
        let mut s = Selection::word(t.screen(), p(3, 1), DEFAULT_WORD_DELIMITERS).unwrap();
        assert!(!follow_bytes(
            &mut t,
            &mut s,
            "\x1b]2254;a=s:i=1:d=20\x1b\\\x1b[3;1HXYZ"
        ));
        // Text written elsewhere in the rows of the region doesn't matter
        // to a selection that moved unchanged.
        let mut t = rows_terminal();
        follow_region(&mut t, &mut Selection::new(p(0, 0)), "a=d:i=1:y=3:h=3");
        let mut s = Selection::word(t.screen(), p(3, 1), DEFAULT_WORD_DELIMITERS).unwrap();
        assert!(follow_bytes(
            &mut t,
            &mut s,
            "\x1b]2254;a=s:i=1:d=20\x1b\\\x1b[4;1HXYZ"
        ));
        assert_eq!(s.text(t.screen()), "row3");
    }

    #[test]
    fn a_selection_moves_along_a_horizontal_region() {
        let mut t = Terminal::new(8, 2, 100);
        t.feed(b"abcdefgh");
        // Columns 2 to 7 of the first row.
        t.feed(b"\x1b]2254;a=d:i=1:o=h:x=3:w=6:y=1:h=1\x1b\\");
        let mut s = Selection::span(p(0, 4), p(0, 5), Unit::Fixed);
        assert!(follow_region(&mut t, &mut s, "a=s:i=1:d=20"));
        assert_eq!(s.text(t.screen()), "ef");
        assert_eq!(s.range(), (p(0, 2), p(0, 3)));
        // A selection that is only partly in the region is not followed.
        let mut s = Selection::span(p(0, 0), p(0, 3), Unit::Fixed);
        assert!(!follow_region(&mut t, &mut s, "a=s:i=1:d=10"));
    }

    #[test]
    fn a_selection_moved_partly_out_of_a_region_is_cut() {
        let mut t = rows_terminal();
        follow_region(&mut t, &mut Selection::new(p(0, 0)), "a=d:i=1:y=3:h=3");
        // Rows 2 and 3: the text of row 2 goes out at the top.
        let mut s = Selection::span(p(2, 0), p(3, 5), Unit::Fixed);
        assert!(follow_region(&mut t, &mut s, "a=s:i=1:d=20"));
        assert_eq!(s.range(), (p(2, 0), p(2, 5)));
        assert_eq!(s.text(t.screen()), "row3");
        // The text of the last row goes out at the bottom when moving down.
        let mut s = Selection::span(p(3, 0), p(4, 5), Unit::Fixed);
        assert!(follow_region(&mut t, &mut s, "a=s:i=1:d=-20"));
        assert_eq!(s.range(), (p(4, 0), p(4, 5)));
    }

    #[test]
    fn a_selection_moved_wholly_out_of_a_region_is_dropped() {
        let mut t = rows_terminal();
        follow_region(&mut t, &mut Selection::new(p(0, 0)), "a=d:i=1:y=3:h=3");
        let mut s = Selection::word(t.screen(), p(2, 1), DEFAULT_WORD_DELIMITERS).unwrap();
        assert!(!follow_region(&mut t, &mut s, "a=s:i=1:d=20"));
    }

    #[test]
    fn a_selection_partly_in_a_region_is_dropped() {
        let mut t = rows_terminal();
        follow_region(&mut t, &mut Selection::new(p(0, 0)), "a=d:i=1:y=3:h=3");
        // From a row above to a row of the region.
        let mut s = Selection::span(p(1, 0), p(3, 2), Unit::Fixed);
        assert!(!follow_region(&mut t, &mut s, "a=s:i=1:d=20"));
        // The text of a region that is narrower than the screen.
        let mut t = rows_terminal();
        follow_region(
            &mut t,
            &mut Selection::new(p(0, 0)),
            "a=d:i=1:x=2:w=3:y=3:h=3",
        );
        let mut s = Selection::span(p(3, 0), p(3, 3), Unit::Fixed);
        assert!(!follow_region(&mut t, &mut s, "a=s:i=1:d=20"));
        let mut s = Selection::span(p(3, 1), p(3, 3), Unit::Fixed);
        assert!(follow_region(&mut t, &mut s, "a=s:i=1:d=20"));
        assert_eq!(s.range(), (p(2, 1), p(2, 3)));
        // A block is cut to the lines that stay, keeping its columns.
        let mut s = Selection::block(p(2, 1), p(3, 2));
        assert!(follow_region(&mut t, &mut s, "a=s:i=1:d=20"));
        assert_eq!(s.range(), (p(2, 1), p(2, 2)));
    }

    #[test]
    fn a_selection_stays_on_the_rows_below_a_region_that_uses_the_scrollback() {
        let mut t = rows_terminal();
        follow_region(&mut t, &mut Selection::new(p(0, 0)), "a=d:i=1:h=3:k=1");
        // The rows of the region go into the history, and the selection
        // in the rows after it keeps its text, not its distance to the top.
        let mut s = Selection::word(t.screen(), p(4, 1), DEFAULT_WORD_DELIMITERS).unwrap();
        assert!(follow_region(&mut t, &mut s, "a=s:i=1:d=40"));
        assert_eq!(s.range().0.line, 4);
        assert_eq!(s.text(t.screen()), "row4");
        // What is in the region goes with the history.
        let mut s = Selection::word(t.screen(), p(0, 1), DEFAULT_WORD_DELIMITERS).unwrap();
        assert!(follow_region(&mut t, &mut s, "a=s:i=1:d=-20"));
        assert_eq!(s.range().0.line, 1);
        assert_eq!(s.text(t.screen()), "row2");
    }
}
