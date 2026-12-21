//! The kitty graphics protocol: images that programs transmit in APC
//! sequences (`ESC _ G … ESC \`) and place on the grid.
//!
//! Each screen buffer has its own [`Graphics`]: the images, and the
//! placements that show them at a cell. A placement's row is counted in
//! rows since the grid was created (the grid's `scrolled` count plus the
//! screen row), so placements scroll into the history with the text.
//! Virtual placements (`U=1`) are not drawn at a position; cells holding
//! [`PLACEHOLDER`] show parts of them instead.

use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::grid::{Cell, Color};
use super::icon::{self, PngError};
use super::scroll_region::MAX_REGIONS;
use super::sixel;
use crate::color::Rgb;

/// U+10EEEE: a cell showing part of an image through a virtual placement.
/// Combining diacritics after it give the image row and column.
pub const PLACEHOLDER: char = '\u{10EEEE}';

/// The diacritics that encode numbers in placeholder cells: the n-th one
/// stands for n.
#[rustfmt::skip]
const DIACRITICS: [char; 297] = [
    '\u{0305}', '\u{030D}', '\u{030E}', '\u{0310}', '\u{0312}', '\u{033D}', '\u{033E}', '\u{033F}',
    '\u{0346}', '\u{034A}', '\u{034B}', '\u{034C}', '\u{0350}', '\u{0351}', '\u{0352}', '\u{0357}',
    '\u{035B}', '\u{0363}', '\u{0364}', '\u{0365}', '\u{0366}', '\u{0367}', '\u{0368}', '\u{0369}',
    '\u{036A}', '\u{036B}', '\u{036C}', '\u{036D}', '\u{036E}', '\u{036F}', '\u{0483}', '\u{0484}',
    '\u{0485}', '\u{0486}', '\u{0487}', '\u{0592}', '\u{0593}', '\u{0594}', '\u{0595}', '\u{0597}',
    '\u{0598}', '\u{0599}', '\u{059C}', '\u{059D}', '\u{059E}', '\u{059F}', '\u{05A0}', '\u{05A1}',
    '\u{05A8}', '\u{05A9}', '\u{05AB}', '\u{05AC}', '\u{05AF}', '\u{05C4}', '\u{0610}', '\u{0611}',
    '\u{0612}', '\u{0613}', '\u{0614}', '\u{0615}', '\u{0616}', '\u{0617}', '\u{0657}', '\u{0658}',
    '\u{0659}', '\u{065A}', '\u{065B}', '\u{065D}', '\u{065E}', '\u{06D6}', '\u{06D7}', '\u{06D8}',
    '\u{06D9}', '\u{06DA}', '\u{06DB}', '\u{06DC}', '\u{06DF}', '\u{06E0}', '\u{06E1}', '\u{06E2}',
    '\u{06E4}', '\u{06E7}', '\u{06E8}', '\u{06EB}', '\u{06EC}', '\u{0730}', '\u{0732}', '\u{0733}',
    '\u{0735}', '\u{0736}', '\u{073A}', '\u{073D}', '\u{073F}', '\u{0740}', '\u{0741}', '\u{0743}',
    '\u{0745}', '\u{0747}', '\u{0749}', '\u{074A}', '\u{07EB}', '\u{07EC}', '\u{07ED}', '\u{07EE}',
    '\u{07EF}', '\u{07F0}', '\u{07F1}', '\u{07F3}', '\u{0816}', '\u{0817}', '\u{0818}', '\u{0819}',
    '\u{081B}', '\u{081C}', '\u{081D}', '\u{081E}', '\u{081F}', '\u{0820}', '\u{0821}', '\u{0822}',
    '\u{0823}', '\u{0825}', '\u{0826}', '\u{0827}', '\u{0829}', '\u{082A}', '\u{082B}', '\u{082C}',
    '\u{082D}', '\u{0951}', '\u{0953}', '\u{0954}', '\u{0F82}', '\u{0F83}', '\u{0F86}', '\u{0F87}',
    '\u{135D}', '\u{135E}', '\u{135F}', '\u{17DD}', '\u{193A}', '\u{1A17}', '\u{1A75}', '\u{1A76}',
    '\u{1A77}', '\u{1A78}', '\u{1A79}', '\u{1A7A}', '\u{1A7B}', '\u{1A7C}', '\u{1B6B}', '\u{1B6D}',
    '\u{1B6E}', '\u{1B6F}', '\u{1B70}', '\u{1B71}', '\u{1B72}', '\u{1B73}', '\u{1CD0}', '\u{1CD1}',
    '\u{1CD2}', '\u{1CDA}', '\u{1CDB}', '\u{1CE0}', '\u{1DC0}', '\u{1DC1}', '\u{1DC3}', '\u{1DC4}',
    '\u{1DC5}', '\u{1DC6}', '\u{1DC7}', '\u{1DC8}', '\u{1DC9}', '\u{1DCB}', '\u{1DCC}', '\u{1DD1}',
    '\u{1DD2}', '\u{1DD3}', '\u{1DD4}', '\u{1DD5}', '\u{1DD6}', '\u{1DD7}', '\u{1DD8}', '\u{1DD9}',
    '\u{1DDA}', '\u{1DDB}', '\u{1DDC}', '\u{1DDD}', '\u{1DDE}', '\u{1DDF}', '\u{1DE0}', '\u{1DE1}',
    '\u{1DE2}', '\u{1DE3}', '\u{1DE4}', '\u{1DE5}', '\u{1DE6}', '\u{1DFE}', '\u{20D0}', '\u{20D1}',
    '\u{20D4}', '\u{20D5}', '\u{20D6}', '\u{20D7}', '\u{20DB}', '\u{20DC}', '\u{20E1}', '\u{20E7}',
    '\u{20E9}', '\u{20F0}', '\u{2CEF}', '\u{2CF0}', '\u{2CF1}', '\u{2DE0}', '\u{2DE1}', '\u{2DE2}',
    '\u{2DE3}', '\u{2DE4}', '\u{2DE5}', '\u{2DE6}', '\u{2DE7}', '\u{2DE8}', '\u{2DE9}', '\u{2DEA}',
    '\u{2DEB}', '\u{2DEC}', '\u{2DED}', '\u{2DEE}', '\u{2DEF}', '\u{2DF0}', '\u{2DF1}', '\u{2DF2}',
    '\u{2DF3}', '\u{2DF4}', '\u{2DF5}', '\u{2DF6}', '\u{2DF7}', '\u{2DF8}', '\u{2DF9}', '\u{2DFA}',
    '\u{2DFB}', '\u{2DFC}', '\u{2DFD}', '\u{2DFE}', '\u{2DFF}', '\u{A66F}', '\u{A67C}', '\u{A67D}',
    '\u{A6F0}', '\u{A6F1}', '\u{A8E0}', '\u{A8E1}', '\u{A8E2}', '\u{A8E3}', '\u{A8E4}', '\u{A8E5}',
    '\u{A8E6}', '\u{A8E7}', '\u{A8E8}', '\u{A8E9}', '\u{A8EA}', '\u{A8EB}', '\u{A8EC}', '\u{A8ED}',
    '\u{A8EE}', '\u{A8EF}', '\u{A8F0}', '\u{A8F1}', '\u{AAB0}', '\u{AAB2}', '\u{AAB3}', '\u{AAB7}',
    '\u{AAB8}', '\u{AABE}', '\u{AABF}', '\u{AAC1}', '\u{FE20}', '\u{FE21}', '\u{FE22}', '\u{FE23}',
    '\u{FE24}', '\u{FE25}', '\u{FE26}', '\u{10A0F}', '\u{10A38}', '\u{1D185}', '\u{1D186}', '\u{1D187}',
    '\u{1D188}', '\u{1D189}', '\u{1D1AA}', '\u{1D1AB}', '\u{1D1AC}', '\u{1D1AD}', '\u{1D242}', '\u{1D243}',
    '\u{1D244}',
];

/// The largest image accepted, in pixels per side.
const MAX_SIDE: u32 = 10_000;
/// How much image data a screen keeps before evicting the oldest images.
/// A single image may not be larger.
const QUOTA: usize = 320 << 20;
/// The largest transmitted or decompressed data accepted: an image the
/// size of the quota.
const MAX_DATA: usize = QUOTA;
/// How many images and placements a screen keeps; past that the oldest
/// go, so that floods of tiny ones can't slow every frame and scroll.
const MAX_IMAGES: usize = 1024;
const MAX_PLACEMENTS: usize = 4096;

/// Identifies an image across both screens and its retransmissions, so the
/// renderer can cache it.
static NEXT_UID: AtomicU64 = AtomicU64::new(1);

/// An image a program transmitted with the kitty graphics protocol.
pub struct Image {
    pub uid: u64,
    /// The id the program refers to it by; 0 for an anonymous image.
    pub id: u32,
    /// The number (`I`) it was transmitted with, if any.
    pub number: u32,
    pub width: u32,
    pub height: u32,
    /// RGBA, not premultiplied.
    pub pixels: Vec<u8>,
}

/// Where an image is shown: a real placement on the grid, or a virtual
/// one that placeholder cells refer to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    /// The image's uid.
    pub image: u64,
    /// The placement id (`p`); 0 when the program gave none.
    id: u32,
    /// The top row, in rows since the grid was created.
    pub line: i64,
    pub col: usize,
    /// Pixel offset within the first cell (`X`, `Y`).
    pub offset: (u32, u32),
    /// The part of the image shown: x, y, width, height in pixels.
    pub source: [u32; 4],
    /// Columns and rows to scale the image to (`c`, `r`); 0 keeps the
    /// source size.
    pub cols: u32,
    pub rows: u32,
    pub z: i32,
    pub is_virtual: bool,
    /// A sixel image, which text written over it erases.
    pub sixel: bool,
    /// The id of the smooth scroll region (OSC 2254) the placement moves
    /// with, 0 when it moves with none. The renderer clips the placement
    /// to the region's rectangle.
    pub region: u32,
}

