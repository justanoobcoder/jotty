//! Files and directories marked in the text (Ctrl+right click or drag),
//! to drag them out together. Points are screen lines, as for the
//! selection: marks follow their text as output scrolls it.

use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::selection::{self, LiveRows, Point};
use crate::terminal::Screen;
use crate::terminal::scroll_region::FollowSteps;

/// A marked name: the cells it covers and the file it was resolved to
/// when it was marked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMark {
    pub start: Point,
    pub end: Point,
    pub path: PathBuf,
}

/// The marks of a window, in order and without overlaps.
#[derive(Debug, Default)]
pub struct FileMarks {
    marks: Vec<FileMark>,
}

impl FileMarks {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.marks.len()
    }

    pub fn clear(&mut self) {
        self.marks.clear();
    }

    /// The mark covering `point`.
    #[must_use]
    pub fn at(&self, point: Point) -> Option<&FileMark> {
        let after = self.marks.partition_point(|m| m.start <= point);
        let mark = self.marks.get(after.checked_sub(1)?)?;
        (mark.end >= point).then_some(mark)
    }

    /// Marks `mark`, or unmarks it if it is marked.
    pub fn toggle(&mut self, mark: FileMark) {
        match self
            .marks
            .iter()
            .position(|m| m.start == mark.start && m.end == mark.end)
        {
            Some(i) => {
                self.marks.remove(i);
            }
            None => self.add(mark),
        }
    }

    /// Unmarks the mark covering `point`, if there is one.
    pub fn remove_at(&mut self, point: Point) -> bool {
        let after = self.marks.partition_point(|m| m.start <= point);
        match after.checked_sub(1) {
            Some(i) if self.marks[i].end >= point => {
                self.marks.remove(i);
                true
            }
            _ => false,
        }
    }

    /// Marks `mark`, unless it overlaps a mark already there.
    pub fn add(&mut self, mark: FileMark) {
        let i = self.marks.partition_point(|m| m.start < mark.start);
        let overlaps_before = i > 0 && self.marks[i - 1].end >= mark.start;
        let overlaps_after = self.marks.get(i).is_some_and(|m| m.start <= mark.end);
        if !overlaps_before && !overlaps_after {
            self.marks.insert(i, mark);
        }
    }

    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.marks.iter().map(|m| m.path.as_path())
    }

    /// What to know of the text of the marks before output, to tell after
    /// it which marks' text changed, written to `rows` (whose buffers are
    /// reused).
    pub fn live_rows(&self, screen: &Screen, rows: &mut MarkRows) {
        rows.live.clear();
        rows.spans.clear();
        // The marks are in order, so a row they share is taken once.
        for mark in &self.marks {
            let span = rows.live.push_span(screen, mark.start, mark.end);
            rows.spans.push(span);
        }
    }

    /// Updates the marks after output, given the `live_rows` from before it
    /// and the `steps` the text took (see [`selection::follow_span_in`]).
    /// Marks follow their text; a mark whose text changed, was cut by a
    /// region or scrolled out of the history is dropped.
    pub fn follow_output(&mut self, screen: &Screen, before: &MarkRows, steps: FollowSteps<'_>) {
        // Marks come with their rows, in order.
        let mut spans = before.spans.iter();
        self.marks.retain_mut(|mark| {
            let Some(span) = spans.next() else {
                return false;
            };
            let Some((start, end)) = selection::follow_span_in(
                screen,
                (mark.start, mark.end),
                &before.live,
                span.clone(),
                steps.clone(),
            ) else {
                return false;
            };
            (mark.start, mark.end) = (start, end);
            true
        });
    }
}

/// What to know of the text of the marks before output, see
/// [`FileMarks::live_rows`]: the rows of all of them, and which are each
/// mark's.
#[derive(Debug, Default)]
pub struct MarkRows {
    live: LiveRows,
    spans: Vec<Range<usize>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::Terminal;

    fn p(line: isize, col: usize) -> Point {
        Point { line, col }
    }

    fn mark(start: Point, end: Point, path: &str) -> FileMark {
        FileMark {
            start,
            end,
            path: PathBuf::from(path),
        }
    }

    #[test]
    fn toggling_marks_and_unmarks() {
        let mut marks = FileMarks::default();
        marks.toggle(mark(p(0, 4), p(0, 6), "b"));
        marks.toggle(mark(p(0, 0), p(0, 2), "a"));
        assert_eq!(
            marks.paths().collect::<Vec<_>>(),
            [Path::new("a"), Path::new("b")]
        );
        marks.toggle(mark(p(0, 0), p(0, 2), "a"));
        assert_eq!(marks.paths().collect::<Vec<_>>(), [Path::new("b")]);
    }

    #[test]
    fn removes_the_mark_at_a_point() {
        let mut marks = FileMarks::default();
        marks.add(mark(p(0, 2), p(0, 4), "a"));
        assert!(!marks.remove_at(p(0, 5)));
        assert!(marks.remove_at(p(0, 3)));
        assert!(marks.is_empty());
    }

    #[test]
    fn overlapping_marks_are_not_added() {
        let mut marks = FileMarks::default();
        marks.add(mark(p(0, 4), p(0, 8), "b"));
        marks.add(mark(p(0, 2), p(0, 4), "x"));
        marks.add(mark(p(0, 8), p(1, 0), "y"));
        marks.add(mark(p(0, 0), p(0, 3), "a"));
        assert_eq!(
            marks.paths().collect::<Vec<_>>(),
            [Path::new("a"), Path::new("b")]
        );
    }

