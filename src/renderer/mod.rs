//! Rendering: turns the screen into a list of textured quads.
//!
//! [`build`] is GPU-independent: it produces a [`Batch`] of vertices for
//! cell backgrounds, glyphs, decorations, the cursor and the input-method
//! preedit. [`gl`] uploads and draws it with OpenGL ES 3 on an EGL surface;
//! [`software`] draws it on the CPU into shared-memory buffers.

pub mod atlas;
pub mod gl;
pub mod label;
pub mod software;

use std::borrow::Cow;
use std::ops::Range;
use std::rc::Rc;

use atlas::Atlas;

use crate::color::Rgb;
use crate::config::Config;
use crate::file_marks::FileMarks;
use crate::font::{self, CellMetrics, Fonts, Style};
use crate::hints::Hints;
use crate::ime::Preedit;
use crate::search::{Matched, Matches};
use crate::selection::{Point, Selection};
use crate::shape::{Shaped, ShapedGlyph};
use crate::terminal::graphics::{self, PLACEHOLDER, PlaceholderCell};
use crate::terminal::scroll_region::{Orientation, Rect};
use crate::terminal::{Cell, Color, CursorShape, DefaultColors, Flags, Screen, Underline};

/// One of the two backends, which draw the same [`Batch`].
pub enum Renderer {
    Gpu(Box<gl::Renderer>),
    Cpu(Box<software::Renderer>),
}

impl Renderer {
    fn glyphs(&self) -> &Glyphs {
        match self {
            Renderer::Gpu(r) => &r.glyphs,
            Renderer::Cpu(r) => &r.glyphs,
        }
    }

    fn glyphs_mut(&mut self) -> &mut Glyphs {
        match self {
            Renderer::Gpu(r) => &mut r.glyphs,
            Renderer::Cpu(r) => &mut r.glyphs,
        }
    }

    #[must_use]
    pub fn cell(&self) -> CellMetrics {
        self.glyphs().fonts.metrics
    }

    /// Resizes the drawable, in physical pixels.
    pub fn resize(&mut self, size: (u32, u32)) {
        match self {
            Renderer::Gpu(r) => r.resize(size),
            Renderer::Cpu(r) => r.resize(size),
        }
    }

    /// Changes the font size; the glyph atlas starts over.
    pub fn set_font_size(&mut self, px: f32) {
        let glyphs = self.glyphs_mut();
        glyphs.fonts.set_size(px);
        glyphs.atlas.clear();
    }

    /// Replaces the fonts, after a config reload.
    pub fn set_fonts(&mut self, fonts: Fonts) {
        let glyphs = self.glyphs_mut();
        glyphs.fonts = fonts;
        glyphs.atlas.clear();
    }

    pub fn set_theme(&mut self, theme: Theme) {
        match self {
            Renderer::Gpu(r) => r.theme = theme,
            Renderer::Cpu(r) => r.theme = theme,
        }
    }

    /// Whether the last frame showed blinking text.
    #[must_use]
    pub fn blinking_text(&self) -> bool {
        match self {
            Renderer::Gpu(r) => r.layers.blinking_text,
            Renderer::Cpu(r) => r.layers.blinking_text,
        }
    }

    /// Draws and presents a frame (this commits the surface).
    pub fn draw(&mut self, frame: &Frame) -> Result<(), String> {
        match self {
            Renderer::Gpu(r) => r.draw(frame),
            Renderer::Cpu(r) => r.draw(frame),
        }
    }

    /// `text` on its own, in the window's font and default colors; see
    /// [`label::draw`].
    pub fn label(&mut self, text: &str, padding: u32, multiple: u32) -> label::Label {
        let (foreground, background) = match self {
            Renderer::Gpu(r) => (r.theme.foreground, r.theme.background),
            Renderer::Cpu(r) => (r.theme.foreground, r.theme.background),
        };
        let fonts = &mut self.glyphs_mut().fonts;
        label::draw(fonts, text, foreground, background, padding, multiple)
    }
}

/// The fonts and the atlas of glyphs rasterized from them, which each
/// backend keeps.
pub struct Glyphs {
    pub fonts: Fonts,
    pub atlas: Atlas,
}

impl Glyphs {
    /// Builds the frame's quads into `layers`, rasterizing the glyphs it
    /// needs with `store` (see [`Atlas::cache`]). When the atlas had to
    /// start over on the way, the quads placed before that point in the
    /// atlas are stale, so the frame is built again before anything is
    /// drawn: once per doubling of the atlas, and once more at its largest.
    pub fn build(
        &mut self,
        frame: &Frame,
        theme: &Theme,
        layers: &mut Layers,
        mut store: impl FnMut(u32, u32, u32, &font::Glyph),
    ) {
        // Each image doubling (up to 2 for coverage and 3 for color) and a
        // clear at the largest size take one more build: 7 at most. The
        // bound only guards against a bug.
        for _ in 0..16 {
            let metrics = self.fonts.metrics;
            build(
                frame,
                theme,
                metrics,
                &mut self.atlas.cache(&mut self.fonts, &mut store),
                layers,
            );
            if !self.atlas.take_overflowed() {
                break;
            }
        }
    }
}

/// The batches a frame is built in, kept from frame to frame so that
/// their vertex buffers are reused rather than grown again.
#[derive(Debug, Default)]
pub struct Layers {
    back: Batch,
    front: Batch,
    overlay: Batch,
    /// The finished frame, once built.
    pub batch: Batch,
    /// The frame shows blinking text, which needs redrawing as it blinks.
    pub blinking_text: bool,
    /// Shaping state and scratch text, kept so that their buffers are
    /// reused: they are filled for every row and clustered cell.
    shapes: RowShapes,
    cluster_text: String,
}

impl Layers {
    fn clear(&mut self) {
        self.blinking_text = false;
        for batch in [
            &mut self.back,
            &mut self.front,
            &mut self.overlay,
            &mut self.batch,
        ] {
            batch.vertices.clear();
            batch.images.clear();
        }
    }
}

/// How a cell stands out from the text around it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Highlight {
    None,
    /// Selected, or marked by Shift+click.
    Selected,
    /// A file marked for dragging out.
    Marked,
    /// A search match.
    Match,
    /// The match the search is at.
    CurrentMatch,
}

/// The colors and opacity a frame is drawn with.
#[derive(Debug, Clone)]
pub struct Theme {
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Rgb,
    /// Color of the character under a block cursor.
    pub cursor_text: Option<Rgb>,
    pub selection_foreground: Option<Rgb>,
    pub selection_background: Option<Rgb>,
    /// Colors of files marked for dragging; the background defaults to
    /// palette blue, the text to the default background.
    pub mark_foreground: Option<Rgb>,
    pub mark_background: Option<Rgb>,
    /// Colors of search matches; the background defaults to palette cyan,
    /// the text to the default background.
    pub search_foreground: Option<Rgb>,
    pub search_background: Option<Rgb>,
    /// Colors of the match the search is at; the background defaults to
    /// palette yellow, the text to the default background.
    pub search_current_foreground: Option<Rgb>,
    pub search_current_background: Option<Rgb>,
    pub palette: [Rgb; 16],
    pub bold_is_bright: bool,
    /// Opacity of the default background.
    pub opacity: f32,
    /// Also apply `opacity` to cells with an explicit background color.
    pub transparent_cells: bool,
    /// 256-color entries the program changed with OSC 4.
    pub overrides: [Option<Rgb>; 256],
}

impl Theme {
    /// The theme the config asks for, before any program changes colors.
    #[must_use]
    pub fn from_config(config: &Config) -> Theme {
        Theme {
            foreground: config.colors.foreground,
            background: config.colors.background,
            cursor: config.colors.cursor(),
            cursor_text: config.colors.cursor_text,
            selection_foreground: config.colors.selection_foreground,
            selection_background: config.colors.selection_background,
            mark_foreground: config.colors.mark_foreground,
            mark_background: config.colors.mark_background,
            search_foreground: config.colors.search_foreground,
            search_background: config.colors.search_background,
            search_current_foreground: config.colors.search_current_foreground,
            search_current_background: config.colors.search_current_background,
            palette: config.colors.palette(),
            bold_is_bright: config.terminal.bold_is_bright,
            opacity: config.window.opacity,
            transparent_cells: config.window.transparent_cell_backgrounds,
            overrides: [None; 256],
        }
    }

    /// The configured colors, as color queries report them.
    #[must_use]
    pub fn default_colors(&self) -> DefaultColors {
        DefaultColors {
            foreground: self.foreground,
            background: self.background,
            cursor: self.cursor,
            palette: std::array::from_fn(|i| self.indexed(i as u8)),
        }
    }

    /// The theme with the colors the program changed (OSC 4, 10, 11),
    /// and the default ones swapped in reverse video (DECSCNM).
    #[must_use]
    pub fn effective(&self, screen: &Screen) -> Cow<'_, Theme> {
        let colors = screen.color_overrides();
        let reverse = screen.modes.reverse_video;
        if colors.is_empty() && !reverse {
            return Cow::Borrowed(self);
        }
        let mut theme = self.clone();
        if let Some(c) = colors.foreground {
            theme.foreground = c;
        }
        if let Some(c) = colors.background {
            theme.background = c;
        }
        theme.overrides = colors.palette;
        if reverse {
            std::mem::swap(&mut theme.foreground, &mut theme.background);
        }
        Cow::Owned(theme)
    }

    /// Resolves a 256-color index.
    #[must_use]
    pub fn indexed(&self, i: u8) -> Rgb {
        if let Some(c) = self.overrides[usize::from(i)] {
            return c;
        }
        match i {
            0..=15 => self.palette[i as usize],
            16..=231 => {
                let i = i - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                Rgb::new(level(i / 36), level(i / 6 % 6), level(i % 6))
            }
            232..=255 => {
                let v = 8 + (i - 232) * 10;
                Rgb::new(v, v, v)
            }
        }
    }

    /// Final foreground and background of a cell. `block_cursor` is the
    /// cursor color when a block cursor covers the cell.
    #[must_use]
    pub fn cell_colors(
        &self,
        cell: &Cell,
        highlight: Highlight,
        block_cursor: Option<Rgb>,
    ) -> (Rgb, Rgb) {
        let mut fg = match cell.fg {
            Color::Default => self.foreground,
            Color::Indexed(i @ 0..=7)
                if self.bold_is_bright && cell.flags.contains(Flags::BOLD) =>
            {
                self.indexed(i + 8)
            }
            Color::Indexed(i) => self.indexed(i),
            Color::Rgb(rgb) => rgb,
        };
        let mut bg = match cell.bg {
            Color::Default => self.background,
            Color::Indexed(i) => self.indexed(i),
            Color::Rgb(rgb) => rgb,
        };
        if cell.flags.contains(Flags::DIM) {
            fg = blend(fg, bg, 0.66);
        }
        if cell.flags.contains(Flags::INVERSE) {
            std::mem::swap(&mut fg, &mut bg);
        }
        match highlight {
            Highlight::None => {}
            Highlight::Selected => {
                // Each selection color defaults to inverse video, like foot.
                let (inverse_fg, inverse_bg) = (bg, fg);
                fg = self.selection_foreground.unwrap_or(inverse_fg);
                bg = self.selection_background.unwrap_or(inverse_bg);
            }
            Highlight::Marked => {
                // The background reads on palette blue, where text often
                // is blue itself (directories in `ls`).
                fg = self.mark_foreground.unwrap_or(self.background);
                bg = self.mark_background.unwrap_or_else(|| self.indexed(4));
            }
            Highlight::Match => {
                fg = self.search_foreground.unwrap_or(self.background);
                bg = self.search_background.unwrap_or_else(|| self.indexed(6));
            }
            Highlight::CurrentMatch => {
                fg = self.search_current_foreground.unwrap_or(self.background);
                bg = self
                    .search_current_background
                    .unwrap_or_else(|| self.indexed(3));
            }
        }
        if let Some(cursor) = block_cursor {
            // Without a configured text color, the character takes the
            // cell's background, falling back to the default background
            // when that would make it invisible.
            fg = match self.cursor_text {
                Some(text) => text,
                None if bg == cursor => self.background,
                None => bg,
            };
            bg = cursor;
        }
        if cell.flags.contains(Flags::HIDDEN) {
            fg = bg;
        }
        (fg, bg)
    }
}

/// Mixes `a` into `b` with weight `t` for `a`.
fn blend(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let mix = |x: u8, y: u8| (f32::from(x) * t + f32::from(y) * (1.0 - t)).round() as u8;
    Rgb::new(mix(a.r, b.r), mix(a.g, b.g), mix(a.b, b.b))
}

/// A glyph's location in the atlas and placement relative to its cell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlyphInfo {
    /// Normalized texture coordinates: left, top, right, bottom.
    pub uv: [f32; 4],
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
    /// In the color (RGBA) atlas: drawn as is, not tinted.
    pub color: bool,
}

/// Where [`build`] gets glyphs: each backend caches them in its own atlas.
/// `None` means there is nothing to draw: a blank, a character no font
/// has, or a full atlas.
pub trait GlyphCache {
    /// The glyph for `c` in a one-cell slot, or a two-cell slot when `wide`.
    fn glyph(&mut self, c: char, style: Style, wide: bool) -> Option<GlyphInfo>;

    /// An underline bitmap of `style` spanning `cells` cells.
    fn underline(&mut self, style: Underline, cells: u32) -> Option<GlyphInfo>;

    /// The glyph for a grapheme cluster (a character with combining marks,
    /// or an emoji sequence).
    fn cluster(&mut self, text: &str, style: Style, wide: bool) -> Option<GlyphInfo>;

    /// How a word is drawn after shaping; see [`Fonts::shape`].
    fn shape(&mut self, text: &str, starts: &[usize], style: Style) -> Option<Rc<Shaped>>;

    /// A glyph that shaping chose, placed from the origin at the cell's
    /// left edge on the baseline.
    fn shaped(&mut self, glyph: &ShapedGlyph) -> Option<GlyphInfo>;
}

/// The glyphs a shaped cell draws.
#[derive(Debug, Clone)]
struct Drawn {
    /// A range of `RowShapes::glyphs`.
    glyphs: Range<usize>,
    /// The columns of the cell's word.
    word: Range<usize>,
}

