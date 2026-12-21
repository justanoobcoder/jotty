//! kitty's smooth scrolling protocol, OSC 2254: `OSC 2254 ; key=value:key=value
//! ST`. A program designates rectangles of the screen as scroll regions and
//! scrolls them by pixels. The terminal moves the cells of a region by whole
//! rows (columns) and tells the renderer how far to shift the drawing, the
//! rest of a row; the rows that moved out stay in the region, up to its
//! capacity, and come back when they move in again. See
//! <https://sw.kovidgoyal.net/kitty/smooth-scrolling-protocol/>.
//!
//! The renderer draws a region's rectangle shifted by [`ScrollRegion::offset`]
//! pixels (down or right when positive), clipped to the rectangle, plus the
//! partially visible row at its edge from [`Screen::scroll_region_edge`]
//! (above the rectangle for a positive offset, below it for a negative one).
//! While the view is scrolled back into the history, or by pixels, the regions
//! are drawn unshifted, as their rectangles are in screen coordinates. Images
//! with [`Placement::region`](super::graphics::Placement::region) set move with that region and are clipped to its
//! rectangle.

use std::collections::VecDeque;
use std::ops::RangeInclusive;
use std::{mem, slice};

use super::Screen;
use super::graphics::{Kept, KeptSet, RegionWindow};
use super::grid::{Cell, Flags};

/// How many regions can be defined at a time.
pub(super) const MAX_REGIONS: usize = 4;
/// The range of positions (`P`).
const MAX_POSITION: i64 = 2_147_483_647;
/// Scrolling by more pixels than this is the same as scrolling by this.
const MAX_SCROLL: i64 = 1 << 40;

/// A rectangle of the screen, in cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub col: usize,
    pub row: usize,
    pub cols: usize,
    pub rows: usize,
}

impl Rect {
    fn contains_row(&self, row: usize) -> bool {
        (self.row..self.row + self.rows).contains(&row)
    }

    fn contains(&self, col: usize, row: usize) -> bool {
        (self.col..self.col + self.cols).contains(&col) && self.contains_row(row)
    }

    fn intersects(&self, other: &Rect) -> bool {
        self.col < other.col + other.cols
            && other.col < self.col + self.cols
            && self.row < other.row + other.rows
            && other.row < self.row + self.rows
    }
}

/// Text that a region moved: the cells of a rectangle went by whole lines
/// (rows, or columns for a horizontal region). Text that would leave the
/// rectangle is gone, what is outside it stays. A region that uses the
/// scrollback also moves what is in the history above it, and the lines
/// that go in and out of the history change [`Grid::scrolled`](super::grid::Grid::scrolled).
///
/// Lines are screen lines (0 is the top row of the screen, negative lines
/// are in the history) as of just before the move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionMove {
    /// The grid's `scrolled` just before the move.
    pub scrolled: u64,
    /// The grid's `scrolled` just after it.
    pub scrolled_after: u64,
    /// The lines of the rectangle, for a region that uses the scrollback
    /// from the oldest line of the history.
    pub lines: RangeInclusive<isize>,
    /// The columns of the rectangle.
    pub cols: RangeInclusive<usize>,
    /// How many lines the cells went down (up when negative).
    pub down: isize,
    /// How many columns the cells went right (left when negative).
    pub right: isize,
}

impl RegionMove {
    /// Whether the cell at `line` and `col` was moved.
    #[must_use]
    pub fn contains(&self, line: isize, col: usize) -> bool {
        self.lines.contains(&line) && self.cols.contains(&col)
    }

    /// Where the cell at `line` and `col` goes, kept in the rectangle: a
    /// position whose text went out of it stays at its edge.
    #[must_use]
    pub fn land(&self, line: isize, col: usize) -> (isize, usize) {
        let (first, last) = (*self.lines.start(), *self.lines.end());
        let (left, right) = (*self.cols.start(), *self.cols.end());
        (
            line.saturating_add(self.down).clamp(first, last),
            col.saturating_add_signed(self.right).clamp(left, right),
        )
    }
}

/// One step in following text over the output of a read: the screen
/// scrolled, or a region moved cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Follow<'a> {
    /// This many rows scrolled into the history (out of it when negative):
    /// the lines of everything go up by that much.
    Scroll(isize),
    /// A region moved cells. Its own change of `scrolled` is part of it.
    Move(&'a RegionMove),
}

/// The steps from `scrolled` before output to `scrolled` after it, with the
/// `moves` the regions made in between, in order. Without any, it is the one
/// scroll by the difference.
#[derive(Debug, Clone)]
pub struct FollowSteps<'a> {
    moves: slice::Iter<'a, RegionMove>,
    /// The `scrolled` the steps so far lead to.
    at: u64,
    end: u64,
    /// The move that comes after the scroll just returned.
    next: Option<&'a RegionMove>,
    done: bool,
}

impl<'a> FollowSteps<'a> {
    /// The steps over `moves`, from a grid with `scrolled` rows scrolled
    /// off to one with `end`.
    #[must_use]
    pub fn new(moves: &'a [RegionMove], scrolled: u64, end: u64) -> Self {
        FollowSteps {
            moves: moves.iter(),
            at: scrolled,
            end,
            next: None,
            done: false,
        }
    }
}

impl<'a> Iterator for FollowSteps<'a> {
    type Item = Follow<'a>;