impl Placement {
    /// The size the image is drawn at, in pixels, with cells of `cell`
    /// pixels: scaled to the columns and rows given, keeping the aspect
    /// ratio when only one of them is.
    #[must_use]
    pub fn pixel_size(&self, (cw, ch): (u32, u32)) -> (f32, f32) {
        let [_, _, sw, sh] = self.source.map(|v| v as f32);
        let (dx, dy) = (self.offset.0 as f32, self.offset.1 as f32);
        let width = (self.cols as f32 * cw as f32 - dx).max(1.0);
        let height = (self.rows as f32 * ch as f32 - dy).max(1.0);
        match (self.cols, self.rows) {
            (0, 0) => (sw, sh),
            (0, _) => (height * sw / sh.max(1.0), height),
            (_, 0) => (width, width * sh / sw.max(1.0)),
            _ => (width, height),
        }
    }

    /// The columns and rows the placement covers with cells of `cell`
    /// pixels.
    #[must_use]
    pub fn size_in_cells(&self, cell: (u32, u32)) -> (u32, u32) {
        let (w, h) = self.pixel_size(cell);
        let span = |given: u32, pixels: f32, offset: u32, size: u32| match given {
            0 => ((pixels + offset as f32) / size.max(1) as f32).ceil() as u32,
            n => n,
        };
        (
            span(self.cols, w, self.offset.0, cell.0).max(1),
            span(self.rows, h, self.offset.1, cell.1).max(1),
        )
    }

    /// The lines and columns the placement covers, as the range along
    /// the scroll direction of a region and the one across it.
    fn extent(&self, horizontal: bool, cell: (u32, u32)) -> (Range<i64>, Range<i64>) {
        let lines = self.lines(cell);
        let columns = self.col as i64..(self.col + self.size_in_cells(cell).0 as usize) as i64;
        if horizontal {
            (columns, lines)
        } else {
            (lines, columns)
        }
    }

    fn covers(&self, (line, col): (i64, usize), cell: (u32, u32)) -> bool {
        let (cols, rows) = self.size_in_cells(cell);
        (self.line..self.line + i64::from(rows)).contains(&line)
            && (self.col..self.col + cols as usize).contains(&col)
    }

    fn lines(&self, cell: (u32, u32)) -> Range<i64> {
        self.line..self.line + i64::from(self.size_in_cells(cell).1)
    }

    fn columns(&self, cell: (u32, u32)) -> Range<usize> {
        self.col..self.col + self.size_in_cells(cell).0 as usize
    }

    /// The part of a placement drawn at its pixel size that falls in
    /// `lines` × `columns`, if any.
    fn crop(&self, lines: Range<i64>, columns: Range<usize>, (cw, ch): (u32, u32)) -> Option<Self> {
        if lines.is_empty() || columns.is_empty() {
            return None;
        }
        let [x, y, w, h] = self.source;
        let dx = (columns.start - self.col) as u32 * cw;
        let dy = (lines.start - self.line) as u32 * ch;
        let width = (columns.len() as u32 * cw).min(w.checked_sub(dx)?);
        let height = ((lines.end - lines.start) as u32 * ch).min(h.checked_sub(dy)?);
        (width > 0 && height > 0).then_some(Placement {
            line: lines.start,
            col: columns.start,
            source: [x + dx, y + dy, width, height],
            ..*self
        })
    }
}

impl Placement {
    /// Cuts the placement to `lines` × `columns`, keeping the scale of the
    /// image. Returns false when nothing of it is inside.
    fn cut(&mut self, lines: Range<i64>, columns: Range<i64>, cell: (u32, u32)) -> bool {
        // One axis: where the placement starts and how long it is, in pixels
        // of the grid; the cut as cells; the source range; the number of
        // cells it was given (0: derived from the size or the other axis).
        // Returns the first cell, the pixel offset in it, the new source
        // range and the number of cells, 0 when it stays derived.
        fn axis(
            (start, size): (f64, f64),
            cut: &Range<i64>,
            unit: f64,
            (source, source_size): (u32, u32),
            given: u32,
        ) -> Option<(i64, u32, [u32; 2], u32)> {
            let (a, b) = (cut.start as f64 * unit, cut.end as f64 * unit);
            let (p, q) = (start.max(a), (start + size).min(b));
            if q <= p || source_size == 0 {
                return None;
            }
            let scale = f64::from(source_size) / size;
            let skipped = (((p - start) * scale).round() as u32).min(source_size - 1);
            let kept = (((q - p) * scale).round() as u32).clamp(1, source_size - skipped);
            let first = (p / unit).floor() as i64;
            let offset = (p - first as f64 * unit).round() as u32;
            // The end is at a cell edge when the cut made it, or when the
            // number of cells was given.
            let count = if given > 0 || b < start + size - 1e-3 {
                ((q / unit - 1e-6).ceil() as i64 - first).max(1) as u32
            } else {
                0
            };
            Some((first, offset, [source + skipped, kept], count))
        }
        let (width, height) = self.pixel_size(cell);
        let (cw, ch) = (f64::from(cell.0.max(1)), f64::from(cell.1.max(1)));
        let [x, y, w, h] = self.source;
        let left = self.col as f64 * cw + f64::from(self.offset.0);
        let top = self.line as f64 * ch + f64::from(self.offset.1);
        let Some((col, dx, [x, w], cols)) =
            axis((left, f64::from(width)), &columns, cw, (x, w), self.cols)
        else {
            return false;
        };
        let Some((line, dy, [y, h], rows)) =
            axis((top, f64::from(height)), &lines, ch, (y, h), self.rows)
        else {
            return false;
        };
        self.col = col as usize;
        self.line = line;
        self.offset = (dx, dy);
        self.source = [x, y, w, h];
        self.cols = cols;
        self.rows = rows;
        true
    }
}

/// Whether `p` is a sixel placement that reaches into `lines` × `columns`
/// with cells of `cell` pixels.
fn overlaps_sixel(
    p: &Placement,
    lines: &Range<i64>,
    columns: &Range<usize>,
    cell: (u32, u32),
) -> bool {
    // Cheap tests first: this runs for text printed while a sixel image is
    // anywhere in the history.
    if !p.sixel || p.line >= lines.end || p.col >= columns.end {
        return false;
    }
    let (l, c) = (p.lines(cell), p.columns(cell));
    lines.start < l.end && columns.start < c.end
}

/// Cuts `lines` × `columns` out of the sixel placements among
/// `placements`, keeping what is left of each in up to four pieces.
/// Returns whether one was cut away entirely.
fn cut_sixels(
    placements: &mut Vec<Placement>,
    lines: &Range<i64>,
    columns: &Range<usize>,
    cell: (u32, u32),
    out_of_sight: &[Kept],
) -> bool {
    let mut kept = Vec::with_capacity(placements.len() + 3);
    let mut cut = false;
    for p in placements.drain(..) {
        if !overlaps_sixel(&p, lines, columns, cell) || is_kept(&p, out_of_sight, cell) {
            kept.push(p);
            continue;
        }
        let (l, c) = (p.lines(cell), p.columns(cell));
        let hit_lines = l.start.max(lines.start)..l.end.min(lines.end);
        let hit_columns = c.start.max(columns.start)..c.end.min(columns.end);
        let pieces = [
            (l.start..hit_lines.start, c.clone()),
            (hit_lines.end..l.end, c.clone()),
            (hit_lines.clone(), c.start..hit_columns.start),
            (hit_lines.clone(), hit_columns.end..c.end),
        ];
        let before = kept.len();
        kept.extend(
            pieces
                .into_iter()
                .filter_map(|(lines, columns)| p.crop(lines, columns, cell)),
        );
        cut |= kept.len() == before;
    }
    *placements = kept;
    cut
}

/// The pieces that a sixel image placed as `whole` shows with cells of
/// `cell` pixels, given the `pieces` it showed with cells of `old` pixels:
/// the cells that none of them covered stay cut out.
fn recut(
    whole: Placement,
    pieces: &[Placement],
    old: (u32, u32),
    cell: (u32, u32),
) -> Vec<Placement> {
    let (lines, columns) = (whole.lines(old), whole.columns(old));
    let width = columns.len();
    let mut shown = vec![false; width * (lines.end - lines.start) as usize];
    for p in pieces {
        let (l, c) = (p.lines(old), p.columns(old));
        let c = c.start.max(columns.start)..c.end.min(columns.end);
        if c.is_empty() {
            continue;
        }
        let c = c.start - columns.start..c.end - columns.start;
        for line in l.start.max(lines.start)..l.end.min(lines.end) {
            let row = (line - lines.start) as usize * width;
            shown[row + c.start..row + c.end].fill(true);
        }
    }
    // Each run of hidden cells in a row, and the line where the same run
    // started in the rows above: cut as one rectangle, so that a block of
    // text costs a few pieces rather than a few per row.
    let mut kept = vec![whole];
    let mut open: Vec<(Range<usize>, i64)> = Vec::new();
    let mut runs = Vec::new();
    for (line, row) in lines.clone().zip(shown.chunks(width)) {
        runs.clear();
        let mut col = 0;
        while let Some(start) = row[col..].iter().position(|&s| !s).map(|i| col + i) {
            col = row[start..]
                .iter()
                .position(|&s| s)
                .map_or(width, |i| start + i);
            runs.push(columns.start + start..columns.start + col);
        }
        open.retain(|(run, first)| {
            let goes_on = runs.contains(run);
            if !goes_on {
                cut_sixels(&mut kept, &(*first..line), run, cell, &[]);
            }
            goes_on
        });
        for run in &runs {
            if !open.iter().any(|(r, _)| r == run) {
                open.push((run.clone(), line));
            }
        }
    }
    for (run, first) in open {
        cut_sixels(&mut kept, &(first..lines.end), &run, cell, &[]);
    }
    kept
}