/// The glyphs shaping puts in the cells of a row.
#[derive(Debug, Default)]
struct RowShapes {
    /// By column: `None` when the cell is drawn as it is without shaping.
    cols: Vec<Option<Drawn>>,
    glyphs: Vec<ShapedGlyph>,
    /// By column, the color of the cell's text, as it is drawn; `None`
    /// where it shows none (blinking text in its off phase).
    colors: Vec<Option<Rgb>>,
    /// The word being collected: its text, the byte offset each of its
    /// cells starts at, their columns, the column after it, and its style.
    text: String,
    starts: Vec<usize>,
    word_cols: Vec<usize>,
    word_end: usize,
    style: Style,
}

impl RowShapes {
    /// Shapes the words of a row: runs of cells in one style, which blanks
    /// and cells that show nothing (hidden text, image placeholders) end.
    fn shape(
        &mut self,
        screen: &Screen,
        cells: &[Cell],
        cols: usize,
        glyphs: &mut impl GlyphCache,
    ) {
        self.cols.clear();
        self.cols.resize(cols, None);
        self.glyphs.clear();
        self.colors.clear();
        self.colors.resize(cols, None);
        for (x, cell) in cells.iter().enumerate().take(cols) {
            // Part of the cell before them.
            if cell
                .flags
                .intersects(Flags::WIDE_SPACER | Flags::CONTINUATION)
            {
                continue;
            }
            let blank = cell.c == ' ' && screen.cluster(cell).is_empty();
            if blank || cell.flags.contains(Flags::HIDDEN) || cell.c == PLACEHOLDER {
                self.end_word(glyphs);
                continue;
            }
            let style = style_of(cell);
            if style != self.style {
                self.end_word(glyphs);
                self.style = style;
            }
            self.starts.push(self.text.len());
            self.word_cols.push(x);
            self.word_end = x + if cell.flags.contains(Flags::WIDE) {
                2
            } else {
                1
            };
            screen.cell_text(cell, &mut self.text);
        }
        self.end_word(glyphs);
    }

    fn end_word(&mut self, glyphs: &mut impl GlyphCache) {
        if !self.starts.is_empty()
            && let Some(shaped) = glyphs.shape(&self.text, &self.starts, self.style)
        {
            let base = self.glyphs.len();
            self.glyphs.extend_from_slice(&shaped.glyphs);
            let word = self.word_cols[0]..self.word_end.min(self.cols.len());
            for (cell, range) in shaped.cells.iter().enumerate() {
                if let Some(range) = range {
                    self.cols[self.word_cols[cell]] = Some(Drawn {
                        glyphs: base + range.start..base + range.end,
                        word: word.clone(),
                    });
                }
            }
        }
        self.text.clear();
        self.starts.clear();
        self.word_cols.clear();
    }

    /// Draws the shaped glyphs of the row whose top is at `y`, with the
    /// grid's left edge at `left`. Each piece of a glyph over a cell of its
    /// word takes that cell's text color, so a ligature partly under the
    /// cursor or the selection, or between two colors, shows each cell's
    /// colors. What sticks out of the word goes with its first or last cell.
    fn draw(&self, batch: &mut Batch, glyphs: &mut impl GlyphCache, left: f32, y: f32, cw: f32) {
        for (x, drawn) in self.cols.iter().enumerate() {
            let Some(drawn) = drawn else {
                continue;
            };
            let word = &drawn.word;
            for shaped in &self.glyphs[drawn.glyphs.clone()] {
                let Some(glyph) = glyphs.shaped(shaped) else {
                    continue;
                };
                let gx = left + x as f32 * cw + shaped.x as f32;
                let gy = y + shaped.y as f32;
                let ink_left = gx + glyph.left as f32;
                let ink_right = ink_left + glyph.width as f32;
                let col = |px: f32| ((px - left) / cw).max(0.0) as usize;
                let first = col(ink_left).clamp(word.start, word.end - 1);
                let last = col(ink_right.ceil() - 1.0).clamp(first, word.end - 1);
                for (c, &color) in (first..).zip(&self.colors[first..=last]) {
                    let Some(color) = color else {
                        continue;
                    };
                    let from = if c == word.start {
                        f32::NEG_INFINITY
                    } else {
                        left + c as f32 * cw
                    };
                    let to = if c + 1 == word.end {
                        f32::INFINITY
                    } else {
                        left + (c + 1) as f32 * cw
                    };
                    batch.glyph_part(gx, gy, &glyph, color, from..to);
                }
            }
        }
    }
}

/// Floats per vertex: position (2), texture coordinate (2), color (4), mode (1).
pub const VERTEX_FLOATS: usize = 9;

/// The quads of a frame, ready to upload: 6 vertices of
/// [`VERTEX_FLOATS`] floats each.
#[derive(Debug, Default)]
pub struct Batch {
    pub vertices: Vec<f32>,
    /// The image quads, in drawing order: the index of the first vertex
    /// and the image's uid.
    pub images: Vec<(usize, u64)>,
}

impl Batch {
    /// Adds a quad covering `[x, y, width, height]`; `mode` 0 is a solid
    /// color, 1 samples the glyph atlas at `uv`, 2 the color atlas, 3 an
    /// image.
    fn quad(&mut self, [x, y, w, h]: [f32; 4], uv: [f32; 4], color: Rgb, alpha: f32, mode: f32) {
        let [r, g, b] = color.to_f32();
        let [u0, v0, u1, v1] = uv;
        let corners = [
            (x, y, u0, v0),
            (x + w, y, u1, v0),
            (x, y + h, u0, v1),
            (x + w, y, u1, v0),
            (x + w, y + h, u1, v1),
            (x, y + h, u0, v1),
        ];
        for (px, py, u, v) in corners {
            self.vertices
                .extend_from_slice(&[px, py, u, v, r, g, b, alpha, mode]);
        }
    }

    /// Adds an opaque rectangle of `color`.
    pub fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: Rgb) {
        self.fill(x, y, w, h, color, 1.0);
    }

    /// A solid rectangle with the given opacity.
    pub fn fill(&mut self, x: f32, y: f32, w: f32, h: f32, color: Rgb, alpha: f32) {
        self.quad([x, y, w, h], [0.0; 4], color, alpha, 0.0);
    }

    /// A glyph at a cell's top-left corner; mode 1 tints a coverage
    /// bitmap with `color`, mode 2 draws a color emoji.
    pub fn glyph(&mut self, x: f32, y: f32, glyph: &GlyphInfo, color: Rgb) {
        let (w, h) = (glyph.width as f32, glyph.height as f32);
        let mode = if glyph.color { 2.0 } else { 1.0 };
        self.quad(
            [x + glyph.left as f32, y + glyph.top as f32, w, h],
            glyph.uv,
            color,
            1.0,
            mode,
        );
    }

    /// The part of a glyph drawn as by [`Batch::glyph`] that lies between
    /// `columns`, in pixels.
    fn glyph_part(&mut self, x: f32, y: f32, glyph: &GlyphInfo, color: Rgb, columns: Range<f32>) {
        let rect = [
            x + glyph.left as f32,
            y + glyph.top as f32,
            glyph.width as f32,
            glyph.height as f32,
        ];
        let clip = [columns.start, f32::NEG_INFINITY, columns.end, f32::INFINITY];
        let Some((rect, uv)) = cut_rect(rect, glyph.uv, clip, (0.0, 0.0)) else {
            return;
        };
        let mode = if glyph.color { 2.0 } else { 1.0 };
        self.quad(rect, uv, color, 1.0, mode);
    }

    /// Part of an image: `uv` normalized within it, drawn into `rect`.
    fn image(&mut self, rect: [f32; 4], uv: [f32; 4], uid: u64) {
        self.images.push((self.vertices.len() / VERTEX_FLOATS, uid));
        self.quad(rect, uv, Rgb::new(255, 255, 255), 1.0, 3.0);
    }

    #[cfg(test)]
    pub fn quads(&self) -> usize {
        self.vertices.len() / (6 * VERTEX_FLOATS)
    }

    fn append(&mut self, other: &Batch) {
        let base = self.vertices.len() / VERTEX_FLOATS;
        self.images
            .extend(other.images.iter().map(|&(first, uid)| (base + first, uid)));
        self.vertices.extend_from_slice(&other.vertices);
    }
}

/// Images with a z-index below this are drawn under cell backgrounds;
/// others below 0 between backgrounds and text, the rest over text.
const BELOW_BACKGROUNDS: i32 = i32::MIN / 2;

/// Part of an image to draw.
struct ImageQuad {
    z: i32,
    uid: u64,
    rect: [f32; 4],
    uv: [f32; 4],
    /// Part of a placement, not of a placeholder cell. A placement is
    /// already moved and cut to its scroll region, so the region doesn't
    /// move it again.
    is_placement: bool,
}

impl ImageQuad {
    /// The part of `source` (pixels of an image of `size`) drawn into
    /// `rect`, cut to `clip`; `None` when nothing is left.
    fn clipped(
        rect: [f32; 4],
        source: [f32; 4],
        size: (u32, u32),
        clip: [f32; 4],
    ) -> Option<([f32; 4], [f32; 4])> {
        let [sx, sy, sw, sh] = source;
        let (iw, ih) = (size.0 as f32, size.1 as f32);
        let uv = [sx / iw, sy / ih, (sx + sw) / iw, (sy + sh) / ih];
        let clip = [clip[0], clip[1], clip[0] + clip[2], clip[1] + clip[3]];
        cut_rect(rect, uv, clip, (0.0, 0.0))
    }
}

/// Moves `rect`, `[x, y, w, h]`, by `d` and cuts it to `clip`, `[left, top,
/// right, bottom]`, with the texture coordinates `uv`, `[u0, v0, u1, v1]`,
/// cut to match. `None` when nothing is left.
fn cut_rect(
    [x, y, w, h]: [f32; 4],
    [u0, v0, u1, v1]: [f32; 4],
    clip: [f32; 4],
    (dx, dy): (f32, f32),
) -> Option<([f32; 4], [f32; 4])> {
    let (x, y) = (x + dx, y + dy);
    let (cut_x0, cut_x1) = (x.max(clip[0]), (x + w).min(clip[2]));
    let (cut_y0, cut_y1) = (y.max(clip[1]), (y + h).min(clip[3]));
    // Also covers an empty `rect`, which would divide by zero below.
    if cut_x0 >= cut_x1 || cut_y0 >= cut_y1 {
        return None;
    }
    let u = |px: f32| u0 + (px - x) / w * (u1 - u0);
    let v = |py: f32| v0 + (py - y) / h * (v1 - v0);
    Some((
        [cut_x0, cut_y0, cut_x1 - cut_x0, cut_y1 - cut_y0],
        [u(cut_x0), v(cut_y0), u(cut_x1), v(cut_y1)],
    ))
}

impl ImageQuad {
    /// Cuts the quad to the rows between the `(top, bottom)` pixel lines.
    /// Returns whether anything is left.
    fn clip_rows(&mut self, (top, bottom): (f32, f32)) -> bool {
        self.shift_clip([f32::NEG_INFINITY, top, f32::INFINITY, bottom], (0.0, 0.0))
    }

    /// Moves the quad by `d` pixels and cuts it to `clip`, `[left, top,
    /// right, bottom]`. Returns whether anything is left.
    fn shift_clip(&mut self, clip: [f32; 4], d: (f32, f32)) -> bool {
        let Some((rect, uv)) = cut_rect(self.rect, self.uv, clip, d) else {
            return false;
        };
        (self.rect, self.uv) = (rect, uv);
        true
    }

    /// Moves a quad that is in the rectangle `clip` by `d` and cuts it to
    /// the rectangle; those outside it, and placements, stay as they
    /// are. Returns whether anything is left.
    fn shift_into(&mut self, clip: [f32; 4], d: (f32, f32)) -> bool {
        let [x, y, w, h] = self.rect;
        self.is_placement || !in_rect([x, y, x + w, y + h], clip) || self.shift_clip(clip, d)
    }
}

/// The parts of images that placements show on the visible rows.
fn placement_quads(
    frame: &Frame,
    m: CellMetrics,
    regions: &[RegionDraw],
    out: &mut Vec<ImageQuad>,
) {
    let screen = frame.screen;
    let images = screen.graphics();
    let (cw, ch) = (m.width as f32, m.height as f32);
    let (ox, oy) = (frame.origin.0 as f32, frame.origin.1 as f32);
    let clip = [ox, oy, screen.cols() as f32 * cw, screen.rows() as f32 * ch];
    // The line shown in the top row.
    let top = screen.grid().scrolled as i64 - screen.display_offset() as i64;
    let placed = images.placements().iter().filter(|p| !p.is_virtual);
    for p in placed {
        let Some(image) = images.image(p.image) else {
            continue;
        };
        let (dx, dy) = (p.offset.0 as f32, p.offset.1 as f32);
        let x = ox + p.col as f32 * cw + dx;
        let y = oy + frame.scroll_px as f32 + (p.line - top) as f32 * ch + dy;
        let [sx, sy, sw, sh] = p.source.map(|v| v as f32);
        let (w, h) = p.pixel_size((m.width, m.height));
        // An image that moves with a region is moved with it and cut to
        // its rectangle.
        let region = regions.iter().find(|r| p.region != 0 && r.id == p.region);
        let (rect, clip) = match region {
            Some(r) => (
                [x + r.d.0, y + r.d.1, w, h],
                [
                    r.clip[0],
                    r.clip[1],
                    r.clip[2] - r.clip[0],
                    r.clip[3] - r.clip[1],
                ],
            ),
            None => ([x, y, w, h], clip),
        };
        if let Some((rect, uv)) =
            ImageQuad::clipped(rect, [sx, sy, sw, sh], (image.width, image.height), clip)
        {
            out.push(ImageQuad {
                z: p.z,
                uid: image.uid,
                rect,
                uv,
                is_placement: true,
            });
        }
    }
}