    fn next(&mut self) -> Option<Follow<'a>> {
        if let Some(mv) = self.next.take() {
            self.at = mv.scrolled_after;
            return Some(Follow::Move(mv));
        }
        if self.done {
            return None;
        }
        let (target, next) = match self.moves.next() {
            Some(mv) => (mv.scrolled, Some(mv)),
            None => {
                self.done = true;
                (self.end, None)
            }
        };
        self.next = next;
        let by = target.wrapping_sub(self.at) as isize;
        self.at = target;
        if by != 0 {
            Some(Follow::Scroll(by))
        } else {
            self.next()
        }
    }
}

/// The direction a region scrolls in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation {
    Vertical,
    Horizontal,
}

/// One smooth scroll region: its rectangle, how far it is scrolled and the
/// rows kept on its sides. A line is a row of the rectangle, or a column
/// for a horizontal region.
#[derive(Debug, Clone)]
pub struct ScrollRegion {
    id: u32,
    rect: Rect,
    orientation: Orientation,
    /// How many lines are kept on each side, at most the region's lines.
    capacity: usize,
    /// The rows that leave at the top go into the scrollback.
    scrollback: bool,
    /// The position in pixels, `p` in the protocol.
    position: i64,
    /// The row of the content in the first line of the rectangle, `s`.
    line: i64,
    /// The offset in pixels, less than a cell.
    offset: i64,
    /// Lines kept before the rectangle, the nearest last.
    before: VecDeque<Vec<Cell>>,
    /// Lines kept after the rectangle, the nearest first.
    after: VecDeque<Vec<Cell>>,
    /// Rows in the scrollback that came from the region (scrollback
    /// regions keep nothing in `before`).
    pulled: usize,
}

impl ScrollRegion {
    #[must_use]
    pub fn id(&self) -> u32 {
        self.id
    }

    #[must_use]
    pub fn rect(&self) -> Rect {
        self.rect
    }

    #[must_use]
    pub fn orientation(&self) -> Orientation {
        self.orientation
    }

    /// Whether the region may move cells on screen line `line`: the lines
    /// of its rectangle, and for a region that uses the scrollback, all
    /// those above its bottom.
    #[must_use]
    pub fn reaches(&self, line: isize) -> bool {
        let bottom = (self.rect.row + self.rect.rows) as isize;
        line < bottom && (self.scrollback || line >= self.rect.row as isize)
    }

    /// How far the cells are drawn from their place, in pixels: down (right)
    /// when positive, up (left) when negative. Less than a cell.
    #[must_use]
    pub fn offset(&self) -> i64 {
        self.offset
    }

    /// The cells of the lines kept on both sides.
    pub(super) fn kept_cells(&self) -> impl Iterator<Item = &Cell> {
        self.before.iter().chain(&self.after).flatten()
    }

    /// The cells of the lines kept on both sides, to change.
    pub(super) fn kept_cells_mut(&mut self) -> impl Iterator<Item = &mut Cell> {
        self.before.iter_mut().chain(&mut self.after).flatten()
    }

    /// Keeps `leaving`, lines that left at the end, in front of those kept
    /// after the region, up to the capacity.
    fn keep_after(&mut self, leaving: Vec<Vec<Cell>>) {
        for line in leaving.into_iter().rev() {
            self.after.push_front(line);
        }
        self.after.truncate(self.capacity);
    }

    /// How many lines the region has: rows, or columns when horizontal.
    fn len(&self) -> usize {
        match self.orientation {
            Orientation::Vertical => self.rect.rows,
            Orientation::Horizontal => self.rect.cols,
        }
    }

    /// How many cells a line has.
    fn line_width(&self) -> usize {
        match self.orientation {
            Orientation::Vertical => self.rect.cols,
            Orientation::Horizontal => self.rect.rows,
        }
    }

    fn horizontal(&self) -> bool {
        self.orientation == Orientation::Horizontal
    }

    /// Scrolls by `target`, with cells `unit` pixels wide (high). Returns
    /// by how many lines the cells move towards the start.
    fn advance(&mut self, target: Target, unit: i64) -> i64 {
        match target {
            Target::By(d) => {
                let m = self.offset - d;
                let n = if d > 0 && m < 0 {
                    (-m + unit - 1) / unit
                } else if d < 0 && m > 0 {
                    -((m + unit - 1) / unit)
                } else {
                    0
                };
                self.offset = m + n * unit;
                self.position = (self.position + d).clamp(-MAX_POSITION, MAX_POSITION);
                self.line = self.line.saturating_add(n);
                n
            }
            Target::To(to) => {
                let ceil = -(-to).div_euclid(unit);
                let floor = to.div_euclid(unit);
                let line = match to.cmp(&self.position) {
                    std::cmp::Ordering::Greater => ceil,
                    std::cmp::Ordering::Less => floor,
                    std::cmp::Ordering::Equal if self.line >= ceil => ceil,
                    std::cmp::Ordering::Equal => floor,
                };
                let n = line.saturating_sub(self.line);
                self.offset = line * unit - to;
                self.position = to;
                self.line = line;
                n
            }
        }
    }
}

/// What a complete OSC 2254 sequence asks for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Define(Definition),
    Scroll {
        id: u32,
        target: Target,
    },
    /// Remove the region with this id, or all.
    Remove(Option<u32>),
    Query(Query),
}