/// A parsed command: the keys of the control data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Command {
    action: u8,
    quiet: u8,
    format: u32,
    medium: u8,
    compressed: bool,
    width: u32,
    height: u32,
    size: u32,
    offset: u32,
    id: u32,
    number: u32,
    placement: u32,
    more: bool,
    source: [u32; 4],
    cell_offset: (u32, u32),
    cols: u32,
    rows: u32,
    no_move: bool,
    is_virtual: bool,
    z: i32,
    delete: u8,
}

impl Default for Command {
    fn default() -> Self {
        Command {
            action: b't',
            quiet: 0,
            format: 32,
            medium: b'd',
            compressed: false,
            width: 0,
            height: 0,
            size: 0,
            offset: 0,
            id: 0,
            number: 0,
            placement: 0,
            more: false,
            source: [0; 4],
            cell_offset: (0, 0),
            cols: 0,
            rows: 0,
            no_move: false,
            is_virtual: false,
            z: 0,
            delete: b'a',
        }
    }
}

impl Command {
    /// Parses `key=value` pairs separated by commas. Unknown keys are
    /// ignored; a malformed value rejects the command.
    fn parse(control: &[u8]) -> Result<Command, &'static str> {
        let mut cmd = Command::default();
        let pairs = control.split(|&b| b == b',').filter(|p| !p.is_empty());
        for pair in pairs {
            let [key, b'=', value @ ..] = pair else {
                return Err("expected key=value");
            };
            let value = std::str::from_utf8(value).map_err(|_| "a value is not UTF-8")?;
            let char = || match value.as_bytes() {
                [c] => Ok(*c),
                _ => Err("expected a single character"),
            };
            let num = || value.parse::<u32>().map_err(|_| "expected a number");
            match key {
                b'a' => cmd.action = char()?,
                b'q' => cmd.quiet = num()?.min(2) as u8,
                b'f' => cmd.format = num()?,
                b't' => cmd.medium = char()?,
                b'o' => cmd.compressed = char()? == b'z',
                b's' => cmd.width = num()?,
                b'v' => cmd.height = num()?,
                b'S' => cmd.size = num()?,
                b'O' => cmd.offset = num()?,
                b'i' => cmd.id = num()?,
                b'I' => cmd.number = num()?,
                b'p' => cmd.placement = num()?,
                b'm' => cmd.more = num()? == 1,
                b'x' => cmd.source[0] = num()?,
                b'y' => cmd.source[1] = num()?,
                b'w' => cmd.source[2] = num()?,
                b'h' => cmd.source[3] = num()?,
                b'X' => cmd.cell_offset.0 = num()?,
                b'Y' => cmd.cell_offset.1 = num()?,
                b'c' => cmd.cols = num()?,
                b'r' => cmd.rows = num()?,
                b'C' => cmd.no_move = num()? == 1,
                b'U' => cmd.is_virtual = num()? == 1,
                b'z' => cmd.z = value.parse().map_err(|_| "expected a number")?,
                b'd' => cmd.delete = char()?,
                _ => {}
            }
        }
        Ok(cmd)
    }
}

/// Where the command runs: the screen and the cursor.
pub struct Context {
    /// The line of the top screen row.
    pub top: i64,
    pub rows: usize,
    /// The cursor as (line, column).
    pub cursor: (i64, usize),
    /// Where the images that scroll regions kept begin, see [`Kept`].
    pub kept: KeptSet,
}

/// The rectangle of a scroll region along its scroll direction: the
/// placements moving with it that lie entirely outside it are the images of
/// the lines (columns) it keeps on its sides, which are not shown. They
/// live at the lines and columns next to the region, so what happens there
/// leaves them alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Kept {
    /// The id of the region.
    pub region: u32,
    /// Whether the region scrolls along the columns.
    pub horizontal: bool,
    /// The first line (column) of its rectangle.
    pub start: i64,
    /// The first line (column) after its rectangle.
    pub end: i64,
}

/// The [`Kept`] of every region, without allocating: there are at most
/// [`MAX_REGIONS`] regions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeptSet {
    items: [Kept; MAX_REGIONS],
    len: usize,
}

impl KeptSet {
    /// Adds `kept`, unless the set is full.
    pub fn push(&mut self, kept: Kept) {
        if let Some(slot) = self.items.get_mut(self.len) {
            *slot = kept;
            self.len += 1;
        }
    }

    /// The members.
    #[must_use]
    pub fn as_slice(&self) -> &[Kept] {
        &self.items[..self.len]
    }
}

/// Whether `p` is an image that a scroll region keeps out of sight, with
/// cells of `cell` pixels.
fn is_kept(p: &Placement, kept: &[Kept], cell: (u32, u32)) -> bool {
    p.region != 0
        && kept.iter().any(|k| {
            if k.region != p.region {
                return false;
            }
            let (along, _) = p.extent(k.horizontal, cell);
            along.end <= k.start || along.start >= k.end
        })
}

/// What the screen must do after a command.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The reply to send to the program.
    pub response: Option<String>,
    /// The columns and rows to move the cursor past an image placed at it.
    pub moved: Option<(u32, u32)>,
    /// The command added a placement (the newest), perhaps in place of one
    /// with the same id.
    pub placed: bool,
    /// A transmission whose image must be decoded before the command can
    /// finish, and before anything after it is processed.
    pub decode: Option<Decode>,
}

/// A transmission whose image is still to be read, decompressed and
/// decoded. For a large image that takes long enough to stall every window,
/// so it is done with [`Decode::run`] off the event loop; the result goes to
/// [`Graphics::finish_decode`].
#[derive(Debug, PartialEq, Eq)]
pub struct Decode {
    command: Command,
    /// The base64 payload: the image, or where to read it from.
    payload: Vec<u8>,
}

/// Payloads up to this size, sent directly (`t=d`) and not compressed,
/// are decoded on the spot: they are quick, and many small images are
/// common.
const SMALL_PAYLOAD: usize = 64 << 10;
/// The most RGBA bytes a PNG decoded on the spot may hold: a small payload
/// can still declare a huge image.
const SMALL_PNG: usize = 1 << 20;

impl Decode {
    /// Whether it is quick enough to do on the event loop: a small image in
    /// the payload itself, not in a file or shared memory, and not
    /// compressed.
    #[must_use]
    fn is_small(&self) -> bool {
        let cmd = &self.command;
        if cmd.medium != b'd' || cmd.compressed || self.payload.len() > SMALL_PAYLOAD {
            return false;
        }
        cmd.format != 100
            || png_size(&self.payload)
                .is_some_and(|(w, h)| w as usize * h as usize * 4 <= SMALL_PNG)
    }

    /// What to finish the transmission with if [`Decode::run`] never
    /// returns (its thread panicked): an error.
    #[must_use]
    pub fn failed(&self) -> Decoded {
        Decoded {
            command: self.command,
            image: Err("EIO: cannot decode the image".into()),
        }
    }

    /// Reads, decompresses and decodes the image. This may take a while and
    /// touches the file system, but nothing of the terminal's.
    #[must_use]
    pub fn run(self) -> Decoded {
        let Decode { command, payload } = self;
        let data = base64(&payload);
        // Free the base64 text before the later stages make more copies of
        // the image.
        drop(payload);
        let image = data
            .and_then(|data| read_medium(&command, data))
            .and_then(|data| decompress(&command, data))
            .and_then(|data| decode(&command, data));
        Decoded { command, image }
    }
}

/// An image [`Decode::run`] decoded, or why it couldn't.
#[derive(Debug)]
pub struct Decoded {
    command: Command,
    /// Width, height and RGBA pixels.
    image: Result<(u32, u32, Vec<u8>), String>,
}

/// A transmission split into chunks (`m=1`), being received.
struct Loading {
    command: Command,
    /// The base64 payload so far.
    payload: Vec<u8>,
}

/// A scroll region's rectangle in the coordinates of placements, for
/// moving the images that move with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionWindow {
    pub horizontal: bool,
    /// The lines of the rectangle (columns, for a horizontal region).
    pub along: Range<i64>,
    /// The columns of the rectangle (lines, for a horizontal region).
    pub across: Range<i64>,
    /// `along` and the lines (columns) kept on its sides.
    pub kept: Range<i64>,
}

impl RegionWindow {
    /// Whether the columns (lines, for a horizontal region) `across` lie
    /// within the rectangle's.
    fn contains_across(&self, across: &Range<i64>) -> bool {
        across.start >= self.across.start && across.end <= self.across.end
    }

    /// Whether a placement covering `along` × `across` moves with the
    /// region: within its cross range, reaching into its range along the
    /// scroll direction.
    fn takes(&self, along: &Range<i64>, across: &Range<i64>) -> bool {
        self.contains_across(across) && along.end > self.along.start && along.start < self.along.end
    }
}

/// The images and placements of one screen buffer.
pub struct Graphics {
    /// Oldest first, which is also by increasing uid.
    images: Vec<Image>,
    /// In the order they were placed, which is the drawing order within a
    /// z-index.
    placements: Vec<Placement>,
    loading: Option<Loading>,
    /// The next id to try for an image transmitted with only a number.
    next_id: u32,
    /// The cell size in pixels, which sizes placements in cells.
    cell: (u32, u32),
    /// No sixel placement reaches this line or below it (`i64::MIN`: there
    /// is none), so that writing text needn't look for them. It may be
    /// further down than the placements, but not above them.
    sixel_end: i64,
    /// No sixel placement starts above this line (`i64::MIN`: unknown), so
    /// that text written above all of them needn't look at them either.
    sixel_start: i64,
}

impl Default for Graphics {
    fn default() -> Self {
        Graphics {
            images: Vec::new(),
            placements: Vec::new(),
            loading: None,
            next_id: 1 << 31,
            cell: (10, 20),
            sixel_end: i64::MIN,
            sixel_start: i64::MIN,
        }
    }
}

impl Graphics {
    #[must_use]
    pub fn placements(&self) -> &[Placement] {
        &self.placements
    }