    #[test]
    fn finds_the_mark_at_a_point() {
        let mut marks = FileMarks::default();
        marks.add(mark(p(0, 2), p(0, 4), "a"));
        marks.add(mark(p(0, 8), p(1, 1), "b"));
        let at = |point| marks.at(point).map(|m| m.path.clone());
        assert_eq!(at(p(0, 1)), None);
        assert_eq!(at(p(0, 2)), Some(PathBuf::from("a")));
        assert_eq!(at(p(0, 4)), Some(PathBuf::from("a")));
        assert_eq!(at(p(0, 5)), None);
        assert_eq!(at(p(1, 0)), Some(PathBuf::from("b")));
        assert_eq!(at(p(1, 2)), None);
    }

    #[test]
    fn marks_follow_scrolled_output_and_drop_changed_text() {
        let mut t = Terminal::new(10, 3, 10);
        t.feed(b"a.rs b.rs\r\nc.rs\r\n");
        let mut marks = FileMarks::default();
        marks.add(mark(p(0, 0), p(0, 3), "a"));
        marks.add(mark(p(0, 5), p(0, 8), "b"));
        marks.add(mark(p(1, 0), p(1, 3), "c"));
        let scroll = |t: &mut Terminal, marks: &mut FileMarks, bytes: &[u8]| {
            let mut before = MarkRows::default();
            marks.live_rows(t.screen(), &mut before);
            let scrolled_before = t.screen().grid().scrolled;
            t.feed(bytes);
            let mut moves = Vec::new();
            t.screen_mut().take_region_moves(&mut moves);
            let steps = FollowSteps::new(&moves, scrolled_before, t.screen().grid().scrolled);
            marks.follow_output(t.screen(), &before, steps);
        };
        // Two new lines scroll the first row into the history.
        scroll(&mut t, &mut marks, b"x\r\ny");
        assert_eq!(marks.len(), 3);
        assert_eq!(
            marks.at(p(-1, 0)).map(|m| m.path.clone()),
            Some(PathBuf::from("a"))
        );
        assert_eq!(
            marks.at(p(0, 0)).map(|m| m.path.clone()),
            Some(PathBuf::from("c"))
        );
        // Rewriting the row of `c.rs` drops its mark only.
        scroll(&mut t, &mut marks, b"\x1b[1;1Hzzzz");
        assert_eq!(
            marks.paths().collect::<Vec<_>>(),
            [Path::new("a"), Path::new("b")]
        );
    }

    #[test]
    fn marks_follow_the_cells_regions_move() {
        let mut t = Terminal::new(10, 6, 10);
        t.feed(b"\x1b[2;1Ha.rs\x1b[3;1Hb.rs\x1b[4;1Hc.rs");
        let mut marks = FileMarks::default();
        marks.add(mark(p(1, 0), p(1, 3), "a"));
        marks.add(mark(p(2, 0), p(2, 3), "b"));
        marks.add(mark(p(3, 0), p(3, 3), "c"));
        let feed = |t: &mut Terminal, marks: &mut FileMarks, bytes: &[u8]| {
            let mut before = MarkRows::default();
            marks.live_rows(t.screen(), &mut before);
            let scrolled = t.screen().grid().scrolled;
            t.feed(bytes);
            let mut moves = Vec::new();
            t.screen_mut().take_region_moves(&mut moves);
            let steps = FollowSteps::new(&moves, scrolled, t.screen().grid().scrolled);
            marks.follow_output(t.screen(), &before, steps);
        };
        // A region on rows 3 and 4 scrolls up a row: the text of `b` goes
        // out of its rectangle and is gone, `c` moves up with the rest.
        feed(&mut t, &mut marks, b"\x1b]2254;a=d:i=1:y=3:h=2\x1b\\");
        feed(&mut t, &mut marks, b"\x1b]2254;a=s:i=1:d=20\x1b\\");
        assert_eq!(
            marks.at(p(2, 0)).map(|m| m.path.clone()),
            Some(PathBuf::from("c"))
        );
        assert_eq!(
            marks.paths().collect::<Vec<_>>(),
            [Path::new("a"), Path::new("c")]
        );
        // Rewriting the moved cells drops the mark.
        feed(&mut t, &mut marks, b"\x1b[3;1Hzzzz");
        assert_eq!(marks.paths().collect::<Vec<_>>(), [Path::new("a")]);
    }

    #[test]
    fn marks_sharing_a_row_take_it_once_and_follow_it_together() {
        let mut t = Terminal::new(10, 3, 10);
        t.feed(b"a.rs b.rs\r\nc.rs");
        let mut marks = FileMarks::default();
        marks.add(mark(p(0, 0), p(0, 3), "a"));
        marks.add(mark(p(0, 5), p(0, 8), "b"));
        marks.add(mark(p(1, 0), p(1, 3), "c"));
        let mut before = MarkRows::default();
        marks.live_rows(t.screen(), &mut before);
        // Two rows for three marks, the first two of which have the first.
        assert_eq!(before.spans, vec![0..1, 0..1, 1..2]);
        // Changing the shared row drops both of its marks, not the other.
        t.feed(b"\x1b[1;1Hzzzz");
        let steps = FollowSteps::new(&[], 0, 0);
        marks.follow_output(t.screen(), &before, steps);
        assert_eq!(marks.paths().collect::<Vec<_>>(), [Path::new("c")]);
        // The buffers are reused for what comes next.
        marks.live_rows(t.screen(), &mut before);
        assert_eq!(before.spans, vec![0..1]);
    }
}