#[derive(Debug, PartialEq, Eq)]
struct Definition {
    id: u32,
    /// Zero based.
    col: usize,
    row: usize,
    /// Zero reaches the edge of the screen.
    cols: usize,
    rows: usize,
    orientation: Orientation,
    capacity: usize,
    private: bool,
    position: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    By(i64),
    To(i64),
}

#[derive(Debug, PartialEq, Eq)]
enum Query {
    /// Asks for the support and the maximum number of regions.
    Support,
    Region(u32),
    /// The reply to a feature query, which needs nothing from the state.
    Features(String),
}

/// An integer: digits with an optional minus sign.
fn int(value: &[u8]) -> Option<i64> {
    let digits = value.strip_prefix(b"-").unwrap_or(value);
    if digits.is_empty() || digits.len() > 18 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(value).ok()?.parse().ok()
}

/// Whether `value` is valid for `key`.
fn valid(key: u8, value: &[u8]) -> bool {
    match key {
        b'a' => matches!(value, [b'd' | b's' | b'r' | b'q']),
        b'i' => int(value).is_some_and(|n| (1..=i64::from(u32::MAX)).contains(&n)),
        b'x' | b'y' | b'k' => int(value).is_some_and(|n| n >= 1),
        b'w' | b'h' => int(value).is_some_and(|n| n >= 0),
        b'o' => matches!(value, [b'v' | b'h']),
        b'p' => matches!(value, [b'0' | b'1']),
        b'd' => int(value).is_some(),
        b'P' => int(value).is_some_and(|n| n.abs() <= MAX_POSITION),
        b'e' => matches!(value, [c] if c.is_ascii_alphabetic()),
        _ => false,
    }
}

/// Whether the terminal supports `key` with `value` for `action`, which
/// is already known to be valid.
fn supported(action: u8, key: u8) -> bool {
    match action {
        b'd' => matches!(key, b'x' | b'y' | b'w' | b'h' | b'o' | b'k' | b'p' | b'P'),
        b's' => matches!(key, b'd' | b'P'),
        _ => false,
    }
}

/// Whether `value` is the default of `key` for `action`.
fn is_default(action: u8, key: u8, value: &[u8]) -> bool {
    match key {
        b'x' | b'y' | b'k' => int(value) == Some(1),
        b'w' | b'h' | b'd' => int(value) == Some(0),
        b'o' => value == b"v",
        b'p' => value == b"0",
        b'P' => action == b'd' && int(value) == Some(0),
        _ => false,
    }
}

/// Splits `key=value:key=value` into pairs, if every part is one.
fn pairs(params: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    params
        .split(|&b| b == b':')
        .map(|part| match part {
            [key, b'=', value @ ..] => Some((*key, value)),
            _ => None,
        })
        .collect()
}

/// Reads an OSC 2254 command. Malformed ones, with an unknown key or an
/// invalid value, are `None`.
fn parse(params: &[u8]) -> Option<Command> {
    let pairs = pairs(params)?;
    // A key given twice takes its last value.
    let get = |key: u8| pairs.iter().rev().find(|(k, _)| *k == key).map(|&(_, v)| v);
    let action = match get(b'a')? {
        [a] => *a,
        _ => return None,
    };
    if action == b'q'
        && let Some(queried) = get(b'e')
    {
        return feature_query(&pairs, queried);
    }
    for &(key, value) in &pairs {
        let ok = if key == b'i' && action == b'q' {
            int(value).is_some_and(|n| (0..=i64::from(u32::MAX)).contains(&n))
        } else {
            valid(key, value)
        };
        if !ok {
            return None;
        }
    }
    let number = |key: u8, default: i64| get(key).and_then(int).unwrap_or(default);
    let id = get(b'i').and_then(int).map(|n| n as u32);
    match action {
        b'd' => {
            let orientation = if get(b'o') == Some(b"h") {
                Orientation::Horizontal
            } else {
                Orientation::Vertical
            };
            Some(Command::Define(Definition {
                id: id?,
                col: number(b'x', 1) as usize - 1,
                row: number(b'y', 1) as usize - 1,
                cols: number(b'w', 0) as usize,
                rows: number(b'h', 0) as usize,
                orientation,
                capacity: number(b'k', 1) as usize,
                private: get(b'p') == Some(b"1"),
                position: number(b'P', 0),
            }))
        }
        b's' => {
            let target = match get(b'P').and_then(int) {
                Some(position) => Target::To(position),
                None => Target::By(number(b'd', 0).clamp(-MAX_SCROLL, MAX_SCROLL)),
            };
            Some(Command::Scroll { id: id?, target })
        }
        b'r' => Some(Command::Remove(id)),
        _ => Some(Command::Query(match id {
            Some(id) if id > 0 => Query::Region(id),
            _ => Query::Support,
        })),
    }
}

/// The reply to a feature query for `queried`: `e` if the action is
/// supported, then each key of the query with a supported non-default value.
fn feature_query(pairs: &[(u8, &[u8])], queried: &[u8]) -> Option<Command> {
    let [action] = *queried else {
        return None;
    };
    if !valid(b'e', queried) {
        return None;
    }
    let mut reply = String::from("a=q");
    if matches!(action, b'd' | b's' | b'r' | b'q') {
        reply.push_str(":e=");
        reply.push(action as char);
        for (i, &(key, value)) in pairs.iter().enumerate() {
            // A key given twice takes its last value.
            if pairs[i + 1..].iter().any(|&(k, _)| k == key) {
                continue;
            }
            if supported(action, key) && valid(key, value) && !is_default(action, key, value) {
                reply.push_str(&format!(
                    ":{}={}",
                    key as char,
                    String::from_utf8_lossy(value)
                ));
            }
        }
    }
    Some(Command::Query(Query::Features(reply)))
}