    /// The image with `uid`, if it is still stored.
    #[must_use]
    pub fn image(&self, uid: u64) -> Option<&Image> {
        let i = self.images.binary_search_by_key(&uid, |i| i.uid).ok()?;
        Some(&self.images[i])
    }

    /// The uids of the images that have a placement.
    fn placed(&self) -> HashSet<u64> {
        self.placements.iter().map(|p| p.image).collect()
    }

    /// The latest image the program gave the id `id`; never an anonymous one.
    #[must_use]
    pub fn image_by_id(&self, id: u32) -> Option<&Image> {
        self.images.iter().rfind(|i| i.id == id && id != 0)
    }

    /// The virtual placement of an image with id `placement`, or its latest
    /// one when `placement` is 0.
    #[must_use]
    pub fn virtual_placement(&self, image: u64, placement: u32) -> Option<&Placement> {
        self.placements
            .iter()
            .rfind(|p| p.is_virtual && p.image == image && (placement == 0 || p.id == placement))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    /// Whether a placement may be a sixel image; false when none is.
    #[must_use]
    pub fn may_have_sixels(&self) -> bool {
        self.sixel_end != i64::MIN
    }

    /// Whether a sixel placement may reach into `lines`: a cheap test for
    /// text written while images are in the history.
    #[must_use]
    pub fn may_have_sixels_in(&self, lines: &Range<i64>) -> bool {
        // Text is mostly written below the images, which are higher up, or
        // above all of them.
        lines.start < self.sixel_end && lines.end > self.sixel_start
    }

    /// Sets the cell size in pixels, which sizes placements in cells.
    pub fn set_cell(&mut self, cell: (u32, u32)) {
        if cell == self.cell {
            return;
        }
        let old = std::mem::replace(&mut self.cell, cell);
        if self.may_have_sixels() {
            self.recut_sixels(old);
            // Placements span other lines now: found again on the next scan.
            self.sixel_end = i64::MAX;
            self.sixel_start = i64::MIN;
        }
    }

    /// Cuts the sixel images again after the cell size was `old`: each is
    /// shown at its pixel size from where it was placed, without the cells
    /// that were cut out of it, which stay where the text is.
    fn recut_sixels(&mut self, old: (u32, u32)) {
        // A piece's source starts a whole number of `old` cells into its
        // image, so any piece tells where the image was placed. Pieces that
        // moved apart (a region scroll through the image) are cut apart.
        let origin = |p: &Placement| {
            let line = p.line - i64::from(p.source[1] / old.1);
            let col = p.col.saturating_sub((p.source[0] / old.0) as usize);
            (p.image, line, col)
        };
        let mut groups: HashMap<(u64, i64, usize), Vec<Placement>> = HashMap::new();
        for p in self.placements.iter().filter(|p| p.sixel) {
            groups.entry(origin(p)).or_default().push(*p);
        }
        let mut placements = Vec::with_capacity(self.placements.len());
        for p in &self.placements {
            if !p.sixel {
                placements.push(*p);
                continue;
            }
            // The image takes the place of its first piece.
            let (uid, line, col) = origin(p);
            let Some(pieces) = groups.remove(&(uid, line, col)) else {
                continue;
            };
            match self.image(uid) {
                Some(image) => {
                    let whole = Placement {
                        line,
                        col,
                        source: [0, 0, image.width, image.height],
                        ..*p
                    };
                    placements.extend(recut(whole, &pieces, old, self.cell));
                }
                None => placements.extend(pieces),
            }
        }
        self.placements = placements;
        let excess = self.placements.len().saturating_sub(MAX_PLACEMENTS);
        self.placements.drain(..excess);
        self.drop_unreachable();
    }

    /// Handles a command: the APC body after the `G`.
    pub fn command(&mut self, data: &[u8], ctx: &Context) -> Outcome {
        let (control, payload) = match data.iter().position(|&b| b == b';') {
            Some(i) => (&data[..i], &data[i + 1..]),
            None => (data, &[][..]),
        };
        let cmd = match Command::parse(control) {
            Ok(cmd) => cmd,
            Err(e) => {
                log::debug!(
                    "bad graphics command {:?}: {e}",
                    String::from_utf8_lossy(control)
                );
                return Outcome::default();
            }
        };
        // Later chunks of a transmission carry only `m` (and maybe `q`).
        if matches!(cmd.action, b't' | b'T' | b'q')
            && let Some(mut loading) = self.loading.take()
        {
            if loading.payload.len() + payload.len() > MAX_DATA * 4 / 3 {
                return Outcome {
                    response: reply(&loading.command, Err("EFBIG: too much data".into())),
                    ..Outcome::default()
                };
            }
            loading.payload.extend_from_slice(payload);
            if cmd.more {
                self.loading = Some(loading);
                return Outcome::default();
            }
            let Loading { command, payload } = loading;
            return self.transmitted(Decode { command, payload }, ctx);
        }
        match cmd.action {
            b't' | b'T' | b'q' if cmd.more => {
                self.loading = Some(Loading {
                    command: cmd,
                    payload: payload.to_vec(),
                });
                Outcome::default()
            }
            b't' | b'T' | b'q' => self.transmitted(
                Decode {
                    command: cmd,
                    payload: payload.to_vec(),
                },
                ctx,
            ),
            b'p' => {
                let image = if cmd.id != 0 {
                    self.image_by_id(cmd.id)
                } else {
                    self.images
                        .iter()
                        .rfind(|i| i.number == cmd.number && cmd.number != 0)
                };
                match image {
                    Some(image) => {
                        let cmd = Command {
                            id: image.id,
                            ..cmd
                        };
                        self.place(image.uid, &cmd, ctx)
                    }
                    None => Outcome {
                        response: reply(&cmd, Err("ENOENT: no such image".into())),
                        ..Outcome::default()
                    },
                }
            }
            b'd' => {
                self.delete(&cmd, ctx);
                Outcome::default()
            }
            action => {
                log::debug!("unsupported graphics action {}", action as char);
                Outcome {
                    response: reply(&cmd, Err("EINVAL: unsupported action".into())),
                    ..Outcome::default()
                }
            }
        }
    }

    /// A transmission (`a=t`, `T` or `q`) has its whole payload: finishes a
    /// small one, or asks for the image to be decoded first.
    fn transmitted(&mut self, decode: Decode, ctx: &Context) -> Outcome {
        if decode.is_small() {
            return self.finish_decode(decode.run(), ctx);
        }
        Outcome {
            decode: Some(decode),
            ..Outcome::default()
        }
    }

    /// Finishes a transmission with its decoded image: stores it, and
    /// places it for `a=T`.
    pub fn finish_decode(&mut self, decoded: Decoded, ctx: &Context) -> Outcome {
        let Decoded {
            command: mut cmd,
            image,
        } = decoded;
        let error = |cmd: &Command, e| Outcome {
            response: reply(cmd, Err(e)),
            ..Outcome::default()
        };
        match (cmd.action, image) {
            (b'q', result) => Outcome {
                response: reply(&cmd, result.map(|_| ())),
                ..Outcome::default()
            },
            (_, Err(e)) => {
                log::debug!("graphics transmission failed: {e}");
                error(&cmd, e)
            }
            (action, Ok((width, height, pixels))) => {
                if cmd.id == 0 && cmd.number != 0 {
                    cmd.id = self.free_id();
                }
                let uid = self.store(&cmd, width, height, pixels);
                if action == b'T' {
                    self.place(uid, &cmd, ctx)
                } else {
                    Outcome {
                        response: reply(&cmd, Ok(())),
                        ..Outcome::default()
                    }
                }
            }
        }
    }

    /// An id no image has, for an image transmitted with only a number.
    fn free_id(&mut self) -> u32 {
        loop {
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(1);
            if self.image_by_id(id).is_none() {
                return id;
            }
        }
    }

    /// Adds an image, replacing one with the same id. Returns its uid.
    fn store(&mut self, cmd: &Command, width: u32, height: u32, pixels: Vec<u8>) -> u64 {
        if cmd.id != 0 {
            let old: Vec<u64> = self
                .images
                .iter()
                .filter(|i| i.id == cmd.id)
                .map(|i| i.uid)
                .collect();
            for uid in old {
                self.remove_image(uid);
            }
        }
        let uid = NEXT_UID.fetch_add(1, Ordering::Relaxed);
        self.images.push(Image {
            uid,
            id: cmd.id,
            number: cmd.number,
            width,
            height,
            pixels,
        });
        self.enforce_quota();
        uid
    }

    /// Evicts the oldest images, unplaced ones first, until the images fit
    /// the quota. The newest image is always kept.
    fn enforce_quota(&mut self) {
        let mut total: usize = self.images.iter().map(|i| i.pixels.len()).sum();
        let over = |total: usize, count: usize| total > QUOTA || count > MAX_IMAGES;
        if !over(total, self.images.len()) {
            return;
        }
        let placed = self.placed();
        let mut evicted = HashSet::new();
        let mut count = self.images.len();
        for include_placed in [false, true] {
            for image in &self.images[..self.images.len() - 1] {
                if !over(total, count) {
                    break;
                }
                if evicted.contains(&image.uid) || (!include_placed && placed.contains(&image.uid))
                {
                    continue;
                }
                evicted.insert(image.uid);
                total -= image.pixels.len();
                count -= 1;
            }
        }
        self.images.retain(|i| !evicted.contains(&i.uid));
        self.placements.retain(|p| !evicted.contains(&p.image));
    }

    fn remove_image(&mut self, uid: u64) {
        self.images.retain(|i| i.uid != uid);
        self.placements.retain(|p| p.image != uid);
    }

    /// Places image `uid` at the cursor, or virtually.
    fn place(&mut self, uid: u64, cmd: &Command, ctx: &Context) -> Outcome {
        let Some(image) = self.image(uid) else {
            return Outcome::default();
        };
        let (w, h) = (image.width, image.height);
        let [x, y, sw, sh] = cmd.source;
        let (x, y) = (x.min(w), y.min(h));
        let clamp = |requested: u32, available: u32| match requested {
            0 => available,
            n => n.min(available),
        };
        let source = [x, y, clamp(sw, w - x), clamp(sh, h - y)];
        // A source rectangle that starts at or past the image's edge is
        // empty: there is nothing to show.
        if source[2] == 0 || source[3] == 0 {
            return Outcome {
                response: reply(cmd, Ok(())),
                ..Outcome::default()
            };
        }
        let placement = Placement {
            image: uid,
            id: cmd.placement,
            line: ctx.cursor.0,
            col: ctx.cursor.1,
            offset: cmd.cell_offset,
            source,
            cols: cmd.cols,
            rows: cmd.rows,
            z: cmd.z,
            is_virtual: cmd.is_virtual,
            sixel: false,
            region: 0,
        };
        if cmd.placement != 0 {
            self.placements
                .retain(|p| !(p.image == uid && p.id == cmd.placement));
        }
        self.push(placement);
        let moved = (!cmd.is_virtual && !cmd.no_move).then(|| placement.size_in_cells(self.cell));
        Outcome {
            response: reply(cmd, Ok(())),
            moved,
            placed: true,
            decode: None,
        }
    }

    /// Adds a placement, dropping the oldest past the limit.
    fn push(&mut self, placement: Placement) {
        self.placements.push(placement);
        if self.placements.len() > MAX_PLACEMENTS {
            self.placements.remove(0);
            self.drop_unreachable();
        }
    }

    /// Shows a sixel image at the cursor, at its pixel size, over the parts
    /// of other sixel images it covers. Returns the columns and rows it
    /// covers.
    pub fn place_sixel(&mut self, image: sixel::Image, ctx: &Context) -> (u32, u32) {
        let (width, height) = (image.width, image.height);
        let mut placement = Placement {
            image: 0,
            id: 0,
            line: ctx.cursor.0,
            col: ctx.cursor.1,
            offset: (0, 0),
            source: [0, 0, width, height],
            cols: 0,
            rows: 0,
            z: 0,
            is_virtual: false,
            sixel: true,
            region: 0,
        };
        let cell = self.cell;
        self.erase_sixels(
            placement.lines(cell),
            placement.columns(cell),
            ctx.kept.as_slice(),
        );
        placement.image = self.store(&Command::default(), width, height, image.pixels);
        self.push(placement);
        self.sixel_start = if self.sixel_end == i64::MIN {
            placement.line
        } else {
            self.sixel_start.min(placement.line)
        };
        self.sixel_end = self.sixel_end.max(placement.lines(cell).end);
        placement.size_in_cells(cell)
    }

    /// Cuts the cells in `lines` × `columns` out of the sixel images, as
    /// text or another sixel image written there replaces them. What is
    /// left of an image stays, in up to four pieces.
    pub fn erase_sixels(&mut self, lines: Range<i64>, columns: Range<usize>, kept: &[Kept]) {
        if !self.may_have_sixels_in(&lines) {
            return;
        }
        let cell = self.cell;
        let mut end = i64::MIN;
        let mut start = i64::MAX;
        let mut hit = false;
        for p in &self.placements {
            if p.sixel {
                end = end.max(p.lines(cell).end);
                start = start.min(p.line);
            }
            if overlaps_sixel(p, &lines, &columns, cell) && !is_kept(p, kept, cell) {
                hit = true;
                break;
            }
        }
        if !hit {
            self.sixel_end = end;
            self.sixel_start = start;
            return;
        }
        let cut = cut_sixels(&mut self.placements, &lines, &columns, cell, kept);
        let excess = self.placements.len().saturating_sub(MAX_PLACEMENTS);
        self.placements.drain(..excess);
        self.sixel_end = self
            .placements
            .iter()
            .filter(|p| p.sixel)
            .map(|p| p.lines(cell).end)
            .max()
            .unwrap_or(i64::MIN);
        self.sixel_start = self
            .placements
            .iter()
            .filter(|p| p.sixel)
            .map(|p| p.line)
            .min()
            .unwrap_or(i64::MIN);
        if cut || excess > 0 {
            self.drop_unreachable();
        }
    }

    /// Deletes placements (`a=d`) and, for an upper-case specifier, the
    /// images left without any.
    fn delete(&mut self, cmd: &Command, ctx: &Context) {
        let cell = self.cell;
        let which = cmd.delete.to_ascii_lowercase();
        let screen = ctx.top..ctx.top + ctx.rows as i64;
        // A cell given in 1-based screen coordinates.
        let at = |x: u32, y: u32| (ctx.top + i64::from(y) - 1, (x as usize).saturating_sub(1));
        let images = &self.images;
        let newest = if which == b'n' {
            images
                .iter()
                .rfind(|i| i.number == cmd.number && cmd.number != 0)
                .map(|i| i.uid)
        } else {
            None
        };
        // The images a specifier names, which upper case deletes even
        // without placements.
        let named: Vec<u64> = images
            .iter()
            .filter(|i| match which {
                b'i' => i.id == cmd.id && cmd.id != 0 && cmd.placement == 0,
                b'n' => Some(i.uid) == newest && cmd.placement == 0,
                b'r' => (cmd.source[0]..=cmd.source[1]).contains(&i.id) && i.id != 0,
                _ => false,
            })
            .map(|i| i.uid)
            .collect();
        let id_of = |uid: u64| {
            images
                .binary_search_by_key(&uid, |i| i.uid)
                .map_or(0, |i| images[i].id)
        };
        // Images kept out of sight are not at the positions they have.
        let shown = |p: &Placement| !p.is_virtual && !is_kept(p, ctx.kept.as_slice(), cell);
        let hit = |p: &Placement| match which {
            b'a' => {
                shown(p) && p.lines(cell).start < screen.end && p.lines(cell).end > screen.start
            }
            b'i' => {
                cmd.id != 0
                    && id_of(p.image) == cmd.id
                    && (cmd.placement == 0 || p.id == cmd.placement)
            }
            b'n' => Some(p.image) == newest && (cmd.placement == 0 || p.id == cmd.placement),
            b'c' => shown(p) && p.covers(ctx.cursor, cell),
            b'p' => shown(p) && p.covers(at(cmd.source[0], cmd.source[1]), cell),
            b'q' => shown(p) && p.z == cmd.z && p.covers(at(cmd.source[0], cmd.source[1]), cell),
            b'r' => {
                let id = id_of(p.image);
                id != 0 && (cmd.source[0]..=cmd.source[1]).contains(&id)
            }
            b'x' => {
                let (cols, _) = p.size_in_cells(cell);
                let col = (cmd.source[0] as usize).saturating_sub(1);
                shown(p) && (p.col..p.col + cols as usize).contains(&col)
            }
            b'y' => shown(p) && p.lines(cell).contains(&at(1, cmd.source[1]).0),
            b'z' => !p.is_virtual && p.z == cmd.z,
            _ => false,
        };
        let mut touched = named;
        let mut kept = Vec::with_capacity(self.placements.len());
        for p in std::mem::take(&mut self.placements) {
            if hit(&p) {
                touched.push(p.image);
            } else {
                kept.push(p);
            }
        }
        self.placements = kept;
        if cmd.delete.is_ascii_uppercase() {
            let placed = self.placed();
            let unplaced: HashSet<u64> = touched
                .into_iter()
                .filter(|u| !placed.contains(u))
                .collect();
            self.images.retain(|i| !unplaced.contains(&i.uid));
        }
        self.drop_unreachable();
    }

    /// Removes anonymous images without placements: nothing can show them
    /// again.
    fn drop_unreachable(&mut self) {
        if self.images.iter().all(|i| i.id != 0) {
            return;
        }
        let placed = self.placed();
        self.images.retain(|i| i.id != 0 || placed.contains(&i.uid));
    }

    /// Moves the placements whose top row is in `top..=bottom` up by `n`
    /// rows (down when negative), as when that region scrolls, dropping
    /// those that leave it, except the images that regions keep out of
    /// sight.
    pub fn scroll(&mut self, top: i64, bottom: i64, n: i64, kept: &[Kept]) {
        let cell = self.cell;
        // Placements move up when `n` is positive.
        self.sixel_start = i64::MIN;
        if n < 0 && self.sixel_end > top {
            self.sixel_end = self.sixel_end.saturating_sub(n);
        }
        let before = self.placements.len();
        self.placements.retain_mut(|p| {
            if p.is_virtual || !(top..=bottom).contains(&p.line) || is_kept(p, kept, cell) {
                return true;
            }
            p.line -= n;
            p.lines(cell).end > top && p.line <= bottom
        });
        if self.placements.len() < before {
            self.drop_unreachable();
        }
    }

    /// Moves the placements that move with scroll region `id` by `n` lines
    /// (columns for a horizontal region) towards the start, and makes the
    /// ones that lie within the region's cross range and intersect its
    /// range along the scroll direction move with it. Those that leave
    /// `window.kept` are deleted.
    pub fn scroll_region(&mut self, id: u32, window: &RegionWindow, n: i64) {
        self.sixels_moved();
        let cell = self.cell;
        let before = self.placements.len();
        self.placements.retain_mut(|p| {
            if p.is_virtual {
                return true;
            }
            let (along, across) = p.extent(window.horizontal, cell);
            if p.region != id {
                if p.region != 0 || !window.takes(&along, &across) {
                    return true;
                }
                p.region = id;
            }
            let start = along.start - n;
            let end = along.end - n;
            if end <= window.kept.start || start >= window.kept.end {
                return false;
            }
            if window.horizontal {
                // A column left of the screen can't be placed.
                match usize::try_from(start) {
                    Ok(col) => p.col = col,
                    Err(_) => return false,
                }
            } else {
                p.line = start;
            }
            true
        });
        if self.placements.len() < before {
            self.drop_unreachable();
        }
    }

    /// Placements moved, perhaps down: their bounds are found again on the
    /// next scan.
    fn sixels_moved(&mut self) {
        self.sixel_start = i64::MIN;
        if self.sixel_end != i64::MIN {
            self.sixel_end = i64::MAX;
        }
    }

    /// Makes the newest placement move with scroll region `id` if it lies
    /// in the region's columns and reaches into its rows, as `scroll_region`
    /// would at the region's next scroll.
    pub fn adopt_newest(&mut self, id: u32, window: &RegionWindow) {
        let cell = self.cell;
        if let Some(p) = self.placements.last_mut()
            && !p.is_virtual
            && p.region == 0
        {
            let (along, across) = p.extent(window.horizontal, cell);
            if window.takes(&along, &across) {
                p.region = id;
            }
        }
    }

    /// Frees the placements that move with scroll region `id` of it: those
    /// that reach out of its rectangle are cut to it, and those outside
    /// are deleted.
    pub fn release_region(&mut self, id: u32, window: &RegionWindow) {
        let cell = self.cell;
        let (lines, columns) = if window.horizontal {
            (&window.across, &window.along)
        } else {
            (&window.along, &window.across)
        };
        let before = self.placements.len();
        self.placements.retain_mut(|p| {
            if p.region != id {
                return true;
            }
            p.region = 0;
            let (along, across) = p.extent(window.horizontal, cell);
            let within = along.start >= window.along.start
                && along.end <= window.along.end
                && window.contains_across(&across);
            within || p.cut(lines.clone(), columns.clone(), cell)
        });
        if self.placements.len() < before {
            self.drop_unreachable();
        }
    }

    /// After the rows kept after the rectangle of the scroll region `id`,
    /// which uses the scrollback, changed: the placements that moved with
    /// it and are past `window.kept` are deleted, and those that went into
    /// the history, even in part, move with the rows alone.
    pub fn settle_scrollback_region(&mut self, id: u32, window: &RegionWindow) {
        let cell = self.cell;
        let before = self.placements.len();
        self.placements.retain_mut(|p| {
            if p.region != id {
                return true;
            }
            let (along, _) = p.extent(window.horizontal, cell);
            if along.start >= window.kept.end {
                return false;
            }
            if along.start < window.along.start {
                p.region = 0;
            }
            true
        });
        if self.placements.len() < before {
            self.drop_unreachable();
        }
    }

    /// Makes the placements whose top row is `line` move with scroll region
    /// `id`, as the row leaves its rectangle at the end to be kept.
    pub fn tag_tops(&mut self, id: u32, line: i64) {
        for p in &mut self.placements {
            if !p.is_virtual && p.line == line && p.region == 0 {
                p.region = id;
            }
        }
    }

    /// The row at `line`, the last of scroll region `id`, moves out of its
    /// rectangle by one row (the region's rows move down) and is kept after
    /// it: its placements move with the region, and those already kept
    /// after it move one row further out.
    pub fn keep_leaving(&mut self, id: u32, line: i64) {
        self.sixels_moved();
        for p in &mut self.placements {
            if p.is_virtual {
                continue;
            }
            if p.line == line && (p.region == 0 || p.region == id) {
                p.region = id;
                p.line += 1;
            } else if p.region == id && p.line > line {
                p.line += 1;
            }
        }
    }

    /// Moves the placements of scroll region `id` whose top row is at or
    /// below `from` by `delta` rows.
    pub fn shift_kept(&mut self, id: u32, from: i64, delta: i64) {
        self.sixels_moved();
        for p in &mut self.placements {
            if p.region == id && p.line >= from {
                p.line += delta;
            }
        }
    }

    /// Moves every placement whose top row is at or below `from` by
    /// `delta` rows.
    pub fn shift(&mut self, from: i64, delta: i64) {
        self.shift_outside(from, delta, 0);
    }

    /// Like [`Graphics::shift`], except for the placements that move with
    /// scroll region `skip` (0: none are skipped).
    pub fn shift_outside(&mut self, from: i64, delta: i64, skip: u32) {
        if delta > 0 && self.sixel_end > from {
            self.sixel_end = self.sixel_end.saturating_add(delta);
        }
        if delta < 0 {
            self.sixel_start = i64::MIN;
        }
        for p in &mut self.placements {
            if p.line >= from && (skip == 0 || p.region != skip) {
                p.line += delta;
            }
        }
    }

    /// Deletes the placements that touch rows `start..end`.
    pub fn clear(&mut self, start: i64, end: i64) {
        let cell = self.cell;
        let before = self.placements.len();
        self.placements.retain(|p| {
            let lines = p.lines(cell);
            p.is_virtual || lines.end <= start || lines.start >= end
        });
        if self.placements.len() < before {
            self.drop_unreachable();
        }
    }

    /// Deletes everything.
    pub fn clear_all(&mut self) {
        self.images.clear();
        self.placements.clear();
        self.loading = None;
    }
}

/// The reply to a command, if it asks for one: commands that name no image
/// get none, and `q` silences successes (1) or everything (2). An image
/// sent with only a number that failed has no id to give.
fn reply(cmd: &Command, result: Result<(), String>) -> Option<String> {
    if cmd.id == 0 && cmd.number == 0 {
        return None;
    }
    let message = match result {
        Ok(()) if cmd.quiet == 0 => "OK".to_string(),
        Err(e) if cmd.quiet < 2 => e,
        _ => return None,
    };
    let keys = [('i', cmd.id), ('I', cmd.number), ('p', cmd.placement)]
        .iter()
        .filter(|&&(_, value)| value != 0)
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(",");
    Some(format!("\x1b_G{keys};{message}\x1b\\"))
}

/// The size a base64 PNG declares in its header, read from the first
/// bytes alone.
fn png_size(payload: &[u8]) -> Option<(u32, u32)> {
    // The signature and the header chunk up to the height: 24 bytes.
    let head = decode_base64(payload.get(..32)?, false).ok()?;
    if !head.starts_with(b"\x89PNG\r\n\x1a\n") || head.get(12..16)? != b"IHDR" {
        return None;
    }
    let word = |at: usize| Some(u32::from_be_bytes(head.get(at..at + 4)?.try_into().ok()?));
    Some((word(16)?, word(20)?))
}

/// Decodes standard base64, ignoring padding and whitespace.
pub(super) fn base64(text: &[u8]) -> Result<Vec<u8>, String> {
    decode_base64(text, false)
}

/// Decodes standard base64, skipping every byte that isn't part of the
/// alphabet, as xterm does for OSC 52.
pub(super) fn base64_lenient(text: &[u8]) -> Vec<u8> {
    decode_base64(text, true).unwrap_or_default()
}

/// Decodes standard base64. Padding and whitespace are ignored; other bytes
/// outside the alphabet too when `lenient`, or else they fail the decoding.
fn decode_base64(text: &[u8], lenient: bool) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0;
    for &c in text {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ if lenient => continue,
            _ => return Err("EINVAL: bad base64 payload".into()),
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

/// Gets the image data from where the transmission medium (`t`) says.
fn read_medium(cmd: &Command, data: Vec<u8>) -> Result<Vec<u8>, String> {
    use std::os::unix::ffi::OsStringExt;
    let (offset, size) = (u64::from(cmd.offset), cmd.size as usize);
    match cmd.medium {
        b'd' => Ok(data),
        b'f' => read_file(Path::new(&OsString::from_vec(data)), offset, size),
        b't' => {
            let path = PathBuf::from(OsString::from_vec(data));
            if !is_temp_file(&path) {
                return Err("EPERM: not a temporary file for graphics".into());
            }
            let result = read_file(&path, offset, size);
            let _ = std::fs::remove_file(&path);
            result
        }
        b's' => read_shm(&data, offset, size),
        _ => Err("EINVAL: unknown transmission medium".into()),
    }
}

/// Whether a program may have the terminal delete `path` (`t=t`): a file
/// named for the protocol in a temporary directory.
fn is_temp_file(path: &Path) -> bool {
    let named = path
        .file_name()
        .is_some_and(|n| n.to_string_lossy().contains("tty-graphics-protocol"));
    let Some(dir) = path.parent().and_then(|d| d.canonicalize().ok()) else {
        return false;
    };
    let temp = [std::env::temp_dir(), "/tmp".into(), "/dev/shm".into()];
    named
        && temp
            .iter()
            .filter_map(|t| t.canonicalize().ok())
            .any(|t| dir.starts_with(t))
}

/// Reads `size` bytes (all when 0) at `offset` from a regular file.
fn read_from(mut file: File, offset: u64, size: usize) -> Result<Vec<u8>, String> {
    use std::io::{Read, Seek};
    let error = |e: io::Error| format!("EBADF: {e}");
    if !file.metadata().map_err(error)?.is_file() {
        return Err("EBADF: not a regular file".into());
    }
    file.seek(SeekFrom::Start(offset)).map_err(error)?;
    let limit = if size == 0 {
        MAX_DATA
    } else {
        size.min(MAX_DATA)
    };
    // Sized up front: `read_to_end` would otherwise grow by doubling and
    // keep up to twice the data allocated for as long as the image lives.
    let expected = file.metadata().map_err(error)?.len().saturating_sub(offset);
    let mut data = Vec::with_capacity(expected.min(limit as u64) as usize);
    file.take(limit as u64)
        .read_to_end(&mut data)
        .map_err(error)?;
    Ok(data)
}

fn read_file(path: &Path, offset: u64, size: usize) -> Result<Vec<u8>, String> {
    use std::os::unix::fs::OpenOptionsExt;
    // As in kitty: the kernel's and devices' files are not images, and a
    // remote program could learn about the machine from the replies.
    // Shared memory in /dev/shm is a temporary directory (`t=t`).
    let real = path.canonicalize().map_err(|e| format!("EBADF: {e}"))?;
    let special = ["/proc", "/sys", "/dev"]
        .iter()
        .any(|dir| real.starts_with(dir));
    if special && !real.starts_with("/dev/shm") {
        return Err("EPERM: not a file for graphics".into());
    }
    // Without O_NONBLOCK, opening a FIFO waits for a writer, forever if
    // there is none, and the whole terminal hangs. Regular files ignore it.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        // The file checked, not a symlink swapped in since.
        .open(&real)
        .map_err(|e| format!("EBADF: {e}"))?;
    read_from(file, offset, size)
}

/// Reads and unlinks the POSIX shared memory object named by `name`.
fn read_shm(name: &[u8], offset: u64, size: usize) -> Result<Vec<u8>, String> {
    use std::os::unix::io::FromRawFd;
    let name = CString::new(name).map_err(|_| "EINVAL: bad shared memory name")?;
    // SAFETY: `name` is a valid C string; the result is checked.
    let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDONLY, 0) };
    if fd < 0 {
        return Err(format!("EBADF: {}", io::Error::last_os_error()));
    }
    // SAFETY: `fd` was just opened and is owned by nothing else.
    let file = unsafe { File::from_raw_fd(fd) };
    // SAFETY: `name` is a valid C string.
    unsafe { libc::shm_unlink(name.as_ptr()) };
    read_from(file, offset, size)
}