/// The part of an image a placeholder cell at `(px, py)` shows. The image
/// is fit into its virtual placement's cells, keeping its aspect ratio, and
/// centered.
fn placeholder_quad(
    screen: &Screen,
    cell: PlaceholderCell,
    (px, py): (f32, f32),
    m: CellMetrics,
) -> Option<ImageQuad> {
    let images = screen.graphics();
    let image = images.image_by_id(cell.image)?;
    let (cw, ch) = (m.width as f32, m.height as f32);
    let placement = images.virtual_placement(image.uid, cell.placement);
    let source = placement.map_or([0, 0, image.width, image.height], |p| p.source);
    let (cols, rows) = match placement {
        Some(p) => p.size_in_cells((m.width, m.height)),
        None => (
            image.width.div_ceil(m.width.max(1)),
            image.height.div_ceil(m.height.max(1)),
        ),
    };
    let [sx, sy, sw, sh] = source.map(|v| v as f32);
    // Nothing to show, and the scale below would be NaN.
    if sw <= 0.0 || sh <= 0.0 {
        return None;
    }
    let (bw, bh) = (cols as f32 * cw, rows as f32 * ch);
    let scale = (bw / sw).min(bh / sh);
    let (w, h) = (sw * scale, sh * scale);
    // The image's rectangle with this cell's top-left corner at (px, py).
    let x = px - cell.col as f32 * cw + (bw - w) / 2.0;
    let y = py - cell.row as f32 * ch + (bh - h) / 2.0;
    let (rect, uv) = ImageQuad::clipped(
        [x, y, w, h],
        [sx, sy, sw, sh],
        (image.width, image.height),
        [px, py, cw, ch],
    )?;
    Some(ImageQuad {
        z: placement.map_or(0, |p| p.z),
        uid: image.uid,
        rect,
        uv,
        is_placement: false,
    })
}

/// Everything besides the screen that affects what is drawn.
pub struct Frame<'frame> {
    pub screen: &'frame Screen,
    pub selection: Option<&'frame Selection>,
    pub preedit: Option<&'frame Preedit>,
    pub focused: bool,
    /// Grid origin in physical pixels.
    pub origin: (u32, u32),
    /// How far the grid is drawn down from its place, in physical pixels,
    /// less than a cell height; the part of the line above the top row
    /// shows in the gap. The overlays stay where they are.
    pub scroll_px: u32,
    /// First and last cell of a link to underline (Ctrl is held over it).
    pub link: Option<(Point, Point)>,
    /// A cell marked by Shift+click, drawn like the selection.
    pub mark: Option<Point>,
    /// Files marked for dragging out.
    pub file_marks: Option<&'frame FileMarks>,
    /// The search matches in view, while searching.
    pub matches: Option<&'frame Matches>,
    /// The vi mode cursor, drawn as a block instead of the terminal's.
    pub vi_cursor: Option<Point>,
    /// A short label drawn in the top-right corner, such as vi mode's.
    pub label: Option<&'frame str>,
    /// The search bar's text, drawn over the bottom row while searching.
    pub search: Option<&'frame str>,
    /// Hint labels, drawn over the start of their targets.
    pub hints: Option<&'frame Hints>,
    /// The lines of a dialog, the first a title, drawn in a box in the
    /// middle of the window over everything else.
    pub dialog: Option<&'frame [String]>,
    /// A blinking cursor is in its off phase.
    pub cursor_blinked_off: bool,
    /// Blinking text (SGR 5 and 6) is in its off phase.
    pub text_blinked_off: bool,
}

/// The width of a beam cursor for a line `stroke` pixels thick.
fn beam_width(stroke: f32) -> f32 {
    (stroke * 2.0).max(1.0)
}

fn style_of(cell: &Cell) -> Style {
    Style::new(
        cell.flags.contains(Flags::BOLD),
        cell.flags.contains(Flags::ITALIC),
    )
}

/// The floats of a quad in [`Batch::vertices`].
const QUAD: usize = 6 * VERTEX_FLOATS;

/// Cuts the quads in `vertices` (see [`Batch::quad`]) from the float at
/// `from` on to the rows between the `(top, bottom)` pixel lines, adjusting
/// texture coordinates, and drops those left with nothing. Most frames have
/// nothing to cut, so it first looks and moves nothing then.
fn clip_rows(vertices: &mut Vec<f32>, from: usize, (top, bottom): (f32, f32)) {
    let crosses = |quad: &[f32; QUAD]| quad[1] < top || quad[4 * VERTEX_FLOATS + 1] > bottom;
    if vertices[from..].as_chunks::<QUAD>().0.iter().any(crosses) {
        let all = [f32::NEG_INFINITY, top, f32::INFINITY, bottom];
        shift_quads(vertices, from, all, (0.0, 0.0), false);
    }
}

/// Moves the quads in `vertices` (see [`Batch::quad`]) from the float at
/// `from` on by `d` pixels, and cuts them to `clip`, `[left, top, right,
/// bottom]`, adjusting texture coordinates; those left with nothing are
/// dropped. With `inside_only`, only the quads whose center is in `clip`
/// are moved and cut.
fn shift_quads(
    vertices: &mut Vec<f32>,
    from: usize,
    clip: [f32; 4],
    (dx, dy): (f32, f32),
    inside_only: bool,
) {
    // The side of the quad each of its 6 vertices is on, as in
    // [`Batch::quad`]: (0 left, 1 right; 0 top, 1 bottom).
    const CORNERS: [(usize, usize); 6] = [(0, 0), (1, 0), (0, 1), (1, 0), (1, 1), (0, 1)];
    let mut kept = from;
    for start in (from..vertices.len()).step_by(QUAD) {
        let at = |i: usize, field: usize| start + i * VERTEX_FLOATS + field;
        let (x0, y0) = (vertices[at(0, 0)], vertices[at(0, 1)]);
        let (x1, y1) = (vertices[at(4, 0)], vertices[at(4, 1)]);
        if inside_only && !in_rect([x0, y0, x1, y1], clip) {
            vertices.copy_within(start..start + QUAD, kept);
            kept += QUAD;
            continue;
        }
        let uv = [
            vertices[at(0, 2)],
            vertices[at(0, 3)],
            vertices[at(4, 2)],
            vertices[at(4, 3)],
        ];
        let Some(([x, y, w, h], [u0, v0, u1, v1])) =
            cut_rect([x0, y0, x1 - x0, y1 - y0], uv, clip, (dx, dy))
        else {
            continue;
        };
        let (xs, ys, us, vs) = ([x, x + w], [y, y + h], [u0, u1], [v0, v1]);
        for (i, (sx, sy)) in CORNERS.into_iter().enumerate() {
            vertices[at(i, 0)] = xs[sx];
            vertices[at(i, 1)] = ys[sy];
            vertices[at(i, 2)] = us[sx];
            vertices[at(i, 3)] = vs[sy];
        }
        vertices.copy_within(start..start + QUAD, kept);
        kept += QUAD;
    }
    vertices.truncate(kept);
}

/// Whether the quad `[x0, y0, x1, y1]` belongs to the rectangle `clip`, `[left,
/// top, right, bottom]`: its center is in it, or its top-left corner is, as a
/// wide character's cell at the last column has its center on the edge.
fn in_rect([x0, y0, x1, y1]: [f32; 4], [left, top, right, bottom]: [f32; 4]) -> bool {
    let inside = |at: f32, first: f32, last: f32| at >= first && at < last;
    let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    (inside(cx, left, right) || inside(x0, left, right))
        && (inside(cy, top, bottom) || inside(y0, top, bottom))
}

/// A scroll region as drawn: where its rectangle is, how far its cells are
/// moved and the line partly shown at its edge.
struct RegionDraw<'a> {
    id: u32,
    rect: Rect,
    /// `[left, top, right, bottom]` in pixels.
    clip: [f32; 4],
    /// How far the cells are moved, in pixels.
    d: (f32, f32),
    horizontal: bool,
    edge: Option<&'a [Cell]>,
}

impl RegionDraw<'_> {
    fn moves(&self) -> bool {
        self.d != (0.0, 0.0)
    }
}

/// The scroll regions of the frame. A region's rows are rows of the screen,
/// which the view shows `display_offset` rows and `scroll_px` pixels lower
/// while it is scrolled, so the rectangle moves with them, is cut to the
/// grid, and the cells are moved by the offset as at the bottom.
fn region_draws<'a>(frame: &Frame<'a>, m: CellMetrics) -> Vec<RegionDraw<'a>> {
    let screen = frame.screen;
    let (cw, ch) = (m.width as f32, m.height as f32);
    // How far down the view has moved the lines the regions cover.
    let down = screen.display_offset() as f32 * ch + frame.scroll_px as f32;
    let (ox, oy) = (frame.origin.0 as f32, frame.origin.1 as f32 + down);
    let grid_bottom = frame.origin.1 as f32 + screen.rows() as f32 * ch;
    screen
        .scroll_regions()
        .iter()
        .map(|region| {
            let rect = region.rect();
            let horizontal = region.orientation() == Orientation::Horizontal;
            let offset = region.offset() as f32;
            let (left, top) = (ox + rect.col as f32 * cw, oy + rect.row as f32 * ch);
            RegionDraw {
                id: region.id(),
                rect,
                clip: [
                    left,
                    top,
                    left + rect.cols as f32 * cw,
                    // Scrolled, the rectangle may reach below the grid.
                    (top + rect.rows as f32 * ch).min(grid_bottom),
                ],
                d: if horizontal {
                    (offset, 0.0)
                } else {
                    (0.0, offset)
                },
                horizontal,
                edge: screen.scroll_region_edge(region),
            }
        })
        .collect()
}