/// The cell drawn under the pointer, which is in `cell` unshifted, at
/// pixel `(x, y)` of the grid, for cells of `size` pixels. `y` counts from
/// the top of the view's first row, without the pixel scroll. A region's
/// rows are rows of the screen, which the view shows `display_offset` rows
/// lower while it is scrolled back, as the renderer draws them; the cells
/// in it are drawn moved by its offset, and at the partially visible line
/// at its edge the cell is the one at the edge of the rectangle.
#[must_use]
pub fn drawn_cell(
    regions: &[ScrollRegion],
    cell: (usize, usize),
    (x, y): (f64, f64),
    size: (f64, f64),
    display_offset: usize,
) -> (usize, usize) {
    let (col, row) = cell;
    let Some(line) = row.checked_sub(display_offset) else {
        return cell;
    };
    let Some(region) = regions.iter().find(|r| r.rect.contains(col, line)) else {
        return cell;
    };
    let rect = region.rect;
    let offset = region.offset as f64;
    let clamp = |at: f64, first: usize, count: usize| {
        (at.floor().max(first as f64) as usize).min(first + count - 1)
    };
    match region.orientation {
        Orientation::Vertical => (
            col,
            clamp((y - offset) / size.1, rect.row + display_offset, rect.rows),
        ),
        Orientation::Horizontal => (clamp((x - offset) / size.0, rect.col, rect.cols), row),
    }
}

impl Screen {
    /// Handles `OSC 2254 ; params ST`.
    pub(super) fn scroll_region_osc(&mut self, params: &[u8], bell_terminated: bool) {
        match parse(params) {
            Some(Command::Define(definition)) => self.define_scroll_region(definition),
            Some(Command::Scroll { id, target }) => self.scroll_region(id, target),
            Some(Command::Remove(Some(id))) => {
                if let Some(index) = self.scroll_region_index(id) {
                    self.drop_scroll_region(index);
                }
            }
            Some(Command::Remove(None)) => self.remove_scroll_regions(),
            Some(Command::Query(query)) => {
                let body = match query {
                    Query::Support => format!("a=q:n={MAX_REGIONS}"),
                    Query::Region(id) => self.scroll_region_report(id),
                    Query::Features(reply) => reply,
                };
                let end = if bell_terminated { "\x07" } else { "\x1b\\" };
                let reply = format!("\x1b]2254;{body}{end}");
                self.responses.extend_from_slice(reply.as_bytes());
            }
            None => {}
        }
    }

    /// The reply to a query for region `id`.
    fn scroll_region_report(&self, id: u32) -> String {
        let Some(region) = self.scroll_regions.iter().find(|r| r.id == id) else {
            return format!("a=q:i={id}");
        };
        let before = if region.scrollback {
            region.pulled.min(self.grid().history.len())
        } else {
            region.before.len()
        };
        format!(
            "a=q:i={id}:P={}:r={}:b={before}:f={}",
            region.position,
            region.offset,
            region.after.len()
        )
    }

    /// The regions, in the order they were defined. See the module
    /// documentation for how to draw them.
    #[must_use]
    pub fn scroll_regions(&self) -> &[ScrollRegion] {
        &self.scroll_regions
    }

    /// The cells of the partially visible line at the edge of `region`: the
    /// kept line before the rectangle when its offset is positive, the one
    /// after it when negative. `None` when there is none, which is blank.
    /// A row from the scrollback may have fewer cells than the width: the
    /// missing ones are blank. A line is a row of the rectangle's width, or
    /// a column of its height for a horizontal region.
    #[must_use]
    pub fn scroll_region_edge<'a>(&'a self, region: &'a ScrollRegion) -> Option<&'a [Cell]> {
        if region.offset > 0 {
            if region.scrollback {
                if region.pulled == 0 {
                    return None;
                }
                return self
                    .grid()
                    .history
                    .iter()
                    .next_back()
                    .map(|row| row.cells());
            }
            region.before.back().map(Vec::as_slice)
        } else if region.offset < 0 {
            region.after.front().map(Vec::as_slice)
        } else {
            None
        }
    }

    /// Replaces `into` with the moves regions made since the last call, in
    /// order, for what follows the text. Both vectors keep their capacity.
    pub fn take_region_moves(&mut self, into: &mut Vec<RegionMove>) {
        into.clear();
        mem::swap(into, &mut self.region_moves);
    }

    /// Notes that the cells in `lines` and `cols` went `down` lines and
    /// `right` columns, with the grid's `scrolled` at `scrolled` before and
    /// where it is now after.
    fn log_region_move(
        &mut self,
        lines: RangeInclusive<isize>,
        cols: RangeInclusive<usize>,
        (down, right): (isize, isize),
        scrolled: u64,
    ) {
        let scrolled_after = self.grid().scrolled;
        self.region_moves.push(RegionMove {
            scrolled,
            scrolled_after,
            lines,
            cols,
            down,
            right,
        });
    }