fn decompress(cmd: &Command, data: Vec<u8>) -> Result<Vec<u8>, String> {
    if !cmd.compressed {
        return Ok(data);
    }
    miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&data, MAX_DATA)
        .map_err(|_| "EINVAL: cannot decompress the data".to_string())
}

/// Decodes the image data into (width, height, RGBA pixels).
fn decode(cmd: &Command, data: Vec<u8>) -> Result<(u32, u32, Vec<u8>), String> {
    let bytes_per_pixel = match cmd.format {
        100 => return decode_png(&data),
        24 => 3,
        32 => 4,
        _ => return Err("EINVAL: unknown format".into()),
    };
    let (w, h) = (cmd.width, cmd.height);
    if w == 0 || h == 0 {
        return Err("EINVAL: missing width or height".into());
    }
    if w > MAX_SIDE || h > MAX_SIDE || w as usize * h as usize * 4 > QUOTA {
        return Err("EFBIG: image too large".into());
    }
    let pixels = w as usize * h as usize;
    if data.len() < pixels * bytes_per_pixel {
        return Err("ENODATA: insufficient image data".into());
    }
    let rgba = if bytes_per_pixel == 4 {
        let mut data = data;
        data.truncate(pixels * 4);
        // Decompression and reading grow by doubling; the image is kept for
        // long, so it drops the slack.
        data.shrink_to_fit();
        data
    } else {
        data.as_chunks::<3>().0[..pixels]
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 255])
            .collect()
    };
    Ok((w, h, rgba))
}