/// Turns a frame into quads, in `layers.batch`: cell backgrounds, then
/// glyphs, decorations and the cursor. Images go under the backgrounds,
/// under the text or over it, by z-index.
pub fn build(
    frame: &Frame,
    theme: &Theme,
    m: CellMetrics,
    glyphs: &mut impl GlyphCache,
    layers: &mut Layers,
) {
    let screen = frame.screen;
    let (cw, ch) = (m.width as f32, m.height as f32);
    let (ox, oy) = (frame.origin.0 as f32, frame.origin.1 as f32);
    let stroke = m.stroke as f32;
    layers.clear();
    let Layers {
        back,
        front,
        overlay,
        batch,
        blinking_text,
        shapes,
        cluster_text,
    } = layers;

    let cursor_visible = screen.cursor_visible()
        && !frame.cursor_blinked_off
        && frame.preedit.is_none()
        && frame.vi_cursor.is_none();
    let (cursor_row, cursor_col) = screen.cursor();
    let block_cursor =
        cursor_visible && frame.focused && screen.cursor_style().shape == CursorShape::Block;
    let cursor_color = screen.cursor_color().unwrap_or(theme.cursor);
    let offset = screen.display_offset() as isize;
    let mut images = Vec::new();
    let regions = region_draws(frame, m);
    if !screen.graphics().is_empty() {
        placement_quads(frame, m, &regions, &mut images);
    }

    let cursor_at = |line: isize, row: isize, col: usize| match frame.vi_cursor {
        Some(vi) => vi == Point { line, col },
        None => block_cursor && row == cursor_row as isize && col == cursor_col,
    };
    let shift = frame.scroll_px as f32;
    // How far down the view has moved the screen's rows.
    let down = offset as f32 * ch + shift;

    // Draws one line of `cells` with its top at `py`, into `back` and
    // `front`. `cursor_y` is the row to compare the cursor's with; `edge`
    // lines show no images of their own.
    let mut draw_line = |cells: &[Cell],
                         line: isize,
                         cursor_y: isize,
                         py: f32,
                         back: &mut Batch,
                         front: &mut Batch,
                         images: &mut Vec<ImageQuad>,
                         edge: bool,
                         columns: Range<usize>| {
        shapes.shape(screen, cells, screen.cols(), glyphs);
        // The placeholder cell to the left, which the next one continues.
        let mut placeholder: Option<PlaceholderCell> = None;
        for x in columns {
            let cell = cells.get(x).copied().unwrap_or_default();
            if cell.flags.contains(Flags::WIDE_SPACER) {
                continue;
            }
            // Default (one comparison) for nearly every cell.
            let extra = screen.extra(&cell);
            let shown = (cell.c == PLACEHOLDER && !edge).then(|| {
                let decoded = graphics::decode_placeholder(
                    &cell,
                    screen.cluster(&cell),
                    extra.underline_color,
                    placeholder,
                );
                let px = ox + x as f32 * cw;
                images.extend(placeholder_quad(screen, decoded, (px, py), m));
                decoded
            });
            placeholder = shown;
            let span = if cell.flags.contains(Flags::WIDE) {
                2.0
            } else {
                1.0
            };
            let point = Point { line, col: x };
            let matched = frame.matches.and_then(|m| m.at(point));
            let highlight = if matched == Some(Matched::Current) {
                // Over the selection, which holds the same match.
                Highlight::CurrentMatch
            } else if frame.selection.is_some_and(|s| s.contains(point))
                || frame.mark == Some(point)
            {
                Highlight::Selected
            } else if matched == Some(Matched::Other) {
                Highlight::Match
            } else if frame.file_marks.is_some_and(|m| m.at(point).is_some()) {
                Highlight::Marked
            } else {
                Highlight::None
            };
            let selected = highlight != Highlight::None;
            // The cursor may sit on the right half of a wide character,
            // which is then drawn as the cursor whole.
            let is_cursor =
                cursor_at(line, cursor_y, x) || (span > 1.0 && cursor_at(line, cursor_y, x + 1));
            let (fg, bg) = theme.cell_colors(&cell, highlight, is_cursor.then_some(cursor_color));
            let px = ox + x as f32 * cw;
            // Blinking text that shows something; the cursor keeps its
            // character.
            let blinks = cell.flags.contains(Flags::BLINK)
                && !cell.flags.intersects(Flags::HIDDEN | Flags::CONTINUATION)
                && cell.c != PLACEHOLDER
                && (cell.c != ' '
                    || extra.cluster != 0
                    || cell.flags.underline() != Underline::None
                    || cell.flags.contains(Flags::STRIKE));
            *blinking_text |= blinks;
            let blinked_off = blinks && frame.text_blinked_off && !is_cursor;
            let text_color = (!blinked_off).then_some(fg);
            shapes.colors[x] = text_color;
            if span > 1.0 && x + 1 < shapes.colors.len() {
                shapes.colors[x + 1] = text_color;
            }

            // Whether the program chose this background, as opposed to the
            // default one showing through. This depends on how the cell was
            // set, not on the color: themes often paint the same color as
            // the configured background, and that should stay opaque.
            let explicit_bg = cell.bg != Color::Default
                || cell.flags.contains(Flags::INVERSE)
                || selected
                || is_cursor;
            if explicit_bg {
                // Selection and cursor stay opaque so they remain visible.
                let alpha = if theme.transparent_cells && !selected && !is_cursor {
                    theme.opacity
                } else {
                    1.0
                };
                back.fill(px, py, cw * span, ch, bg, alpha);
            }
            // Off, blinking text leaves only its background: decorations in
            // the background color would show over a translucent one.
            if blinked_off {
                continue;
            }
            let glyph = if cell.flags.intersects(Flags::HIDDEN | Flags::CONTINUATION)
                || cell.c == PLACEHOLDER
            {
                None
            } else if shapes.cols[x].is_some() {
                // Drawn with the rest of the row's shaped glyphs, below.
                None
            } else if extra.cluster != 0 {
                cluster_text.clear();
                screen.cell_text(&cell, cluster_text);
                // Emoji sequences span several cells; draw them two wide.
                let wide = span > 1.0
                    || cells
                        .get(x + 1)
                        .is_some_and(|c| c.flags.contains(Flags::CONTINUATION));
                glyphs.cluster(cluster_text, style_of(&cell), wide)
            } else if cell.c != ' ' {
                // A Nerd Font icon followed by a space gets both cells, as in
                // kitty and Ghostty; otherwise it is shrunk to fit its own.
                let wide = span > 1.0
                    || font::is_icon(cell.c)
                        && cells.get(x + 1).is_some_and(|next| {
                            next.c == ' '
                                && screen.cluster(next).is_empty()
                                && !next.flags.intersects(Flags::WIDE | Flags::WIDE_SPACER)
                        });
                glyphs.glyph(cell.c, style_of(&cell), wide)
            } else {
                None
            };
            if let Some(glyph) = glyph {
                front.glyph(px, py, &glyph, fg);
            }
            let underline = cell.flags.underline();
            if underline != Underline::None
                && let Some(glyph) = glyphs.underline(underline, span as u32)
            {
                let color = match extra.underline_color {
                    Color::Default => fg,
                    Color::Indexed(i) => theme.indexed(i),
                    Color::Rgb(rgb) => rgb,
                };
                front.glyph(px, py, &glyph, color);
            }
            let point = Point { line, col: x };
            if underline == Underline::None
                && frame
                    .link
                    .is_some_and(|(start, end)| start <= point && point <= end)
            {
                front.rect(px, py + m.underline as f32, cw * span, stroke, fg);
            }
            if cell.flags.contains(Flags::STRIKE) {
                let mid = (m.baseline as f32 * 0.65).round();
                front.rect(px, py + mid, cw * span, stroke, fg);
            }
        }
        shapes.draw(front, glyphs, ox, py, cw);
    };

    let grid = (oy, oy + screen.rows() as f32 * ch);
    // With a shifted grid, the line above the top row shows in the gap.
    let first = if frame.scroll_px > 0 { -1 } else { 0 };
    for y in first..screen.rows() as isize {
        let row = if y < 0 {
            match screen.row_at(y - offset) {
                Some(row) => row,
                None => continue,
            }
        } else {
            screen.visible_row(y as usize)
        };
        let py = oy + shift + y as f32 * ch;
        let (b0, f0) = (back.vertices.len(), front.vertices.len());
        draw_line(
            row.cells(),
            y - offset,
            y,
            py,
            back,
            front,
            &mut images,
            false,
            0..screen.cols(),
        );
        // Of a shifted grid, the first and last lines (and glyphs sticking
        // out of any) leave it; cutting each line as it is drawn, the rest
        // of the quads aren't looked at again.
        if frame.scroll_px > 0 {
            clip_rows(&mut back.vertices, b0, grid);
            clip_rows(&mut front.vertices, f0, grid);
        }
    }

    let cursor_from = front.vertices.len();
    if cursor_visible && !block_cursor {
        // On the right half of a wide character, the cursor covers the
        // whole character.
        let cells = screen.visible_row(cursor_row).cells();
        let mut col = cursor_col;
        if col > 0
            && cells
                .get(col)
                .is_some_and(|c| c.flags.contains(Flags::WIDE_SPACER))
        {
            col -= 1;
        }
        let span = if cells
            .get(col)
            .is_some_and(|c| c.flags.contains(Flags::WIDE))
        {
            2.0
        } else {
            1.0
        };
        let (px, py) = (ox + col as f32 * cw, oy + shift + cursor_row as f32 * ch);
        let (width, beam) = (cw * span, beam_width(stroke).min(cw));
        match (frame.focused, screen.cursor_style().shape) {
            (true, CursorShape::Beam) => front.rect(px, py, beam, ch, cursor_color),
            (true, CursorShape::Underline) => {
                front.rect(px, py + ch - beam, width, beam, cursor_color)
            }
            _ => {
                // Hollow block for an unfocused window.
                front.rect(px, py, width, stroke, cursor_color);
                front.rect(px, py + ch - stroke, width, stroke, cursor_color);
                front.rect(px, py, stroke, ch, cursor_color);
                front.rect(px + width - stroke, py, stroke, ch, cursor_color);
            }
        }
        if frame.scroll_px > 0 {
            clip_rows(&mut front.vertices, cursor_from, grid);
        }
    }

    // Scroll regions: the cells in a region's rectangle move by its offset
    // and are cut to it, and the line partly shown at its edge is drawn.
    for r in regions.iter().filter(|r| r.moves()) {
        shift_quads(&mut back.vertices, 0, r.clip, r.d, true);
        shift_quads(&mut front.vertices, 0, r.clip, r.d, true);
        images.retain_mut(|i| i.shift_into(r.clip, r.d));
    }
    let mut edge_cells = Vec::new();
    for r in regions.iter().filter(|r| r.moves()) {
        let Some(edge) = r.edge else {
            continue;
        };
        edge_cells.clear();
        edge_cells.resize(screen.cols(), Cell::default());
        let region = r.rect;
        let (b0, f0) = (back.vertices.len(), front.vertices.len());
        if r.horizontal {
            // The line before is the column left of the rectangle, the one
            // after it the column right of it; each cell is drawn in the
            // rectangle's first column (the only one drawn), then moved there.
            let column = if r.d.0 > 0.0 {
                -cw
            } else {
                region.cols as f32 * cw
            };
            for (j, cell) in edge.iter().enumerate().take(region.rows) {
                edge_cells[region.col] = *cell;
                let py = oy + down + (region.row + j) as f32 * ch;
                draw_line(
                    &edge_cells,
                    isize::MIN,
                    isize::MIN,
                    py,
                    back,
                    front,
                    &mut images,
                    true,
                    region.col..region.col + 1,
                );
            }
            let d = (r.d.0 + column, 0.0);
            shift_quads(&mut back.vertices, b0, r.clip, d, false);
            shift_quads(&mut front.vertices, f0, r.clip, d, false);
        } else {
            let first = region.col;
            let width = edge.len().min(region.cols);
            edge_cells[first..first + width].copy_from_slice(&edge[..width]);
            let row = if r.d.1 > 0.0 {
                region.row as f32 - 1.0
            } else {
                (region.row + region.rows) as f32
            };
            draw_line(
                &edge_cells,
                isize::MIN,
                isize::MIN,
                oy + down + row * ch,
                back,
                front,
                &mut images,
                true,
                first..first + width,
            );
            shift_quads(&mut back.vertices, b0, r.clip, r.d, false);
            shift_quads(&mut front.vertices, f0, r.clip, r.d, false);
        }
    }

    if frame.scroll_px > 0 {
        images.retain_mut(|image| image.clip_rows(grid));
    }

    if let Some(hints) = frame.hints {
        draw_hints(overlay, hints, frame, theme, m, glyphs);
    }
    if let Some(label) = frame.label {
        draw_label(overlay, label, frame, theme, m, glyphs);
    }
    if let Some(text) = frame.search {
        draw_search_bar(overlay, text, frame, theme, m, glyphs);
    } else if let Some(preedit) = frame.preedit {
        draw_preedit(overlay, preedit, frame, theme, cursor_color, m, glyphs);
    }
    if let Some(lines) = frame.dialog {
        draw_dialog(overlay, lines, frame, theme, m, glyphs);
    }

    // Images go in three layers by z-index: under the cell backgrounds,
    // under the text, and over it; in placement order within a z-index.
    images.sort_by_key(|i| i.z);
    let mut images = images.into_iter().peekable();
    for (layer, end) in [(&*back, BELOW_BACKGROUNDS), (front, 0), (overlay, i32::MAX)] {
        while let Some(image) = images.next_if(|i| i.z < end) {
            batch.image(image.rect, image.uv, image.uid);
        }
        batch.append(layer);
    }
    for image in images {
        batch.image(image.rect, image.uv, image.uid);
    }
}

/// Draws the labels of the hints over the first cells of their targets,
/// without what was typed of them, in the background color on palette
/// yellow. Labels are cut off at the end of the row.
fn draw_hints(
    batch: &mut Batch,
    hints: &Hints,
    frame: &Frame,
    theme: &Theme,
    m: CellMetrics,
    glyphs: &mut impl GlyphCache,
) {
    let screen = frame.screen;
    let offset = screen.display_offset() as isize;
    let (cw, ch) = (m.width as f32, m.height as f32);
    for (hint, typed) in hints.visible() {
        let start = hint.target.start;
        let row = start.line + offset;
        if !(0..screen.rows() as isize).contains(&row) {
            continue;
        }
        let rest = &hint.label[typed..];
        let width = rest.len().min(screen.cols().saturating_sub(start.col));
        let px = frame.origin.0 as f32 + start.col as f32 * cw;
        let py = frame.origin.1 as f32 + row as f32 * ch;
        batch.rect(px, py, width as f32 * cw, ch, theme.indexed(3));
        for (i, c) in rest.chars().take(width).enumerate() {
            if let Some(glyph) = glyphs.glyph(c, Style::Bold, false) {
                batch.glyph(px + i as f32 * cw, py, &glyph, theme.background);
            }
        }
    }
}

/// Draws `text` over the right end of the top row, in inverse colors.
fn draw_label(
    batch: &mut Batch,
    text: &str,
    frame: &Frame,
    theme: &Theme,
    m: CellMetrics,
    glyphs: &mut impl GlyphCache,
) {
    use unicode_width::UnicodeWidthChar;
    let cols = frame.screen.cols();
    let width: usize = text.chars().filter_map(|c| c.width()).sum();
    // A cell of padding on each side.
    let start = cols.saturating_sub(width + 2);
    let (cw, ch) = (m.width as f32, m.height as f32);
    let x = |col: usize| frame.origin.0 as f32 + col as f32 * cw;
    let py = frame.origin.1 as f32;
    batch.rect(
        x(start),
        py,
        (cols - start) as f32 * cw,
        ch,
        theme.foreground,
    );
    draw_text(
        batch,
        glyphs,
        text,
        (Style::Bold, theme.background),
        start + 1..cols,
        (frame.origin.0 as f32, py, cw),
    );
}

/// Draws `text` from column `cols.start`, stopping before it would pass
/// `cols.end`, with the left edge of column 0 and the top and cell width in
/// `(x0, y, cw)`. Returns the column after the last character drawn.
fn draw_text(
    batch: &mut Batch,
    glyphs: &mut impl GlyphCache,
    text: &str,
    (style, color): (Style, Rgb),
    cols: Range<usize>,
    (x0, y, cw): (f32, f32, f32),
) -> usize {
    use unicode_width::UnicodeWidthChar;
    let mut col = cols.start;
    for c in text.chars() {
        let width = c.width().unwrap_or(0);
        if width == 0 {
            continue;
        }
        if col + width > cols.end {
            break;
        }
        if c != ' '
            && let Some(glyph) = glyphs.glyph(c, style, width == 2)
        {
            batch.glyph(x0 + col as f32 * cw, y, &glyph, color);
        }
        col += width;
    }
    col
}

/// Draws a dialog's `lines`, the first in bold, centered in a box in the
/// middle of the window. In a window too small for it, blank lines go
/// first, and then what doesn't fit is cut off.
fn draw_dialog(
    batch: &mut Batch,
    lines: &[String],
    frame: &Frame,
    theme: &Theme,
    m: CellMetrics,
    glyphs: &mut impl GlyphCache,
) {
    use unicode_width::UnicodeWidthChar;
    let width = |text: &str| text.chars().filter_map(|c| c.width()).sum::<usize>();
    let (cols, rows) = (frame.screen.cols(), frame.screen.rows());
    // A blank row above and below, and two blank columns on each side.
    let wanted = lines.len() + 2;
    let roomy = rows >= wanted;
    let box_cols = (lines.iter().map(|l| width(l)).max().unwrap_or(0) + 4).min(cols);
    let shown = lines.iter().filter(|l| roomy || !l.is_empty());
    let box_rows = if roomy {
        wanted
    } else {
        shown.clone().count().min(rows)
    };
    let (left, top) = ((cols - box_cols) / 2, (rows - box_rows) / 2);

    let (cw, ch) = (m.width as f32, m.height as f32);
    let stroke = m.stroke as f32;
    let x = |col: usize| frame.origin.0 as f32 + col as f32 * cw;
    let y = |row: usize| frame.origin.1 as f32 + row as f32 * ch;
    let (px, py) = (x(left), y(top));
    let (w, h) = (box_cols as f32 * cw, box_rows as f32 * ch);
    batch.rect(px, py, w, h, theme.background);
    batch.rect(px, py, w, stroke, theme.foreground);
    batch.rect(px, py + h - stroke, w, stroke, theme.foreground);
    batch.rect(px, py, stroke, h, theme.foreground);
    batch.rect(px + w - stroke, py, stroke, h, theme.foreground);

    for (i, line) in shown.take(box_rows).enumerate() {
        let style = if i == 0 { Style::Bold } else { Style::Regular };
        let col = left + box_cols.saturating_sub(width(line)) / 2;
        let row = top + i + usize::from(roomy);
        draw_text(
            batch,
            glyphs,
            line,
            (style, theme.foreground),
            col..left + box_cols,
            (frame.origin.0 as f32, y(row), cw),
        );
    }
}