    /// Removes all regions, as a reset or a switch between the screens does.
    pub fn remove_scroll_regions(&mut self) {
        while !self.scroll_regions.is_empty() {
            self.drop_scroll_region(self.scroll_regions.len() - 1);
        }
    }

    /// The screen is about to be resized to `cols` × `rows`: the regions
    /// that still fit stay, without what they kept, which the rows moving
    /// or reflowing make stale; the others are removed. A region that uses
    /// the scrollback must stay as wide as the screen.
    pub(super) fn fit_scroll_regions(&mut self, cols: usize, rows: usize) {
        for index in (0..self.scroll_regions.len()).rev() {
            let region = &self.scroll_regions[index];
            let r = region.rect;
            let fits = r.col + r.cols <= cols
                && r.row + r.rows <= rows
                && (!region.scrollback || r.cols == cols);
            if fits {
                self.discard_scroll_region(index);
            } else {
                self.drop_scroll_region(index);
            }
        }
    }

    /// The cells change from `old` to `new` pixels: the offset and the
    /// position of the regions scale along, as the line they are at stays.
    pub(super) fn rescale_scroll_regions(&mut self, old: (u32, u32), new: (u32, u32)) {
        for region in &mut self.scroll_regions {
            let (old, new) = match region.orientation {
                Orientation::Vertical => (old.1, new.1),
                Orientation::Horizontal => (old.0, new.0),
            };
            if old == new {
                continue;
            }
            let (old, new) = (i64::from(old.max(1)), i64::from(new.max(1)));
            let offset = (region.offset as f64 * new as f64 / old as f64).round() as i64;
            region.offset = offset.clamp(1 - new, new - 1);
            // A position out of the range was cut, and stays so.
            if region.position.abs() < MAX_POSITION {
                region.position = region
                    .line
                    .saturating_mul(new)
                    .saturating_sub(region.offset)
                    .clamp(-MAX_POSITION, MAX_POSITION);
            }
        }
        self.dirty = true;
    }

    fn scroll_region_index(&self, id: u32) -> Option<usize> {
        self.scroll_regions.iter().position(|r| r.id == id)
    }

    /// The size of a cell along the direction `region` scrolls in.
    fn scroll_unit(&self, orientation: Orientation) -> i64 {
        let size = match orientation {
            Orientation::Vertical => self.cell_size.1,
            Orientation::Horizontal => self.cell_size.0,
        };
        i64::from(size.max(1))
    }

    fn define_scroll_region(&mut self, d: Definition) {
        let unit = self.scroll_unit(d.orientation);
        if d.position % unit != 0 || d.col >= self.cols || d.row >= self.rows {
            return;
        }
        let cols = if d.cols == 0 {
            self.cols - d.col
        } else {
            d.cols
        };
        let rows = if d.rows == 0 {
            self.rows - d.row
        } else {
            d.rows
        };
        if cols > self.cols - d.col || rows > self.rows - d.row {
            return;
        }
        let rect = Rect {
            col: d.col,
            row: d.row,
            cols,
            rows,
        };
        let existing = self.scroll_region_index(d.id);
        if existing.is_none() && self.scroll_regions.len() >= MAX_REGIONS {
            return;
        }
        if self
            .scroll_regions
            .iter()
            .any(|r| r.id != d.id && r.rect.intersects(&rect))
        {
            return;
        }
        if let Some(index) = existing {
            self.drop_scroll_region(index);
        }
        let horizontal = d.orientation == Orientation::Horizontal;
        let len = if horizontal { cols } else { rows };
        let scrollback = !horizontal
            && !self.alt_active
            && !d.private
            && (rect.col, rect.row, rect.cols) == (0, 0, self.cols);
        self.scroll_regions.push(ScrollRegion {
            id: d.id,
            rect,
            orientation: d.orientation,
            capacity: d.capacity.min(len),
            scrollback,
            position: d.position,
            line: d.position / unit,
            offset: 0,
            before: VecDeque::new(),
            after: VecDeque::new(),
            pulled: 0,
        });
        self.dirty = true;
    }

    fn scroll_region(&mut self, id: u32, target: Target) {
        let Some(index) = self.scroll_region_index(id) else {
            return;
        };
        let unit = self.scroll_unit(self.scroll_regions[index].orientation);
        let n = self.scroll_regions[index].advance(target, unit);
        if n != 0 {
            let mut region = self.scroll_regions.remove(index);
            self.shift_region(&mut region, n);
            self.scroll_regions.insert(index, region);
        }
        self.dirty = true;
    }

    /// The rectangle of `region` for moving images.
    fn region_window(&self, region: &ScrollRegion) -> RegionWindow {
        let line = self.top_line();
        let r = region.rect;
        let (along, across) = if region.horizontal() {
            (
                (r.col as i64)..((r.col + r.cols) as i64),
                (line + r.row as i64)..(line + (r.row + r.rows) as i64),
            )
        } else {
            (
                (line + r.row as i64)..(line + (r.row + r.rows) as i64),
                (r.col as i64)..((r.col + r.cols) as i64),
            )
        };
        let kept = along.start - region.before.len() as i64..along.end + region.after.len() as i64;
        RegionWindow {
            horizontal: region.horizontal(),
            along,
            across,
            kept,
        }
    }