fn decode_png(data: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    icon::decode_png(data, MAX_SIDE, MAX_DATA).map_err(|e| match e {
        PngError::TooLarge => "EFBIG: image too large".into(),
        e => format!("EBADPNG: {e}"),
    })
}

/// What a placeholder cell shows: a cell of an image's virtual placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaceholderCell {
    pub image: u32,
    pub placement: u32,
    pub row: u32,
    pub col: u32,
}

/// The number a cell's color encodes: 24 bits of RGB, or a palette index.
fn color_number(color: Color) -> u32 {
    match color {
        Color::Default => 0,
        Color::Indexed(i) => u32::from(i),
        Color::Rgb(Rgb { r, g, b }) => u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b),
    }
}

/// Decodes a placeholder cell: the foreground color holds the image id
/// (with the third diacritic as its high byte), its `underline_color` the
/// placement id, and the first two diacritics in `marks` the row and
/// column. Omitted diacritics continue the cell to the left, `left`.
#[must_use]
pub fn decode_placeholder(
    cell: &Cell,
    marks: &str,
    underline_color: Color,
    left: Option<PlaceholderCell>,
) -> PlaceholderCell {
    let mut values = marks
        .chars()
        .map(|c| DIACRITICS.binary_search(&c).ok().map(|i| i as u32));
    let (row, col, high) = (
        values.next().flatten(),
        values.next().flatten(),
        values.next().flatten(),
    );
    let low = color_number(cell.fg);
    let placement = color_number(underline_color);
    // The left cell continues into this one if it shows the same placement.
    let left = left.filter(|l| l.image & 0xff_ffff == low && l.placement == placement);
    let row = row.unwrap_or_else(|| left.map_or(0, |l| l.row));
    let col = col.unwrap_or_else(|| left.filter(|l| l.row == row).map_or(0, |l| l.col + 1));
    let high = high.unwrap_or_else(|| {
        left.filter(|l| l.row == row && l.col + 1 == col)
            .map_or(0, |l| l.image >> 24)
    });
    PlaceholderCell {
        image: high << 24 | low,
        placement,
        row,
        col,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn ctx() -> Context {
        Context {
            top: 0,
            rows: 24,
            cursor: (0, 0),
            kept: KeptSet::default(),
        }
    }

    /// Runs a command, decoding its image at once if it asks for that.
    fn run(g: &mut Graphics, command: &str) -> Outcome {
        let outcome = g.command(command.as_bytes(), &ctx());
        match outcome.decode {
            Some(decode) => g.finish_decode(decode.run(), &ctx()),
            None => outcome,
        }
    }

    #[test]
    fn reading_a_fifo_fails_instead_of_blocking() {
        let dir = std::env::temp_dir().join(format!("jotty-fifo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("pipe");
        let c = CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c` is a valid C string.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (done, wait) = std::sync::mpsc::channel();
        let path = fifo;
        std::thread::spawn(move || done.send(read_file(&path, 0, 0)).unwrap());
        let result = wait.recv_timeout(Duration::from_secs(5));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(result.expect("read_file blocked on a FIFO").is_err());
    }

    #[test]
    fn image_and_placement_counts_are_bounded() {
        let mut g = Graphics::default();
        for i in 1..=MAX_IMAGES as u32 + 10 {
            run(&mut g, &format!("a=t,i={i},f=24,s=1,v=1;AAAA"));
        }
        assert_eq!(g.images.len(), MAX_IMAGES);
        for _ in 0..MAX_PLACEMENTS + 10 {
            run(&mut g, &format!("a=p,i={}", MAX_IMAGES + 10));
        }
        assert_eq!(g.placements.len(), MAX_PLACEMENTS);
    }

    #[test]
    fn another_command_between_chunks_keeps_the_upload() {
        let mut g = Graphics::default();
        run(&mut g, "a=t,i=1,f=24,s=1,v=1,m=1;AA");
        run(&mut g, "a=d,d=a");
        run(&mut g, "a=t,i=1,f=24,s=1,v=1;AA");
        assert!(g.image_by_id(1).is_some());
    }

    fn sixel_image() -> sixel::Image {
        // One cell wide, two tall.
        sixel::Image {
            width: 10,
            height: 40,
            pixels: vec![255; 10 * 40 * 4],
        }
    }

    fn sixel_ctx(line: i64) -> Context {
        Context {
            cursor: (line, 0),
            ..ctx()
        }
    }

    #[test]
    fn a_kept_set_holds_one_per_region_and_no_more() {
        let mut set = KeptSet::default();
        assert!(set.as_slice().is_empty());
        for region in 1..=MAX_REGIONS as u32 + 2 {
            set.push(Kept {
                region,
                ..Kept::default()
            });
        }
        let regions: Vec<u32> = set.as_slice().iter().map(|k| k.region).collect();
        assert_eq!(regions, (1..=MAX_REGIONS as u32).collect::<Vec<_>>());
    }

    #[test]
    fn text_is_only_looked_for_over_sixels_where_they_may_be() {
        let mut g = Graphics::default();
        assert!(!g.may_have_sixels_in(&(0..1)));
        g.place_sixel(sixel_image(), &sixel_ctx(10));
        assert!(g.may_have_sixels_in(&(10..11)));
        assert!(!g.may_have_sixels_in(&(0..1)));
        assert!(!g.may_have_sixels_in(&(500..501)));
    }

    #[test]
    fn text_above_a_sixel_image_leaves_it_and_moving_it_up_is_noticed() {
        let mut g = Graphics::default();
        g.place_sixel(sixel_image(), &sixel_ctx(10));
        g.erase_sixels(0..1, 0..1, &[]);
        g.erase_sixels(0..1, 0..1, &[]);
        assert_eq!(g.placements.len(), 1);
        // The image moves up under the text.
        g.scroll(0, 23, 9, &[]);
        g.erase_sixels(1..2, 0..1, &[]);
        assert!(g.placements.iter().all(|p| p.lines(g.cell).start != 1));
        let covered: i64 = g
            .placements
            .iter()
            .map(|p| p.lines(g.cell).end - p.line)
            .sum();
        assert_eq!(covered, 1);
    }

    #[test]
    fn text_above_a_sixel_image_pulled_up_by_a_shift_is_noticed() {
        let mut g = Graphics::default();
        g.place_sixel(sixel_image(), &sixel_ctx(10));
        g.erase_sixels(0..1, 0..1, &[]);
        g.shift(0, -9);
        g.erase_sixels(1..2, 0..1, &[]);
        let covered: i64 = g
            .placements
            .iter()
            .map(|p| p.lines(g.cell).end - p.line)
            .sum();
        assert_eq!(covered, 1);
    }

    #[test]
    fn deleting_by_id_zero_keeps_anonymous_images() {
        let mut g = Graphics::default();
        run(&mut g, "a=T,f=24,s=1,v=1;AAAA");
        run(&mut g, "a=d,d=i");
        assert_eq!(g.placements.len(), 1);
    }

    #[test]
    fn diacritics_are_sorted() {
        assert!(DIACRITICS.is_sorted());
    }

    #[test]
    fn decodes_base64() {
        assert_eq!(base64(b"AAAA").unwrap(), [0, 0, 0]);
        assert_eq!(base64(b"aGk=").unwrap(), b"hi");
        assert!(base64(b"a*").is_err());
        assert_eq!(base64_lenient(b"a*G!k="), b"hi");
        assert!(base64_lenient(b"!!!").is_empty());
    }

    #[test]
    fn query_replies_without_storing() {
        let mut g = Graphics::default();
        let out = run(&mut g, "i=31,s=1,v=1,a=q,t=d,f=24;AAAA");
        assert_eq!(out.response.as_deref(), Some("\x1b_Gi=31;OK\x1b\\"));
        assert!(g.is_empty());
        let out = run(&mut g, "i=31,s=2,v=2,a=q,t=d,f=24;AAAA");
        assert!(out.response.unwrap().contains("ENODATA"));
    }

    #[test]
    fn chunked_transmission_then_put() {
        let mut g = Graphics::default();
        // 2x1 RGB: six bytes in two chunks.
        assert_eq!(
            run(&mut g, "a=t,i=5,f=24,s=2,v=1,q=2,m=1;AAAA"),
            Outcome::default()
        );
        assert_eq!(run(&mut g, "m=0;AAAA"), Outcome::default());
        let image = g.image_by_id(5).unwrap();
        assert_eq!((image.width, image.height, image.pixels.len()), (2, 1, 8));

        let out = run(&mut g, "a=p,i=5,p=7,c=3,r=2");
        assert_eq!(out.response.as_deref(), Some("\x1b_Gi=5,p=7;OK\x1b\\"));
        assert_eq!(out.moved, Some((3, 2)));
        // The same placement id replaces the placement.
        let out = run(&mut g, "a=p,i=5,p=7,C=1,q=1");
        assert_eq!(
            out,
            Outcome {
                placed: true,
                ..Outcome::default()
            }
        );
        assert_eq!(g.placements().len(), 1);
    }

    #[test]
    fn put_of_missing_image_fails() {
        let mut g = Graphics::default();
        let out = run(&mut g, "a=p,i=9");
        assert!(out.response.unwrap().starts_with("\x1b_Gi=9;ENOENT"));
    }

    /// Standard base64 with padding.
    fn encode_base64(data: &[u8]) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    /// The start of a PNG file: its signature and header, declaring an
    /// RGBA image of `width` × `height`.
    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        data.extend(width.to_be_bytes());
        data.extend(height.to_be_bytes());
        data.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
        data
    }

    fn decodes_on_the_spot(command: &str) -> bool {
        Graphics::default()
            .command(command.as_bytes(), &ctx())
            .decode
            .is_none()
    }

    #[test]
    fn only_small_uncompressed_images_decode_on_the_spot() {
        assert!(decodes_on_the_spot("a=t,i=1,f=24,s=1,v=1;AAAA"));
        // A few bytes of zlib can stand for a huge image.
        assert!(!decodes_on_the_spot(
            "a=t,i=1,f=24,s=1,v=1,o=z;eJxjYGAAAAAEAAE="
        ));
        let small = encode_base64(&png_header(16, 16));
        assert!(decodes_on_the_spot(&format!("a=t,i=1,f=100;{small}")));
        let large = encode_base64(&png_header(10_000, 10_000));
        assert!(!decodes_on_the_spot(&format!("a=t,i=1,f=100;{large}")));
    }

    #[test]
    fn an_image_larger_than_the_quota_is_refused() {
        let command = Command {
            format: 32,
            width: MAX_SIDE,
            height: MAX_SIDE,
            ..Command::default()
        };
        let error = decode(&command, Vec::new()).expect_err("over the quota");
        assert!(error.starts_with("EFBIG"), "{error}");
    }

    #[test]
    fn files_under_proc_sys_and_dev_are_not_read() {
        // The build sandbox may lack some of them.
        let paths = ["/proc/self/status", "/sys/kernel", "/dev/null"];
        for path in paths.into_iter().filter(|p| Path::new(p).exists()) {
            let error = read_file(Path::new(path), 0, 0).expect_err(path);
            assert!(error.starts_with("EPERM"), "{path}: {error}");
        }
    }

    #[test]
    fn a_failed_numbered_transmission_replies_without_an_id() {
        let mut g = Graphics::default();
        let out = run(&mut g, "a=t,I=3,f=24,s=2,v=2;AAAA");
        assert_eq!(
            out.response.as_deref(),
            Some("\x1b_GI=3;ENODATA: insufficient image data\x1b\\")
        );
    }

    #[test]
    fn number_gets_an_id() {
        let mut g = Graphics::default();
        let out = run(&mut g, "a=t,I=3,f=24,s=1,v=1;AAAA");
        let response = out.response.unwrap();
        assert!(response.contains(",I=3;OK"), "{response}");
        assert!(!response.starts_with("\x1b_Gi=0"));
    }

    #[test]
    fn source_rect_sizes_the_placement() {
        let mut g = Graphics {
            cell: (10, 20),
            ..Graphics::default()
        };
        run(
            &mut g,
            "a=t,i=1,f=32,s=25,v=30,o=z;eJztwTEBAAAAwqD1T20ND6AAAIB3Awu4AAE=",
        );
        let out = run(&mut g, "a=p,i=1,x=5,w=100");
        assert_eq!(out.moved, Some((2, 2)));
        assert_eq!(g.placements()[0].source, [5, 0, 20, 30]);
        // Only rows: the width follows the aspect ratio, 40×60 pixels.
        let out = run(&mut g, "a=p,i=1,x=5,r=3");
        assert_eq!(out.moved, Some((4, 3)));
        assert_eq!(g.placements()[1].pixel_size(g.cell), (40.0, 60.0));
    }

    #[test]
    fn an_empty_source_rect_places_nothing() {
        let mut g = Graphics::default();
        run(&mut g, "a=t,i=1,f=24,s=1,v=1;AAAA");
        let out = run(&mut g, "a=p,i=1,x=1,c=2,r=3");
        assert_eq!(out.moved, None);
        assert!(g.placements().is_empty());
        let out = run(&mut g, "a=p,i=1,y=5");
        assert_eq!(out.moved, None);
        assert!(g.placements().is_empty());
    }

    #[test]
    fn cutting_an_empty_source_drops_the_placement() {
        let mut p = Placement {
            image: 1,
            id: 0,
            line: 0,
            col: 0,
            offset: (0, 0),
            source: [1, 0, 0, 1],
            cols: 2,
            rows: 3,
            z: 0,
            is_virtual: false,
            sixel: false,
            region: 0,
        };
        assert!(!p.cut(0..2, 0..2, (10, 20)));
    }

    #[test]
    fn delete_by_id_and_free_with_upper_case() {
        let mut g = Graphics::default();
        run(&mut g, "a=T,i=1,f=24,s=1,v=1;AAAA");
        run(&mut g, "a=T,i=2,f=24,s=1,v=1;AAAA");
        run(&mut g, "a=d,d=i,i=1");
        assert_eq!(g.placements().len(), 1);
        assert!(g.image_by_id(1).is_some());
        run(&mut g, "a=d,d=I,i=2");
        assert!(g.image_by_id(2).is_none());
        run(&mut g, "a=d,d=A");
        assert!(g.placements().is_empty());
    }

    #[test]
    fn anonymous_images_go_with_their_placements() {
        let mut g = Graphics::default();
        let out = run(&mut g, "a=T,f=24,s=1,v=1;AAAA");
        assert_eq!(out.response, None);
        assert!(!g.is_empty());
        run(&mut g, "a=d");
        assert!(g.is_empty());
    }

    #[test]
    fn scrolling_moves_and_drops_placements() {
        let mut g = Graphics::default();
        run(&mut g, "a=T,i=1,f=24,s=1,v=1;AAAA");
        g.shift(0, 3);
        assert_eq!(g.placements()[0].line, 3);
        g.scroll(2, 5, 1, &[]);
        assert_eq!(g.placements()[0].line, 2);
        g.scroll(2, 5, 1, &[]);
        assert!(g.placements().is_empty());
    }

    #[test]
    fn cutting_a_placement_keeps_its_scale_and_cuts_the_source_to_match() {
        let whole = Placement {
            image: 1,
            id: 0,
            line: 2,
            col: 1,
            offset: (0, 5),
            source: [0, 0, 40, 40],
            cols: 0,
            rows: 0,
            z: 0,
            is_virtual: false,
            sixel: false,
            region: 0,
        };
        // Shown at 40×40 pixels from (10, 45); the cut takes (20..40, 60..80).
        let mut p = whole;
        assert!(p.cut(3..4, 2..4, (10, 20)));
        assert_eq!((p.line, p.col, p.offset), (3, 2, (0, 0)));
        assert_eq!((p.source, p.cols, p.rows), ([10, 15, 20, 20], 2, 1));
        assert_eq!(p.pixel_size((10, 20)), (20.0, 20.0));
        // Scaled to 4×2 cells: halved in width, kept in height.
        let mut p = Placement {
            cols: 4,
            rows: 2,
            offset: (0, 0),
            ..whole
        };
        assert!(p.cut(2..3, 1..3, (10, 20)));
        assert_eq!((p.source, p.cols, p.rows), ([0, 0, 20, 20], 2, 1));
        // The end that the cut leaves alone stays as it was.
        let mut p = whole;
        assert!(p.cut(2..9, 2..9, (10, 20)));
        assert_eq!((p.source, p.cols, p.rows), ([10, 0, 30, 40], 0, 0));
        assert_eq!((p.line, p.col, p.offset), (2, 2, (0, 5)));
        assert!(!whole.clone().cut(0..2, 0..9, (10, 20)));
    }

    #[test]
    fn placeholder_cells_inherit_from_the_left() {
        let cell = Cell {
            c: PLACEHOLDER,
            fg: Color::Rgb(Rgb::new(0, 0, 42)),
            ..Cell::default()
        };
        let first = decode_placeholder(&cell, "\u{0305}\u{030D}\u{030E}", Color::Default, None);
        assert_eq!(
            first,
            PlaceholderCell {
                image: 2 << 24 | 42,
                placement: 0,
                row: 0,
                col: 1,
            }
        );
        let next = decode_placeholder(&cell, "", Color::Default, Some(first));
        assert_eq!((next.image, next.row, next.col), (first.image, 0, 2));
    }
}