/// Draws the search bar over the bottom row, in inverse colors, with a
/// beam cursor after the text.
fn draw_search_bar(
    batch: &mut Batch,
    text: &str,
    frame: &Frame,
    theme: &Theme,
    m: CellMetrics,
    glyphs: &mut impl GlyphCache,
) {
    let screen = frame.screen;
    let (cw, ch) = (m.width as f32, m.height as f32);
    let x = |col: usize| frame.origin.0 as f32 + col as f32 * cw;
    let py = frame.origin.1 as f32 + (screen.rows() - 1) as f32 * ch;
    batch.rect(x(0), py, screen.cols() as f32 * cw, ch, theme.foreground);
    let col = draw_text(
        batch,
        glyphs,
        text,
        (Style::Regular, theme.background),
        0..screen.cols(),
        (frame.origin.0 as f32, py, cw),
    );
    if col < screen.cols() {
        let beam = beam_width(m.stroke as f32);
        batch.rect(x(col), py, beam, ch, theme.background);
    }
}

/// Draws the preedit at the cursor, over the grid. One that doesn't fit
/// before the line end moves left until it does, covering text before the
/// cursor; one longer than the line shows the part around its cursor.
fn draw_preedit(
    batch: &mut Batch,
    preedit: &Preedit,
    frame: &Frame,
    theme: &Theme,
    cursor_color: Rgb,
    m: CellMetrics,
    glyphs: &mut impl GlyphCache,
) {
    let screen = frame.screen;
    let cols = screen.cols();
    let (row, start) = screen.cursor();
    let (cw, ch) = (m.width as f32, m.height as f32);
    let py = frame.origin.1 as f32 + frame.scroll_px as f32 + row as f32 * ch;
    let col_x = |col: usize| frame.origin.0 as f32 + col as f32 * cw;
    let PreeditLayout {
        parts,
        cursor,
        first,
        skipped,
    } = PreeditLayout::new(preedit, start, cols);

    // Opaque: the grid text under the preedit would show through, as in
    // the first cell when the wide character on it was left out.
    if skipped > 0 && cols > 0 {
        batch.rect(col_x(0), py, cw, ch, theme.background);
    }
    for (text, width, offset) in parts {
        let Some(col) = (first + offset).checked_sub(skipped) else {
            continue;
        };
        if col + width > cols {
            continue;
        }
        let w = cw * width as f32;
        batch.rect(col_x(col), py, w, ch, theme.background);
        let mut chars = text.chars();
        let glyph = match (chars.next(), chars.next()) {
            (Some(c), None) => glyphs.glyph(c, Style::Regular, width == 2),
            _ => glyphs.cluster(text, Style::Regular, width == 2),
        };
        if let Some(glyph) = glyph {
            batch.glyph(col_x(col), py, &glyph, theme.foreground);
        }
        batch.rect(
            col_x(col),
            py + m.underline as f32,
            w,
            m.stroke as f32,
            theme.foreground,
        );
    }
    if let Some(col) = cursor
        .and_then(|c| (first + c).checked_sub(skipped))
        .filter(|&c| c < cols)
    {
        let beam = beam_width(m.stroke as f32);
        batch.rect(col_x(col), py, beam, ch, cursor_color);
    }
}

/// The column a preedit starts in when the cursor is at `start` on a row
/// of `cols` cells (see [`draw_preedit`]).
#[must_use]
pub fn preedit_column(preedit: &Preedit, start: usize, cols: usize) -> usize {
    PreeditLayout::new(preedit, start, cols).first
}

/// Where a preedit goes on the cursor's row.
struct PreeditLayout<'a> {
    /// Its graphemes that take cells, each with its width and its offset
    /// in cells.
    parts: Vec<(&'a str, usize, usize)>,
    /// The offset of its caret, if the input method sent one.
    cursor: Option<usize>,
    /// The column of its first cell.
    first: usize,
    /// How many of its cells are left out before the line start.
    skipped: usize,
}