    /// Where the rectangles of the regions are, to tell the images they
    /// keep on their sides.
    pub(super) fn kept_images(&self) -> KeptSet {
        let mut kept = KeptSet::default();
        for r in &self.scroll_regions {
            let window = self.region_window(r);
            kept.push(Kept {
                region: r.id,
                horizontal: window.horizontal,
                start: window.along.start,
                end: window.along.end,
            });
        }
        kept
    }

    /// Deletes the images kept after `region`, which uses the scrollback,
    /// that are past the rows it keeps.
    fn settle_scrollback_images(&mut self, region: &ScrollRegion) {
        if self.graphics().placements().is_empty() {
            return;
        }
        let window = self.region_window(region);
        self.graphics_mut()
            .settle_scrollback_region(region.id, &window);
    }

    /// Makes the newest image placed move with the region it lies in, if
    /// any, as it would at the region's next scroll. Regions that use the
    /// scrollback leave their images with the rows.
    pub(super) fn adopt_new_placement(&mut self) {
        for index in 0..self.scroll_regions.len() {
            let region = &self.scroll_regions[index];
            if region.scrollback {
                continue;
            }
            let (id, window) = (region.id, self.region_window(region));
            self.graphics_mut().adopt_newest(id, &window);
        }
    }

    /// Frees the images that moved with `region` from it.
    fn release_region_images(&mut self, region: &ScrollRegion) {
        if self.graphics().placements().is_empty() {
            return;
        }
        let window = self.region_window(region);
        self.graphics_mut().release_region(region.id, &window);
    }

    /// Removes region `index`: its kept lines are gone and it is drawn
    /// unshifted.
    fn drop_scroll_region(&mut self, index: usize) {
        let region = self.scroll_regions.remove(index);
        self.release_region_images(&region);
        self.dirty = true;
    }

    /// Discards the lines kept on the sides of region `index` and draws it
    /// unshifted, leaving its position as it is.
    fn discard_scroll_region(&mut self, index: usize) {
        let mut region = self.scroll_regions.remove(index);
        self.release_region_images(&region);
        region.before.clear();
        region.after.clear();
        region.pulled = 0;
        region.offset = 0;
        self.scroll_regions.insert(index, region);
        self.dirty = true;
    }

    /// The lines of the screen in `rows` are scrolled or have lines
    /// inserted or deleted, or the whole screen is erased: regions that
    /// intersect them discard what they kept. With `into_history`, the
    /// lines scroll `n` rows off the top of the screen, into the
    /// scrollback, which regions at the top take along as rows of their own.
    pub(super) fn scroll_regions_moved(
        &mut self,
        rows: RangeInclusive<usize>,
        into_history: Option<usize>,
    ) {
        let unit = self.scroll_unit(Orientation::Vertical);
        for index in (0..self.scroll_regions.len()).rev() {
            let region = &mut self.scroll_regions[index];
            let (first, last) = (region.rect.row, region.rect.row + region.rect.rows - 1);
            if last < *rows.start() || first > *rows.end() {
                continue;
            }
            match into_history {
                Some(n) if region.scrollback && last <= *rows.end() => {
                    // As if the region had scrolled by `n` rows.
                    region.pulled = (region.pulled + n).min(self.primary.max_history);
                    region.after.clear();
                    region.position =
                        (region.position + n as i64 * unit).clamp(-MAX_POSITION, MAX_POSITION);
                    region.line = region.line.saturating_add(n as i64);
                    region.offset = region.offset.max(0);
                    self.dirty = true;
                    // The images of the rows kept after it go with them.
                    let region = self.scroll_regions.remove(index);
                    self.settle_scrollback_images(&region);
                    self.scroll_regions.insert(index, region);
                }
                _ => self.discard_scroll_region(index),
            }
        }
    }

    /// After the screen scrolled rows into the history: the images of
    /// regions that use the scrollback that went into it move with the rows
    /// alone.
    pub(super) fn settle_scrollback_regions(&mut self) {
        if self.graphics().placements().is_empty() {
            return;
        }
        for index in 0..self.scroll_regions.len() {
            if self.scroll_regions[index].scrollback {
                let region = self.scroll_regions.remove(index);
                self.settle_scrollback_images(&region);
                self.scroll_regions.insert(index, region);
            }
        }
    }

    /// The scrollback is cleared (ED 3): regions that use it discard what
    /// they kept, the others don't depend on it.
    pub(super) fn scroll_regions_history_cleared(&mut self) {
        for index in (0..self.scroll_regions.len()).rev() {
            if self.scroll_regions[index].scrollback {
                self.discard_scroll_region(index);
            }
        }
    }

    /// Characters are inserted or deleted in `row`: horizontal regions in
    /// it discard what they kept.
    pub(super) fn scroll_regions_edited(&mut self, row: usize) {
        for index in (0..self.scroll_regions.len()).rev() {
            let region = &self.scroll_regions[index];
            if region.horizontal() && region.rect.contains_row(row) {
                self.discard_scroll_region(index);
            }
        }
    }

    // ---- Moving cells ---------------------------------------------------

    /// Line `i` of `region`.
    fn read_line(&self, region: &ScrollRegion, i: usize) -> Vec<Cell> {
        let mut line = Vec::with_capacity(region.line_width());
        self.read_line_into(region, i, &mut line);
        line
    }