impl<'a> PreeditLayout<'a> {
    fn new(preedit: &'a Preedit, start: usize, cols: usize) -> Self {
        use unicode_segmentation::UnicodeSegmentation;
        use unicode_width::UnicodeWidthStr;
        // By grapheme: an input method may send a letter and its tone mark
        // apart.
        let mut parts = Vec::new();
        let mut cells = 0;
        let mut cursor = None;
        for (i, text) in preedit.text.grapheme_indices(/* is_extended= */ true) {
            if preedit
                .cursor
                .is_some_and(|(begin, _)| (i..i + text.len()).contains(&begin))
            {
                cursor = Some(cells);
            }
            let width = text.width().min(2);
            if width > 0 {
                parts.push((text, width, cells));
                cells += width;
            }
        }
        if preedit
            .cursor
            .is_some_and(|(begin, _)| begin >= preedit.text.len())
        {
            cursor = Some(cells);
        }
        // The beam after the last character takes a cell too.
        let needed = cursor.map_or(cells, |c| cells.max(c + 1));
        let (first, skipped) = if start + needed <= cols {
            (start, 0)
        } else if needed <= cols {
            (cols - needed, 0)
        } else {
            (0, cursor.map_or(0, |c| (c + 1).saturating_sub(cols)))
        };
        PreeditLayout {
            parts,
            cursor,
            first,
            skipped,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `build` into fresh layers, returning the finished batch.
    fn build_batch(
        frame: &Frame,
        theme: &Theme,
        m: CellMetrics,
        glyphs: &mut impl GlyphCache,
    ) -> Batch {
        let mut layers = Layers::default();
        build(frame, theme, m, glyphs, &mut layers);
        layers.batch
    }
    use crate::terminal::Terminal;

    const METRICS: CellMetrics = CellMetrics {
        width: 10,
        height: 20,
        baseline: 15,
        underline: 17,
        stroke: 1,
    };

    /// Records the glyphs drawn, the underlines, the glyphs drawn in a
    /// two-cell slot, the clusters, the words shaped with their cells'
    /// starts and the ids of the shaped glyphs drawn. Shaping changes only
    /// `x->y`, whose arrow is glyph 7 drawn from the `-`, 12 pixels wide.
    #[derive(Default)]
    struct FakeGlyphs(
        Vec<(char, Style)>,
        Vec<(Underline, u32)>,
        Vec<char>,
        Vec<String>,
        Vec<(String, Vec<usize>, Style)>,
        Vec<u16>,
    );

    impl GlyphCache for FakeGlyphs {
        fn underline(&mut self, style: Underline, cells: u32) -> Option<GlyphInfo> {
            self.1.push((style, cells));
            Some(GlyphInfo {
                uv: [0.0; 4],
                width: cells,
                height: 1,
                left: 0,
                top: 0,
                color: false,
            })
        }

        fn cluster(&mut self, text: &str, style: Style, wide: bool) -> Option<GlyphInfo> {
            self.3.push(text.to_string());
            self.glyph(text.chars().next()?, style, wide)
        }

        fn shape(&mut self, text: &str, starts: &[usize], style: Style) -> Option<Rc<Shaped>> {
            self.4.push((text.to_string(), starts.to_vec(), style));
            (text == "x->y").then(|| {
                Rc::new(Shaped {
                    cells: vec![None, Some(0..1), Some(1..1), None],
                    glyphs: vec![ShapedGlyph {
                        face: 0,
                        id: 7,
                        x: 3,
                        y: -2,
                    }],
                })
            })
        }

        fn shaped(&mut self, glyph: &ShapedGlyph) -> Option<GlyphInfo> {
            self.5.push(glyph.id);
            Some(GlyphInfo {
                uv: [0.0, 0.0, 1.0, 1.0],
                width: 12,
                height: 1,
                left: 1,
                top: 4,
                color: false,
            })
        }

        fn glyph(&mut self, c: char, style: Style, wide: bool) -> Option<GlyphInfo> {
            self.0.push((c, style));
            if wide {
                self.2.push(c);
            }
            Some(GlyphInfo {
                uv: [0.0; 4],
                width: 1,
                height: 1,
                left: 0,
                top: 0,
                color: false,
            })
        }
    }

    #[test]
    fn blinking_text_hides_in_its_off_phase() {
        let mut t = Terminal::new(10, 2, 0);
        t.feed(b"a\x1b[5mb\x1b[4m \x1b[25mc\r\n\x1b[5m \x1b[m\x1b[?25l");
        let theme = theme();
        let mut layers = Layers::default();
        let mut on = FakeGlyphs::default();
        build(&frame(t.screen()), &theme, METRICS, &mut on, &mut layers);
        let drawn: Vec<char> = on.0.iter().map(|g| g.0).collect();
        assert_eq!(drawn, ['a', 'b', 'c']);
        assert!(layers.blinking_text);
        let mut f = frame(t.screen());
        f.text_blinked_off = true;
        let mut off = FakeGlyphs::default();
        build(&f, &theme, METRICS, &mut off, &mut layers);
        let drawn: Vec<char> = off.0.iter().map(|g| g.0).collect();
        assert_eq!(drawn, ['a', 'c']);
        // Of the three underlines, only the one that doesn't blink stays.
        assert_eq!(on.1.len(), 3);
        assert_eq!(off.1.len(), 1);
        assert!(layers.blinking_text);

        // A blinking blank shows nothing either way.
        let mut t = Terminal::new(10, 1, 0);
        t.feed(b"\x1b[5m \x1b[m\x1b[?25l");
        build(
            &frame(t.screen()),
            &theme,
            METRICS,
            &mut FakeGlyphs::default(),
            &mut layers,
        );
        assert!(!layers.blinking_text);
    }

    #[test]
    fn clusters_draw_once_in_their_first_cell() {
        let mut t = Terminal::new(10, 1, 0);
        t.feed("e\u{301}🇻🇳x".as_bytes());
        let mut glyphs = FakeGlyphs::default();
        build_batch(&frame(t.screen()), &theme(), METRICS, &mut glyphs);
        let drawn: Vec<char> = glyphs.0.iter().map(|g| g.0).collect();
        assert_eq!(drawn, ['e', '🇻', 'x']);
    }

    #[test]
    fn words_are_shaped_between_blanks_and_style_changes() {
        let mut t = Terminal::new(20, 2, 0);
        t.feed("ab cd\x1b[1mef\x1b[22mg\x1b[8mh\x1b[28mi\r\n".as_bytes());
        t.feed("e\u{301}x 世界".as_bytes());
        let mut glyphs = FakeGlyphs::default();
        build_batch(&frame(t.screen()), &theme(), METRICS, &mut glyphs);
        let words: Vec<(&str, &[usize], Style)> = glyphs
            .4
            .iter()
            .map(|(text, starts, style)| (text.as_str(), starts.as_slice(), *style))
            .collect();
        assert_eq!(
            words,
            [
                ("ab", &[0, 1][..], Style::Regular),
                ("cd", &[0, 1], Style::Regular),
                ("ef", &[0, 1], Style::Bold),
                ("g", &[0], Style::Regular),
                ("i", &[0], Style::Regular),
                ("e\u{301}x", &[0, 3], Style::Regular),
                ("世界", &[0, 3], Style::Regular),
            ]
        );
    }

    #[test]
    fn shaped_glyphs_are_drawn_from_their_cell_in_its_color() {
        let mut t = Terminal::new(10, 1, 0);
        t.feed(b"x\x1b[31m-\x1b[32m>\x1b[39my\x1b[?25l");
        let theme = theme();
        let mut glyphs = FakeGlyphs::default();
        let batch = build_batch(&frame(t.screen()), &theme, METRICS, &mut glyphs);
        let drawn: Vec<char> = glyphs.0.iter().map(|g| g.0).collect();
        assert_eq!(drawn, ['x', 'y']);
        assert_eq!(glyphs.5, [7]);
        // After x and y, the arrow: from the second cell, moved by the
        // shaping offset and the bitmap's own, in two parts that take the
        // colors of the cells they cover.
        assert_eq!(batch.quads(), 4);
        let ((x, y), color, _) = quad_at(&batch, 2);
        assert_eq!((x, y), (10.0 + 3.0 + 1.0, -2.0 + 4.0));
        assert_eq!(color, theme.indexed(1).to_f32());
        let ((x, _), color, _) = quad_at(&batch, 3);
        assert_eq!(x, 20.0);
        assert_eq!(color, theme.indexed(2).to_f32());
        // Its right half of the bitmap: u from 0.5 to 1.
        let v = &batch.vertices[3 * 6 * VERTEX_FLOATS..];
        assert_eq!((v[2], v[4 * VERTEX_FLOATS + 2]), (0.5, 1.0));
    }

    #[test]
    fn marked_cell_is_drawn_selected() {
        let mut t = Terminal::new(4, 1, 0);
        t.feed(b"ab\x1b[?25l");
        let theme = theme();
        let mut f = frame(t.screen());
        f.mark = Some(Point { line: 0, col: 1 });
        let batch = build_batch(&f, &theme, METRICS, &mut FakeGlyphs::default());
        // One background quad: the marked cell, in the text color.
        let backgrounds: Vec<_> = batch
            .vertices
            .chunks(6 * VERTEX_FLOATS)
            .filter(|q| q[8] == 0.0)
            .map(|q| (q[0], [q[4], q[5], q[6]]))
            .collect();
        assert_eq!(backgrounds, [(10.0, theme.foreground.to_f32())]);
    }

    fn theme() -> Theme {
        Theme::from_config(&Config::default())
    }

    #[test]
    fn effective_theme_applies_program_colors() {
        let base = theme();
        let mut t = Terminal::new(10, 1, 0);
        assert!(matches!(base.effective(t.screen()), Cow::Borrowed(_)));
        t.feed(b"\x1b]11;#010203\x07\x1b]4;1;#00ff00\x07\x1b]4;100;#0000ff\x07");
        let theme = base.effective(t.screen());
        assert_eq!(theme.background, Rgb::new(1, 2, 3));
        assert_eq!(theme.foreground, base.foreground);
        assert_eq!(theme.indexed(1), Rgb::new(0, 255, 0));
        assert_eq!(theme.indexed(100), Rgb::new(0, 0, 255));
        assert_eq!(theme.indexed(2), base.indexed(2));
    }

    #[test]
    fn reverse_video_swaps_the_default_colors() {
        let base = theme();
        let mut t = Terminal::new(10, 1, 0);
        t.feed(b"\x1b[?5h");
        let theme = base.effective(t.screen());
        assert_eq!(theme.foreground, base.background);
        assert_eq!(theme.background, base.foreground);
        t.feed(b"\x1b[?5l");
        assert!(matches!(base.effective(t.screen()), Cow::Borrowed(_)));
    }

    fn frame(screen: &Screen) -> Frame<'_> {
        Frame {
            screen,
            selection: None,
            preedit: None,
            focused: true,
            origin: (0, 0),
            scroll_px: 0,
            link: None,
            mark: None,
            file_marks: None,
            matches: None,
            vi_cursor: None,
            label: None,
            search: None,
            hints: None,
            dialog: None,
            cursor_blinked_off: false,
            text_blinked_off: false,
        }
    }

    /// Alpha of the quad's first vertex.
    fn alpha_at(batch: &Batch, i: usize) -> f32 {
        batch.vertices[i * 6 * VERTEX_FLOATS + 7]
    }

    /// Color and position of the quad's first vertex.
    fn quad_at(batch: &Batch, i: usize) -> ((f32, f32), [f32; 3], f32) {
        let v = &batch.vertices[i * 6 * VERTEX_FLOATS..];
        ((v[0], v[1]), [v[4], v[5], v[6]], v[8])
    }

    /// The right edge of quad `i`.
    fn quad_right(batch: &Batch, i: usize) -> f32 {
        batch.vertices[i * 6 * VERTEX_FLOATS..][..6 * VERTEX_FLOATS]
            .chunks(VERTEX_FLOATS)
            .map(|v| v[0])
            .fold(f32::MIN, f32::max)
    }

    #[test]
    fn indexed_colors() {
        let t = theme();
        assert_eq!(t.indexed(3), t.palette[3]);
        assert_eq!(t.indexed(16), Rgb::new(0, 0, 0));
        assert_eq!(t.indexed(196), Rgb::new(255, 0, 0));
        assert_eq!(t.indexed(231), Rgb::new(255, 255, 255));
        assert_eq!(t.indexed(232), Rgb::new(8, 8, 8));
        assert_eq!(t.indexed(255), Rgb::new(238, 238, 238));
    }

    #[test]
    fn cell_color_attributes() {
        let t = theme();
        let mut cell = Cell {
            fg: Color::Indexed(1),
            ..Cell::default()
        };
        assert_eq!(
            t.cell_colors(&cell, Highlight::None, None),
            (t.palette[1], t.background)
        );
        cell.flags.insert(Flags::BOLD);
        assert_eq!(t.cell_colors(&cell, Highlight::None, None).0, t.palette[9]);
        cell.flags.insert(Flags::INVERSE);
        assert_eq!(
            t.cell_colors(&cell, Highlight::None, None),
            (t.background, t.palette[9])
        );
        // Selecting inverted text un-inverts it.
        assert_eq!(
            t.cell_colors(&cell, Highlight::Selected, None),
            (t.palette[9], t.background)
        );

        let hidden = Cell {
            flags: Flags::HIDDEN,
            ..Cell::default()
        };
        let (fg, bg) = t.cell_colors(&hidden, Highlight::None, None);
        assert_eq!(fg, bg);
    }

    #[test]
    fn selection_colors() {
        let mut t = theme();
        let red = Cell {
            fg: Color::Indexed(1),
            ..Cell::default()
        };
        // Only the background configured: the text is still inverted.
        t.selection_background = Some(Rgb::new(1, 2, 3));
        assert_eq!(
            t.cell_colors(&red, Highlight::Selected, None),
            (t.background, Rgb::new(1, 2, 3))
        );
        t.selection_foreground = Some(Rgb::new(4, 5, 6));
        assert_eq!(
            t.cell_colors(&red, Highlight::Selected, None),
            (Rgb::new(4, 5, 6), Rgb::new(1, 2, 3))
        );
        // Inverse cells use the configured colors too.
        let inverse = Cell {
            flags: Flags::INVERSE,
            ..red
        };
        assert_eq!(
            t.cell_colors(&inverse, Highlight::Selected, None),
            (Rgb::new(4, 5, 6), Rgb::new(1, 2, 3))
        );
        // Unselected cells are unaffected.
        assert_eq!(
            t.cell_colors(&red, Highlight::None, None),
            (t.palette[1], t.background)
        );
    }

    #[test]
    fn block_cursor_colors() {
        let t = theme();
        let (fg, bg) = t.cell_colors(&Cell::default(), Highlight::None, Some(t.cursor));
        assert_eq!(bg, t.cursor);
        assert_eq!(fg, t.background);
    }

    #[test]
    fn cursor_text_color() {
        let mut t = theme();
        t.cursor_text = Some(Rgb::new(1, 2, 3));
        let cell = Cell {
            fg: Color::Indexed(2),
            ..Cell::default()
        };
        assert_eq!(
            t.cell_colors(&cell, Highlight::None, Some(Rgb::new(9, 9, 9))),
            (Rgb::new(1, 2, 3), Rgb::new(9, 9, 9))
        );
    }

    #[test]
    fn program_cursor_color_overrides_theme() {
        let mut term = Terminal::new(4, 1, 0);
        term.feed(b"\x1b]12;#00ff00\x07");
        let batch = build_batch(
            &frame(term.screen()),
            &theme(),
            METRICS,
            &mut FakeGlyphs::default(),
        );
        assert_eq!(quad_at(&batch, 0).1, Rgb::new(0, 255, 0).to_f32());

        // Other cursor shapes and the unfocused outline use it too.
        term.feed(b"\x1b[6 q");
        let batch = build_batch(
            &frame(term.screen()),
            &theme(),
            METRICS,
            &mut FakeGlyphs::default(),
        );
        assert_eq!(quad_at(&batch, 0).1, Rgb::new(0, 255, 0).to_f32());

        term.feed(b"\x1b]112\x07");
        let batch = build_batch(
            &frame(term.screen()),
            &theme(),
            METRICS,
            &mut FakeGlyphs::default(),
        );
        assert_eq!(quad_at(&batch, 0).1, theme().cursor.to_f32());
    }

    #[test]
    fn dim_blends_toward_background() {
        let t = theme();
        let cell = Cell {
            flags: Flags::DIM,
            ..Cell::default()
        };
        let fg = t.cell_colors(&cell, Highlight::None, None).0;
        assert!(fg.r < t.foreground.r && fg.r > t.background.r);
    }

    #[test]
    fn draws_text_and_block_cursor() {
        let mut term = Terminal::new(4, 2, 0);
        term.feed(b"ab");
        let mut glyphs = FakeGlyphs::default();
        let batch = build_batch(&frame(term.screen()), &theme(), METRICS, &mut glyphs);
        assert_eq!(glyphs.0, [('a', Style::Regular), ('b', Style::Regular)]);
        // Cursor background, then two glyphs.
        assert_eq!(batch.quads(), 3);
        let ((x, y), color, mode) = quad_at(&batch, 0);
        assert_eq!((x, y, mode), (20.0, 0.0, 0.0));
        assert_eq!(color, theme().cursor.to_f32());
    }

    #[test]
    fn icons_followed_by_a_space_get_two_cells() {
        // Arch logo then a space, a powerline arrow right after the second
        // icon, and an icon in the last column.
        let mut term = Terminal::new(6, 2, 0);
        term.feed("\u{F08C7} \u{F43A}\u{E0B0} \u{E7A8}".as_bytes());
        let mut glyphs = FakeGlyphs::default();
        build_batch(&frame(term.screen()), &theme(), METRICS, &mut glyphs);
        assert_eq!(glyphs.2, ['\u{F08C7}']);
        // Powerline separators are not icons, even before a space.
        let drawn: Vec<char> = glyphs.0.iter().map(|g| g.0).collect();
        assert_eq!(drawn, ['\u{F08C7}', '\u{F43A}', '\u{E0B0}', '\u{E7A8}']);
    }

    /// A terminal with a 2×2 image placed at (row 0, column 1) with `z`.
    fn with_image(z: i32) -> Terminal {
        let mut term = Terminal::new(4, 2, 0);
        term.screen_mut().set_cell_size(10, 20);
        term.feed(b"\x1b_Ga=t,i=1,f=24,s=2,v=2;AAAAAAAAAAAAAAAA\x1b\\");
        term.feed(format!("\x1b[1;2H\x1b_Ga=p,i=1,c=2,r=1,z={z},C=1\x1b\\x").as_bytes());
        term
    }

    #[test]
    fn images_are_layered_by_z_index() {
        let mut glyphs = FakeGlyphs::default();
        // Over the text: last.
        let term = with_image(0);
        let batch = build_batch(&frame(term.screen()), &theme(), METRICS, &mut glyphs);
        let last = batch.quads() - 1;
        assert_eq!(batch.images.len(), 1);
        assert_eq!(batch.images[0].0, last * 6);
        let ((x, y), _, mode) = quad_at(&batch, last);
        assert_eq!((x, y, mode), (10.0, 0.0, 3.0));
        // Scaled to two cells.
        let v = &batch.vertices[(last * 6 + 4) * VERTEX_FLOATS..];
        assert_eq!((v[0], v[1], v[2], v[3]), (30.0, 20.0, 1.0, 1.0));
        // Under the text: before the glyph.
        let term = with_image(-1);
        let batch = build_batch(&frame(term.screen()), &theme(), METRICS, &mut glyphs);
        let (_, _, mode) = quad_at(&batch, batch.quads() - 1);
        assert_eq!(mode, 1.0);
        assert_eq!(quad_at(&batch, batch.images[0].0 / 6).2, 3.0);
    }

    #[test]
    fn placeholder_cells_show_their_part_of_the_image() {
        let mut term = Terminal::new(4, 2, 0);
        term.screen_mut().set_cell_size(10, 20);
        term.feed(b"\x1b_Ga=T,U=1,i=5,f=24,s=2,v=2,c=2,r=1;AAAAAAAAAAAAAAAA\x1b\\");
        // Image 5 in the foreground; row 0, columns 0 and 1 (inherited).
        term.feed("\x1b[38;5;5m\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}".as_bytes());
        let mut glyphs = FakeGlyphs::default();
        let batch = build_batch(&frame(term.screen()), &theme(), METRICS, &mut glyphs);
        assert!(glyphs.0.is_empty());
        assert_eq!(batch.images.len(), 2);
        // The 2×2 image fits a 20×20 box in the 20×20 cells, centered.
        let ((x, y), _, _) = quad_at(&batch, batch.images[1].0 / 6);
        assert_eq!((x, y), (10.0, 0.0));
        let v = &batch.vertices[batch.images[1].0 * VERTEX_FLOATS..];
        assert_eq!((v[2], v[3]), (0.5, 0.0));
    }

    #[test]
    fn styles_and_decorations() {
        let mut term = Terminal::new(4, 1, 0);
        term.feed(b"\x1b[?25l\x1b[1;3;4mx");
        let mut glyphs = FakeGlyphs::default();
        let batch = build_batch(&frame(term.screen()), &theme(), METRICS, &mut glyphs);
        assert_eq!(glyphs.0, [('x', Style::BoldItalic)]);
        assert_eq!(glyphs.1, [(Underline::Single, 1)]);
        // Glyph and underline, the underline in the text color.
        assert_eq!(batch.quads(), 2);
        assert_eq!(quad_at(&batch, 1).2, 1.0);
        assert_eq!(quad_at(&batch, 1).1, quad_at(&batch, 0).1);
    }

    #[test]
    fn curly_underline_with_color() {
        let mut term = Terminal::new(6, 1, 0);
        // Neovim's diagnostic style, on a narrow and a wide character.
        term.feed("\x1b[?25l\x1b[4:3;58:2::255:0:0ma中".as_bytes());
        let mut glyphs = FakeGlyphs::default();
        let batch = build_batch(&frame(term.screen()), &theme(), METRICS, &mut glyphs);
        assert_eq!(glyphs.1, [(Underline::Curly, 1), (Underline::Curly, 2)]);
        // Each cell: glyph, then its underline in red.
        assert_eq!(quad_at(&batch, 1).1, Rgb::new(255, 0, 0).to_f32());
        assert_eq!(quad_at(&batch, 3).1, Rgb::new(255, 0, 0).to_f32());

        // An indexed underline color resolves through the palette.
        let mut term = Terminal::new(6, 1, 0);
        term.feed(b"\x1b[?25l\x1b[4;58;5;4ma");
        let batch = build_batch(
            &frame(term.screen()),
            &theme(),
            METRICS,
            &mut FakeGlyphs::default(),
        );
        assert_eq!(quad_at(&batch, 1).1, theme().palette[4].to_f32());
    }

    #[test]
    fn cell_backgrounds_follow_transparency_setting() {
        let mut term = Terminal::new(4, 1, 0);
        term.feed(b"\x1b[41ma\x1b[0m");
        let mut theme = theme();
        theme.opacity = 0.5;
        let batch = build_batch(
            &frame(term.screen()),
            &theme,
            METRICS,
            &mut FakeGlyphs::default(),
        );
        // Red cell background, then the block cursor: both opaque by default.
        assert_eq!(alpha_at(&batch, 0), 1.0);

        theme.transparent_cells = true;
        let batch = build_batch(
            &frame(term.screen()),
            &theme,
            METRICS,
            &mut FakeGlyphs::default(),
        );
        assert_eq!(quad_at(&batch, 0).1, theme.palette[1].to_f32());
        assert_eq!(alpha_at(&batch, 0), 0.5);
        // The cursor (second background) stays opaque.
        assert_eq!(quad_at(&batch, 1).1, theme.cursor.to_f32());
        assert_eq!(alpha_at(&batch, 1), 1.0);
    }

    #[test]
    fn explicit_background_matching_default_stays_opaque() {
        let mut theme = theme();
        theme.opacity = 0.5;
        let Rgb { r, g, b } = theme.background;
        // A theme painting the configured background color explicitly.
        let mut term = Terminal::new(4, 1, 0);
        term.feed(format!("\x1b[?25l\x1b[48;2;{r};{g};{b}m ").as_bytes());
        let batch = build_batch(
            &frame(term.screen()),
            &theme,
            METRICS,
            &mut FakeGlyphs::default(),
        );
        assert_eq!(batch.quads(), 1);
        assert_eq!(quad_at(&batch, 0).1, theme.background.to_f32());
        assert_eq!(alpha_at(&batch, 0), 1.0);

        theme.transparent_cells = true;
        let batch = build_batch(
            &frame(term.screen()),
            &theme,
            METRICS,
            &mut FakeGlyphs::default(),
        );
        assert_eq!(alpha_at(&batch, 0), 0.5);

        // Cells left at the default background draw nothing; the clear
        // color provides it.
        let mut term = Terminal::new(4, 1, 0);
        term.feed(b"\x1b[?25l ");
        let batch = build_batch(
            &frame(term.screen()),
            &theme,
            METRICS,
            &mut FakeGlyphs::default(),
        );
        assert_eq!(batch.quads(), 0);
    }

    #[test]
    fn hollow_cursor_when_unfocused() {
        let term = Terminal::new(4, 1, 0);
        let mut f = frame(term.screen());
        f.focused = false;
        let batch = build_batch(&f, &theme(), METRICS, &mut FakeGlyphs::default());
        assert_eq!(batch.quads(), 4);
    }

    #[test]
    fn block_cursor_on_the_right_half_of_a_wide_character_covers_it() {
        let mut term = Terminal::new(4, 1, 0);
        // The cursor goes to the second column, the wide character's right half.
        term.feed("\u{4e2d}\x1b[1;2H".as_bytes());
        let batch = build_batch(
            &frame(term.screen()),
            &theme(),
            METRICS,
            &mut FakeGlyphs::default(),
        );
        let ((x, _), color, _) = quad_at(&batch, 0);
        assert_eq!((x, color), (0.0, theme().cursor.to_f32()));
        assert_eq!(quad_right(&batch, 0), 20.0);
    }

    #[test]
    fn hollow_cursor_covers_a_wide_character() {
        let mut term = Terminal::new(4, 1, 0);
        term.feed("\u{4e2d}\x1b[1;2H".as_bytes());
        let mut f = frame(term.screen());
        f.focused = false;
        let batch = build_batch(&f, &theme(), METRICS, &mut FakeGlyphs::default());
        // Top, bottom, left, right: the right edge is at the end of two cells.
        assert_eq!(quad_right(&batch, batch.quads() - 1), 20.0);
    }

    #[test]
    fn origin_offsets_everything() {
        let mut term = Terminal::new(4, 1, 0);
        term.feed(b"\x1b[?25lx");
        let mut f = frame(term.screen());
        f.origin = (5, 7);
        let batch = build_batch(&f, &theme(), METRICS, &mut FakeGlyphs::default());
        assert_eq!(quad_at(&batch, 0).0, (5.0, 7.0));
    }

    #[test]
    fn scroll_px_shifts_the_rows_and_clips_them_to_the_grid() {
        let mut term = Terminal::new(4, 2, 10);
        term.feed(b"\x1b[?25l\x1b[41ma\r\nb\r\nc");
        let mut f = frame(term.screen());
        f.origin = (0, 10);
        f.scroll_px = 5;
        let batch = build_batch(&f, &theme(), METRICS, &mut FakeGlyphs::default());
        let mut tops = Vec::new();
        for quad in batch.vertices.chunks(6 * VERTEX_FLOATS) {
            let ys: Vec<f32> = quad.chunks(VERTEX_FLOATS).map(|v| v[1]).collect();
            let (top, bottom) = (
                ys.iter().copied().fold(f32::MAX, f32::min),
                ys.iter().copied().fold(f32::MIN, f32::max),
            );
            assert!(
                top >= 10.0 && bottom <= 50.0,
                "{top}..{bottom} is outside the grid"
            );
            tops.push((top, bottom));
        }
        // The line above is cut to the 5 pixels that show; the last row at
        // the bottom to the grid's end.
        assert_eq!(tops[..3], [(10.0, 15.0), (15.0, 35.0), (35.0, 50.0)]);
    }

    /// Glyphs 60 pixels tall that stick 25 out of their cell on top.
    struct Tall(FakeGlyphs);

    impl GlyphCache for Tall {
        fn underline(&mut self, style: Underline, cells: u32) -> Option<GlyphInfo> {
            self.0.underline(style, cells)
        }

        fn cluster(&mut self, text: &str, style: Style, wide: bool) -> Option<GlyphInfo> {
            self.0.cluster(text, style, wide)
        }

        fn shape(&mut self, text: &str, starts: &[usize], style: Style) -> Option<Rc<Shaped>> {
            self.0.shape(text, starts, style)
        }

        fn shaped(&mut self, glyph: &ShapedGlyph) -> Option<GlyphInfo> {
            self.0.shaped(glyph)
        }

        fn glyph(&mut self, c: char, style: Style, wide: bool) -> Option<GlyphInfo> {
            let glyph = self.0.glyph(c, style, wide)?;
            Some(GlyphInfo {
                uv: [0.0, 0.0, 1.0, 1.0],
                height: 60,
                top: -25,
                ..glyph
            })
        }
    }

    #[test]
    fn glyphs_sticking_out_of_a_shifted_grid_are_cut_to_it() {
        let mut term = Terminal::new(4, 3, 10);
        term.feed(b"\x1b[41ma\r\nb\r\nc\x1b[0m\x1b[6 q");
        let mut f = frame(term.screen());
        f.origin = (0, 10);
        f.scroll_px = 5;
        let batch = build_batch(&f, &theme(), METRICS, &mut Tall(FakeGlyphs::default()));
        let mut glyphs = 0;
        for quad in batch.vertices.chunks(6 * VERTEX_FLOATS) {
            for v in quad.chunks(VERTEX_FLOATS) {
                assert!(
                    (10.0..=70.0).contains(&v[1]),
                    "{} is outside the grid",
                    v[1]
                );
            }
            glyphs += usize::from(quad[8] == 1.0);
        }
        // The line above shows only the bottom of its glyph, if any.
        assert!(glyphs >= 3);
    }

    /// The bounds of every quad of `mode`, as `(x0, y0, x1, y1)`.
    fn bounds(batch: &Batch, mode: f32) -> Vec<(f32, f32, f32, f32)> {
        batch
            .vertices
            .chunks(6 * VERTEX_FLOATS)
            .filter(|quad| quad[8] == mode)
            .map(|quad| {
                (
                    quad[0],
                    quad[1],
                    quad[4 * VERTEX_FLOATS],
                    quad[4 * VERTEX_FLOATS + 1],
                )
            })
            .collect()
    }

    fn sorted(mut quads: Vec<(f32, f32, f32, f32)>) -> Vec<(f32, f32, f32, f32)> {
        quads.sort_by(|a, b| a.partial_cmp(b).unwrap());
        quads
    }

    #[test]
    fn a_scroll_region_moves_its_cells_clips_them_and_draws_its_edge() {
        let mut term = Terminal::new(4, 5, 0);
        term.feed(b"\x1b[?25l");
        // A cell with a background in every row, and another beside the
        // region in the third.
        for row in 1..=5 {
            term.feed(format!("\x1b[41m\x1b[{row};1Ha").as_bytes());
        }
        term.feed(b"\x1b[3;4Hb\x1b[0m");
        term.feed(b"\x1b]2254;a=d:i=1:x=1:w=2:y=2:h=3\x1b\\\x1b]2254;a=s:i=1:d=5\x1b\\");
        let region = &term.screen().scroll_regions()[0];
        assert_eq!(region.offset(), 15);
        let batch = build_batch(
            &frame(term.screen()),
            &theme(),
            METRICS,
            &mut FakeGlyphs::default(),
        );
        // Rows 1 and 2 hold what was in rows 2 and 3 and are drawn 15
        // pixels down; the kept first row is the edge, drawn above them and
        // cut to the rectangle, which starts at 20. The first and last rows
        // and the cell beside the region stay.
        assert_eq!(
            sorted(bounds(&batch, 0.0)),
            [
                (0.0, 0.0, 10.0, 20.0),
                (0.0, 20.0, 10.0, 35.0),
                (0.0, 35.0, 10.0, 55.0),
                (0.0, 55.0, 10.0, 75.0),
                (0.0, 80.0, 10.0, 100.0),
                (30.0, 40.0, 40.0, 60.0),
            ]
        );
    }

    #[test]
    fn a_horizontal_scroll_region_moves_columns_and_clips_them() {
        let mut term = Terminal::new(6, 1, 0);
        term.feed(b"\x1b[?25l\x1b[41mabcdef\x1b[0m");
        term.feed(b"\x1b]2254;a=d:i=1:o=h:x=2:w=2:y=1:h=1\x1b\\\x1b]2254;a=s:i=1:d=3\x1b\\");
        assert_eq!(term.screen().scroll_regions()[0].offset(), 7);
        let batch = build_batch(
            &frame(term.screen()),
            &theme(),
            METRICS,
            &mut FakeGlyphs::default(),
        );
        // The rectangle is x 10 to 30: the cells that moved in are drawn 7
        // pixels right, and the one that moved out at the left is the partly
        // shown column before it. The cell at x 30 is outside the region.
        assert_eq!(
            sorted(bounds(&batch, 0.0)),
            [
                (0.0, 0.0, 10.0, 20.0),
                (10.0, 0.0, 17.0, 20.0),
                (17.0, 0.0, 27.0, 20.0),
                (30.0, 0.0, 40.0, 20.0),
                (40.0, 0.0, 50.0, 20.0),
                (50.0, 0.0, 60.0, 20.0),
            ]
        );
    }

    #[test]
    fn regions_keep_their_offset_while_the_view_is_scrolled() {
        let mut term = Terminal::new(4, 2, 10);
        term.feed(b"\x1b[?25l\x1b[41ma\r\na\r\na\r\na\x1b[0m");
        term.feed(b"\x1b]2254;a=d:i=1:p=1:y=1:h=2\x1b\\\x1b]2254;a=s:i=1:d=5\x1b\\");
        term.screen_mut().scroll_display(1);
        let batch = build_batch(
            &frame(term.screen()),
            &theme(),
            METRICS,
            &mut FakeGlyphs::default(),
        );
        let quads = bounds(&batch, 0.0);
        // The history row above the region stays; the region's first row,
        // now the second, moves up 5 pixels and is cut to the rectangle,
        // which starts at 20; the line partly shown below the grid's end
        // is cut to it.
        assert_eq!(
            sorted(quads),
            sorted(vec![
                (0.0, 0.0, 10.0, 20.0),
                (0.0, 20.0, 10.0, 35.0),
                (10.0, 20.0, 20.0, 35.0),
                (20.0, 20.0, 30.0, 35.0),
                (30.0, 20.0, 40.0, 35.0),
                (0.0, 35.0, 10.0, 40.0),
                (10.0, 35.0, 20.0, 40.0),
                (20.0, 35.0, 30.0, 40.0),
                (30.0, 35.0, 40.0, 40.0),
            ])
        );
    }

    #[test]
    fn regions_scrolled_by_pixels_stay_in_the_grid() {
        let mut term = Terminal::new(4, 2, 10);
        term.feed(b"\x1b[?25l\x1b[41ma\r\na\r\na\r\na\x1b[0m");
        term.feed(b"\x1b]2254;a=d:i=1:p=1:y=1:h=2\x1b\\\x1b]2254;a=s:i=1:d=5\x1b\\");
        term.screen_mut().scroll_display(1);
        let mut f = frame(term.screen());
        f.scroll_px = 4;
        let batch = build_batch(&f, &theme(), METRICS, &mut FakeGlyphs::default());
        // The history row's last 4 pixels show above the region's, which
        // moved down with the view to 24, then up 5 for its offset (cut to
        // the rectangle), and the line partly shown after it is cut to the
        // grid's end.
        let first_column: Vec<_> = sorted(bounds(&batch, 0.0))
            .into_iter()
            .filter(|q| q.0 == 0.0)
            .collect();
        assert_eq!(
            first_column,
            [
                (0.0, 0.0, 10.0, 4.0),
                (0.0, 4.0, 10.0, 24.0),
                (0.0, 24.0, 10.0, 39.0),
                (0.0, 39.0, 10.0, 40.0),
            ]
        );
    }

    #[test]
    fn images_of_a_region_move_with_it_and_are_cut_to_its_rectangle() {
        let mut term = Terminal::new(4, 5, 0);
        term.feed(b"\x1b[?25l\x1b[4;1H\x1b_Ga=T,f=24,s=1,v=1,c=1,r=2;AAAA\x1b\\\x1b[1;1H");
        term.feed(b"\x1b]2254;a=d:i=1:x=1:w=2:y=2:h=3\x1b\\\x1b]2254;a=s:i=1:d=5\x1b\\");
        let batch = build_batch(
            &frame(term.screen()),
            &theme(),
            METRICS,
            &mut FakeGlyphs::default(),
        );
        let [image] = bounds(&batch, 3.0)[..] else {
            panic!("expected one image quad");
        };
        // Rows 3 to 4 (y 60 to 100) moved up a row and 15 pixels down: 55 to
        // 95, cut to the rectangle's end at 80, which shows 25 of 40 pixels.
        assert_eq!(image, (0.0, 55.0, 10.0, 80.0));
        let uv_bottom = batch.vertices[batch.images[0].0 * VERTEX_FLOATS..][4 * VERTEX_FLOATS + 3];
        assert!((uv_bottom - 25.0 / 40.0).abs() < 1e-6);
    }

    #[test]
    fn images_of_a_region_keep_their_offset_while_the_view_is_scrolled() {
        let mut term = Terminal::new(4, 6, 10);
        term.feed(b"\x1b[?25l\r\n\r\n\r\n\r\n\r\n\r\n\r\n\x1b[2;1H");
        term.feed(b"\x1b_Ga=T,f=24,s=1,v=1,c=1,r=2;AAAA\x1b\\\x1b[1;1H");
        // Rows 2 to 3 move up a line, so one row sticks out of the
        // rectangle, which covers rows 2 to 4.
        term.feed(b"\x1b]2254;a=d:i=1:x=1:w=2:y=2:h=3\x1b\\\x1b]2254;a=s:i=1:d=5\x1b\\");
        let image = |term: &Terminal| {
            let batch = build_batch(
                &frame(term.screen()),
                &theme(),
                METRICS,
                &mut FakeGlyphs::default(),
            );
            bounds(&batch, 3.0)
        };
        assert_eq!(image(&term), [(0.0, 20.0, 10.0, 55.0)]);
        // The view moves down a row with the rectangle, now rows 3 to 5, and
        // the image keeps its offset: 40 to 80 moved up to 35 to 75.
        term.screen_mut().scroll_display(1);
        assert_eq!(image(&term), [(0.0, 40.0, 10.0, 75.0)]);
    }

    #[test]
    fn images_of_a_region_are_cut_to_the_grid_while_the_view_is_scrolled() {
        let mut term = Terminal::new(4, 6, 10);
        term.feed(b"\x1b[?25l\r\n\r\n\r\n\r\n\r\n\r\n\r\n\x1b[4;1H");
        term.feed(b"\x1b_Ga=T,f=24,s=1,v=1,c=1,r=3;AAAA\x1b\\\x1b[1;1H");
        // The region covers rows 4 to 6 and the image all of them, moved up
        // a line by the scroll.
        term.feed(b"\x1b]2254;a=d:i=1:x=1:w=2:y=4:h=3\x1b\\\x1b]2254;a=s:i=1:d=5\x1b\\");
        term.screen_mut().scroll_display(2);
        let batch = build_batch(
            &frame(term.screen()),
            &theme(),
            METRICS,
            &mut FakeGlyphs::default(),
        );
        let [(_, _, _, bottom)] = bounds(&batch, 3.0)[..] else {
            panic!("expected one image quad");
        };
        assert!(bottom <= 120.0, "{bottom} is below the grid");
    }

    #[test]
    fn images_wider_than_a_region_are_neither_moved_nor_cut() {
        let mut term = Terminal::new(4, 5, 0);
        term.feed(b"\x1b[?25l\x1b[3;1H\x1b_Ga=T,f=24,s=1,v=1,c=4,r=1;AAAA\x1b\\\x1b[1;1H");
        term.feed(b"\x1b]2254;a=d:i=1:x=1:w=2:y=2:h=3\x1b\\\x1b]2254;a=s:i=1:d=5\x1b\\");
        let batch = build_batch(
            &frame(term.screen()),
            &theme(),
            METRICS,
            &mut FakeGlyphs::default(),
        );
        assert_eq!(bounds(&batch, 3.0), [(0.0, 40.0, 40.0, 60.0)]);
    }

    #[test]
    fn a_wide_cell_at_the_last_column_of_a_region_moves_with_it() {
        // Its quad is centered on the rectangle's edge.
        let mut vertices = Batch::default();
        vertices.rect(10.0, 0.0, 20.0, 20.0, Rgb::new(1, 2, 3));
        shift_quads(
            &mut vertices.vertices,
            0,
            [0.0, 0.0, 20.0, 20.0],
            (0.0, 5.0),
            true,
        );
        assert_eq!(bounds(&vertices, 0.0), [(10.0, 5.0, 20.0, 20.0)]);
        // One that starts at the edge belongs to the next cell.
        let mut vertices = Batch::default();
        vertices.rect(20.0, 0.0, 10.0, 20.0, Rgb::new(1, 2, 3));
        shift_quads(
            &mut vertices.vertices,
            0,
            [0.0, 0.0, 20.0, 20.0],
            (0.0, 5.0),
            true,
        );
        assert_eq!(bounds(&vertices, 0.0), [(20.0, 0.0, 30.0, 20.0)]);
    }

    #[test]
    fn selection_is_highlighted() {
        let mut term = Terminal::new(4, 1, 0);
        term.feed(b"\x1b[?25lab");
        let mut selection = Selection::new(Point { line: 0, col: 0 });
        selection.update(Point { line: 0, col: 1 });
        let mut f = frame(term.screen());
        f.selection = Some(&selection);
        let batch = build_batch(&f, &theme(), METRICS, &mut FakeGlyphs::default());
        // Two highlighted backgrounds come before the glyphs.
        assert_eq!(batch.quads(), 4);
        assert_eq!(quad_at(&batch, 0).1, theme().foreground.to_f32());
        assert_eq!(quad_at(&batch, 2).1, theme().background.to_f32());
    }

    #[test]
    fn hint_labels_cover_the_start_of_their_targets() {
        use crate::hints::{self, Patterns};
        use crate::links::Detector;
        let mut term = Terminal::new(20, 1, 0);
        term.feed(b"\x1b[?25l  abc1234");
        let detector = Detector::try_new(&[], &[]).unwrap();
        let patterns = Patterns::try_new(&[]).unwrap();
        let targets = hints::find(term.screen(), &detector, &patterns, |_| None, |_| false);
        let hints = Hints::new(targets, crate::hints::DEFAULT_ALPHABET).unwrap();
        let mut f = frame(term.screen());
        f.hints = Some(&hints);
        let t = theme();
        let batch = build_batch(&f, &t, METRICS, &mut FakeGlyphs::default());
        // Over the text: the label "a" in the background color on yellow.
        let n = batch.quads();
        let x = 2.0 * METRICS.width as f32;
        assert_eq!(quad_at(&batch, n - 2).0, (x, 0.0));
        assert_eq!(quad_at(&batch, n - 2).1, t.indexed(3).to_f32());
        assert_eq!(quad_at(&batch, n - 1).1, t.background.to_f32());
    }

    /// A glyph drawn, its style and where.
    type Drawn = (char, Style, (f32, f32));

    /// What draws `lines` as a dialog on a blank screen of this size: the
    /// rectangle of the box, as (x, y, width, height), and where each
    /// glyph goes.
    fn dialog(cols: usize, rows: usize, lines: &[&str]) -> ([f32; 4], Vec<Drawn>) {
        let mut term = Terminal::new(cols, rows, 0);
        term.feed(b"\x1b[?25l");
        let lines: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        let mut f = frame(term.screen());
        f.dialog = Some(&lines);
        let mut glyphs = FakeGlyphs::default();
        let batch = build_batch(&f, &theme(), METRICS, &mut glyphs);
        // The background and the four sides of the border come first.
        assert_eq!(quad_at(&batch, 0).1, theme().background.to_f32());
        assert_eq!(quad_at(&batch, 1).1, theme().foreground.to_f32());
        let v = &batch.vertices;
        let end = 4 * VERTEX_FLOATS;
        let text = glyphs.0.iter().zip(5..);
        (
            [v[0], v[1], v[end] - v[0], v[end + 1] - v[1]],
            text.map(|(&(c, style), i)| (c, style, quad_at(&batch, i).0))
                .collect(),
        )
    }

    #[test]
    fn dialogs_are_boxes_in_the_middle() {
        let (rect, text) = dialog(20, 9, &["Hello?", "", "ab"]);
        // 6 + 4 columns and 3 + 2 rows, of 10 by 20 pixels.
        assert_eq!(rect, [50.0, 40.0, 100.0, 100.0]);
        assert_eq!(text[0], ('H', Style::Bold, (70.0, 60.0)));
        assert_eq!(text[6], ('a', Style::Regular, (90.0, 100.0)));
        assert_eq!(text.len(), 8);
    }

    #[test]
    fn dialogs_stay_inside_small_windows() {
        // Too low for the blank rows.
        let (rect, text) = dialog(20, 3, &["Hello?", "", "ab"]);
        assert_eq!(rect, [50.0, 0.0, 100.0, 40.0]);
        assert_eq!(text[6], ('a', Style::Regular, (90.0, 20.0)));
        // Too small for the text.
        let (rect, text) = dialog(2, 1, &["Hello?", "", "ab"]);
        assert_eq!(rect, [0.0, 0.0, 20.0, 20.0]);
        let drawn: Vec<char> = text.iter().map(|t| t.0).collect();
        assert_eq!(drawn, ['H', 'e']);
    }

    #[test]
    fn marked_files_have_their_own_colors() {
        use std::path::PathBuf;

        use crate::file_marks::FileMark;
        let mut term = Terminal::new(10, 1, 0);
        term.feed(b"ab");
        let mut marks = FileMarks::default();
        marks.add(FileMark {
            start: Point { line: 0, col: 1 },
            end: Point { line: 0, col: 1 },
            path: PathBuf::from("b"),
        });
        let mut f = frame(term.screen());
        f.file_marks = Some(&marks);
        let mut t = theme();
        let batch = build_batch(&f, &t, METRICS, &mut FakeGlyphs::default());
        // One highlighted background, in palette blue, before the glyphs.
        assert_eq!(quad_at(&batch, 0).1, t.indexed(4).to_f32());
        t.mark_background = Some(Rgb::new(1, 2, 3));
        let batch = build_batch(&f, &t, METRICS, &mut FakeGlyphs::default());
        assert_eq!(quad_at(&batch, 0).1, Rgb::new(1, 2, 3).to_f32());
        // The selection wins over a mark.
        let mut selection = Selection::new(Point { line: 0, col: 0 });
        selection.update(Point { line: 0, col: 1 });
        f.selection = Some(&selection);
        let batch = build_batch(&f, &t, METRICS, &mut FakeGlyphs::default());
        assert_eq!(quad_at(&batch, 1).1, t.foreground.to_f32());
    }

    #[test]
    fn search_matches_have_their_own_colors() {
        let mut term = Terminal::new(10, 1, 0);
        term.feed(b"\x1b[?25labab");
        let at = |col| Point { line: 0, col };
        // The search is at the second match, which is also selected.
        let matches = Matches::in_view(term.screen(), "b", Some((at(3), at(3))));
        let mut selection = Selection::new(at(2));
        selection.update(at(3));
        let mut f = frame(term.screen());
        f.matches = Some(&matches);
        f.selection = Some(&selection);
        let mut t = theme();
        let backgrounds = |t: &Theme| {
            let batch = build_batch(&f, t, METRICS, &mut FakeGlyphs::default());
            [0, 1, 2].map(|i| quad_at(&batch, i).1)
        };
        let (other, selected, current) = (t.indexed(6), t.foreground, t.indexed(3));
        assert_eq!(
            backgrounds(&t),
            [other, selected, current].map(|c| c.to_f32())
        );
        t.search_background = Some(Rgb::new(1, 2, 3));
        t.search_current_background = Some(Rgb::new(4, 5, 6));
        assert_eq!(
            backgrounds(&t),
            [Rgb::new(1, 2, 3), selected, Rgb::new(4, 5, 6)].map(|c| c.to_f32())
        );
    }

    #[test]
    fn preedit_replaces_cursor() {
        let mut term = Terminal::new(10, 1, 0);
        term.feed(b"$ ");
        let preedit = Preedit {
            text: "日本".into(),
            cursor: Some((3, 3)),
        };
        let mut f = frame(term.screen());
        f.preedit = Some(&preedit);
        let mut glyphs = FakeGlyphs::default();
        let batch = build_batch(&f, &theme(), METRICS, &mut glyphs);
        assert_eq!(
            glyphs
                .0
                .iter()
                .filter(|(c, _)| *c == '日' || *c == '本')
                .count(),
            2
        );
        // Per character: background, glyph, underline; plus the beam.
        let beam = quad_at(&batch, batch.quads() - 1);
        assert_eq!(beam.0, (40.0, 0.0));
    }

    #[test]
    fn preedit_keeps_marks_sent_apart_from_their_letter() {
        let term = Terminal::new(10, 1, 0);
        let preedit = Preedit {
            text: "e\u{301}a".into(),
            cursor: Some((3, 3)),
        };
        let mut f = frame(term.screen());
        f.preedit = Some(&preedit);
        let mut glyphs = FakeGlyphs::default();
        let batch = build_batch(&f, &theme(), METRICS, &mut glyphs);
        let clusters = glyphs.3.clone();
        assert_eq!(clusters, ["e\u{301}"]);
        // The mark takes no cell: the cursor is after the one letter.
        let beam = quad_at(&batch, batch.quads() - 1);
        assert_eq!(beam.0.0, METRICS.width as f32);
    }

    /// The preedit's characters drawn, in order, and the beam's column.
    fn drawn_preedit(cols: usize, typed: &[u8], preedit: &Preedit) -> (String, Option<f32>) {
        let mut term = Terminal::new(cols, 1, 0);
        term.feed(typed);
        let mut f = frame(term.screen());
        f.preedit = Some(preedit);
        let mut glyphs = FakeGlyphs::default();
        let batch = build_batch(&f, &theme(), METRICS, &mut glyphs);
        let chars = glyphs
            .0
            .iter()
            .map(|&(c, _)| c)
            .filter(|c| preedit.text.contains(*c))
            .collect();
        let beam = preedit.cursor.map(|_| {
            let (x, _) = quad_at(&batch, batch.quads() - 1).0;
            x / METRICS.width as f32
        });
        (chars, beam)
    }

    #[test]
    fn preedit_past_the_line_end_moves_left_to_fit() {
        let preedit = Preedit {
            text: "xyz".into(),
            cursor: Some((3, 3)),
        };
        // Cursor at column 4 of 6: "xyz" and the beam after it need 4.
        assert_eq!(
            drawn_preedit(6, b"abcd", &preedit),
            ("xyz".into(), Some(5.0))
        );
        let preedit = Preedit {
            text: "xyz".into(),
            cursor: None,
        };
        assert_eq!(drawn_preedit(3, b"ab", &preedit), ("xyz".into(), None));
    }

    #[test]
    fn preedit_leaves_no_grid_text_where_a_wide_character_was_left_out() {
        let mut term = Terminal::new(3, 1, 0);
        term.feed(b"q\r");
        let preedit = Preedit {
            text: "a\u{65e5}b".into(),
            cursor: Some((5, 5)),
        };
        let mut f = frame(term.screen());
        f.preedit = Some(&preedit);
        let t = theme();
        let batch = build_batch(&f, &t, METRICS, &mut FakeGlyphs::default());
        // Column 0 held a cell of the wide character, which is left out:
        // the background covers the grid's "q" there.
        let covered = (0..batch.quads())
            .map(|i| quad_at(&batch, i))
            .any(|(pos, color, _)| pos == (0.0, 0.0) && color == t.background.to_f32());
        assert!(covered);
        assert_eq!(drawn_preedit(3, b"", &preedit), ("b".into(), Some(2.0)));
    }

    #[test]
    fn preedit_column_follows_the_drawn_preedit() {
        let preedit = Preedit {
            text: "xyz".into(),
            cursor: Some((3, 3)),
        };
        assert_eq!(preedit_column(&preedit, 1, 10), 1);
        assert_eq!(preedit_column(&preedit, 4, 6), 2);
        assert_eq!(preedit_column(&preedit, 2, 3), 0);
    }

    #[test]
    fn preedit_longer_than_the_line_shows_its_cursor() {
        let preedit = Preedit {
            text: "xyz".into(),
            cursor: Some((3, 3)),
        };
        assert_eq!(drawn_preedit(3, b"ab", &preedit), ("yz".into(), Some(2.0)));
        let preedit = Preedit {
            text: "vwxyz".into(),
            cursor: Some((1, 1)),
        };
        assert_eq!(drawn_preedit(3, b"", &preedit), ("vwx".into(), Some(1.0)));
    }
}