    /// Replaces the contents of `line` with line `i` of `region`.
    fn read_line_into(&self, region: &ScrollRegion, i: usize, line: &mut Vec<Cell>) {
        let r = region.rect;
        let rows = &self.grid().rows;
        line.clear();
        match region.orientation {
            Orientation::Vertical => {
                line.extend_from_slice(&rows[r.row + i].cells()[r.col..r.col + r.cols]);
            }
            Orientation::Horizontal => {
                line.extend((r.row..r.row + r.rows).map(|row| rows[row].cells()[r.col + i]));
            }
        }
    }

    fn write_line(&mut self, region: &ScrollRegion, i: usize, cells: &[Cell]) {
        let r = region.rect;
        let rows = &mut self.grid_mut().rows;
        match region.orientation {
            Orientation::Vertical => rows[r.row + i]
                .cells_in(r.col..r.col + r.cols)
                .copy_from_slice(cells),
            Orientation::Horizontal => {
                for (cell, row) in cells.iter().zip(r.row..r.row + r.rows) {
                    *rows[row].cell_mut(r.col + i) = *cell;
                }
            }
        }
    }

    /// Sets every cell of line `i` of `region` to `cell`.
    fn fill_line(&mut self, region: &ScrollRegion, i: usize, cell: Cell) {
        let r = region.rect;
        let rows = &mut self.grid_mut().rows;
        match region.orientation {
            Orientation::Vertical => rows[r.row + i].cells_in(r.col..r.col + r.cols).fill(cell),
            Orientation::Horizontal => {
                for row in r.row..r.row + r.rows {
                    *rows[row].cell_mut(r.col + i) = cell;
                }
            }
        }
    }

    /// Blanks the wide characters that cross the left and right edges of
    /// `rect`, which moving its cells would tear apart.
    fn remove_crossing_wide_chars(&mut self, rect: Rect) {
        let blank = Cell::blank(&self.cursor.template);
        let last = rect.col + rect.cols - 1;
        let cols = self.cols;
        let rows = &mut self.grid_mut().rows;
        for row in rows.range_mut(rect.row..rect.row + rect.rows) {
            // Only whole characters: a half that is already alone, left by an
            // earlier scroll, stays, and so does what is next to it.
            if rect.col > 0
                && row.cells()[rect.col].flags.contains(Flags::WIDE_SPACER)
                && row.cells()[rect.col - 1].flags.contains(Flags::WIDE)
            {
                *row.cell_mut(rect.col - 1) = blank;
                *row.cell_mut(rect.col) = blank;
            }
            if last + 1 < cols
                && row.cells()[last].flags.contains(Flags::WIDE)
                && row.cells()[last + 1].flags.contains(Flags::WIDE_SPACER)
            {
                *row.cell_mut(last) = blank;
                *row.cell_mut(last + 1) = blank;
            }
        }
    }

    /// Moves the cells of `region` by `n` lines towards its start (towards
    /// its end when negative), and what is kept on its sides along.
    fn shift_region(&mut self, region: &mut ScrollRegion, n: i64) {
        let len = region.len();
        let up = n > 0;
        if region.scrollback {
            region.pulled = region.pulled.min(self.primary.history.len());
        }
        // The lines that can move in before only blank ones do.
        let source = match (up, region.scrollback) {
            (true, _) => region.after.len(),
            (false, true) => region.pulled,
            (false, false) => region.before.len(),
        };
        // The lines that move out go to the other side, which keeps the
        // last ones up to its capacity (a scrollback takes all of its).
        let receiving = if up && region.scrollback {
            0
        } else {
            region.capacity
        };
        let reach = (len + source + receiving) as u64;
        let mut remaining = n.unsigned_abs().min(reach) as usize;
        self.remove_crossing_wide_chars(region.rect);
        while remaining > 0 {
            let m = remaining.min(len);
            if region.scrollback {
                self.shift_scrollback_region(region, m, up);
            } else {
                self.shift_lines(region, m, up);
            }
            remaining -= m;
        }
        if n.unsigned_abs() > reach {
            // Everything that was kept passed through, and blank lines
            // after it, more than the other side keeps: nothing is left on
            // either side.
            region.before.clear();
            region.after.clear();
        }
        if region.scrollback {
            region.pulled = region.pulled.min(self.primary.history.len());
            self.settle_scrollback_images(region);
        } else {
            let window = self.region_window(region);
            // Images can be taller than the window, so they move the whole
            // way; the bound only keeps line arithmetic from overflowing.
            const FAR: i64 = 1 << 42;
            self.graphics_mut()
                .scroll_region(region.id, &window, n.clamp(-FAR, FAR));
        }
        self.last_printed = None;
        self.cluster_start = None;
        self.dirty = true;
    }

    /// Moves the lines of `region` by `m`, at most its lines, up when `up`.
    fn shift_lines(&mut self, region: &mut ScrollRegion, m: usize, up: bool) {
        let len = region.len();
        let blank = Cell::blank(&self.cursor.template);
        let scrolled = self.grid().scrolled;
        let r = region.rect;
        let by = if up { -(m as isize) } else { m as isize };
        self.log_region_move(
            (r.row as isize)..=((r.row + r.rows - 1) as isize),
            r.col..=(r.col + r.cols - 1),
            match region.orientation {
                Orientation::Vertical => (by, 0),
                Orientation::Horizontal => (0, by),
            },
            scrolled,
        );
        // The lines the other side drops to stay within its capacity hold
        // the ones that leave, rather than new allocations.
        let mut spare: Vec<Vec<Cell>> = Vec::new();
        if up {
            while region.before.len() + m > region.capacity
                && let Some(line) = region.before.pop_front()
            {
                spare.push(line);
            }
            for i in 0..m {
                let mut line = spare.pop().unwrap_or_default();
                self.read_line_into(region, i, &mut line);
                region.before.push_back(line);
            }
            let mut line = spare.pop().unwrap_or_default();
            for i in 0..len - m {
                self.read_line_into(region, i + m, &mut line);
                self.write_line(region, i, &line);
            }
            for i in 0..m {
                match region.after.pop_front() {
                    Some(line) => self.write_line(region, len - m + i, &line),
                    None => self.fill_line(region, len - m + i, blank),
                }
            }
            while region.before.len() > region.capacity {
                region.before.pop_front();
            }
        } else {
            while region.after.len() + m > region.capacity
                && let Some(line) = region.after.pop_back()
            {
                spare.push(line);
            }
            for i in (len - m..len).rev() {
                let mut line = spare.pop().unwrap_or_default();
                self.read_line_into(region, i, &mut line);
                region.after.push_front(line);
            }
            let mut line = spare.pop().unwrap_or_default();
            for i in (m..len).rev() {
                self.read_line_into(region, i - m, &mut line);
                self.write_line(region, i, &line);
            }
            for i in (0..m).rev() {
                match region.before.pop_back() {
                    Some(line) => self.write_line(region, i, &line),
                    None => self.fill_line(region, i, blank),
                }
            }
            region.after.truncate(region.capacity);
        }
    }

    /// Runs `scroll` with the scrolling region set to the rows up to
    /// `bottom`, then restores the margins.
    fn scroll_within(&mut self, bottom: usize, scroll: impl FnOnce(&mut Self)) {
        let margins = (self.scroll_top, self.scroll_bottom);
        (self.scroll_top, self.scroll_bottom) = (0, bottom);
        scroll(self);
        (self.scroll_top, self.scroll_bottom) = margins;
    }

    /// Like `shift_lines` for a region at the top of the main screen, as
    /// wide as it, whose rows go into the scrollback. The images of rows
    /// that leave it at the bottom stay with the region, kept after it with
    /// the rows, up to its capacity.
    fn shift_scrollback_region(&mut self, region: &mut ScrollRegion, m: usize, up: bool) {
        let len = region.len();
        let bottom = len - 1;
        let template = self.cursor.template;
        let start = self.grid().scrolled;
        let width = self.cols;
        if up {
            let top = self.top_line();
            self.scroll_within(bottom, |screen| screen.scroll_up(m));
            // What is in the history goes up with the rows, what is below
            // the region stays.
            self.log_region_move(
                isize::MIN..=bottom as isize,
                0..=width - 1,
                (-(m as isize), 0),
                start,
            );
            // The rows kept after the region keep their lines, which
            // scrolling the screen moved.
            let scrolled = self.top_line() - top;
            let beyond = top + len as i64 + scrolled;
            self.graphics_mut().shift_kept(region.id, beyond, -scrolled);
            region.pulled = (region.pulled + m).min(self.primary.max_history);
            for i in 0..m {
                if let Some(line) = region.after.pop_front() {
                    self.write_line(region, len - m + i, &line);
                }
            }
            return;
        }
        let leaving: Vec<_> = (len - m..len).map(|i| self.read_line(region, i)).collect();
        let (mut pulls, mut blanks) = (0, 0);
        for _ in 0..m {
            if region.pulled > 0 {
                let line = self.top_line();
                // The row at the bottom of the region leaves it, with its images.
                let leaving_line = line + bottom as i64;
                self.graphics_mut().tag_tops(region.id, leaving_line);
                // `pulled` is at most the history's rows.
                if self.grid_mut().scroll_down_from_history(bottom, &template) {
                    region.pulled -= 1;
                    // The rows below the region stay on the screen, the
                    // kept ones keep their lines.
                    self.graphics_mut()
                        .shift_outside(leaving_line + 1, -1, region.id);
                    self.move_prompt_end(0, bottom, 1);
                    // The view keeps its lines: the history is a row shorter.
                    self.display_offset = self.display_offset.saturating_sub(1);
                    self.clamp_view();
                    pulls += 1;
                    continue;
                }
                region.pulled = 0;
            }
            if blanks == 0 && pulls > 0 {
                self.log_pulls(bottom, pulls, start);
            }
            blanks += 1;
            let leaving_line = self.top_line() + bottom as i64;
            self.graphics_mut().keep_leaving(region.id, leaving_line);
            self.scroll_within(bottom, |screen| screen.scroll_down(1));
        }
        if blanks > 0 {
            // The history stayed as it was: only the rows moved.
            let scrolled = self.grid().scrolled;
            self.log_region_move(0..=bottom as isize, 0..=width - 1, (blanks, 0), scrolled);
        } else if pulls > 0 {
            self.log_pulls(bottom, pulls, start);
        }
        region.keep_after(leaving);
    }

    /// Notes that `pulls` rows came back from the history into a region
    /// ending at row `bottom`, taking along what is in the history and the
    /// rows of the region, and that the grid's `scrolled` was `start`.
    fn log_pulls(&mut self, bottom: usize, pulls: isize, start: u64) {
        let width = self.cols;
        self.log_region_move(
            isize::MIN..=bottom as isize,
            0..=width - 1,
            (pulls, 0),
            start,
        );
    }
}
