//! CPU rendering into shared-memory buffers (`wl_shm`). Draws the same
//! [`Batch`] as the GL backend, without loading a GPU driver.
//!
//! Only what changed is repainted. The window is split into horizontal
//! bands, one per text row plus the padding above and below, and each band
//! gets a fingerprint of everything drawn in it, with the quads' vertical
//! positions taken from the band's top. A buffer remembers the fingerprints
//! of what it holds, so only differing bands are repainted, and only bands
//! that differ from the previous frame are damaged.
//!
//! When the text moves, by new output or by scrolling the view, by whole
//! rows and by pixels, the bands follow it, their tops moving with the
//! lines (the shifted grid's first and last bands show part of a line). The
//! rows of pixels of the previous frame in the buffer are moved by the same
//! distance, and the bands whose fingerprint equals that of the band the
//! text came from are kept; the rest, such as the line that scrolled in,
//! are repainted. The surface is damaged all over the grid then, as the
//! compositor has nothing that stayed in place.

use std::hash::{BuildHasher, Hasher};
use std::mem;

use foldhash::fast::FixedState;
use smithay_client_toolkit::shm::Shm;
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use wayland_client::protocol::wl_shm;
use wayland_client::protocol::wl_surface::WlSurface;

use super::atlas::{ATLAS_SIZE, Atlas, COLOR_ATLAS_SIZE};
use super::{Batch, Frame, Glyphs, Layers, Theme, VERTEX_FLOATS};
use crate::color::premultiply_channel;
use crate::font::{Fonts, Glyph};
use crate::terminal::graphics::Image;

/// The largest the glyph atlas grows to: 16 MiB, taken only by a window
/// that showed more glyphs than 2048×2048 holds (some 18,000 at 12 pt),
/// which would otherwise rasterize them again and again.
const MAX_ATLAS_SIZE: u32 = 4096;
/// The largest the color atlas grows to: 16 MiB.
const MAX_COLOR_ATLAS_SIZE: u32 = 2048;
/// A pool this many times larger than the window needs is replaced by a
/// smaller one; it never shrinks on its own.
const POOL_SLACK: usize = 4;

/// Draws batches on the CPU into shared-memory buffers. Only the bands of
/// rows that changed since a buffer was last drawn are redrawn.
pub struct Renderer {
    surface: WlSurface,
    shm: Shm,
    pool: SlotPool,
    /// Buffers of the current size, with the band fingerprints of what each
    /// holds (empty: unknown). One is free unless the compositor still holds
    /// all of them.
    buffers: Vec<(Buffer, Held)>,
    /// What the last frame presented holds.
    presented: Held,
    pub glyphs: Glyphs,
    pub(super) layers: Layers,
    /// The atlas image, one coverage byte per pixel; allocated when the
    /// first glyph is drawn, and again when the atlas grows.
    atlas_pixels: Vec<u8>,
    /// The color atlas, premultiplied BGRA like the buffers; allocated when
    /// the first emoji is drawn.
    color_pixels: Vec<u8>,
    pub theme: Theme,
    size: (u32, u32),
    scratch: Scratch,
}

/// How the grid was laid out in a frame, which decides whether what was
/// drawn then can be moved to fit another frame.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Grid {
    /// The top of the grid in pixels, the height of a row and the number of
    /// rows, and the height of the window.
    origin: u32,
    cell: u32,
    rows: usize,
    height: u32,
    /// The line shown in the top row, counted from the first one ever, and
    /// how many pixels the grid is drawn down from its place.
    line: i64,
    shift: u32,
}

/// What a buffer, or the last frame presented, holds.
#[derive(Debug, Default, Clone)]
struct Held {
    /// The band fingerprints; empty when unknown.
    fingerprints: Vec<u64>,
    grid: Grid,
}

/// How what a frame holds fits another: by how many bands and pixel rows
/// its lines are lower in the other, or `None` when the grids differ.
fn scrolled(held: &Grid, grid: &Grid) -> Option<(i64, i64)> {
    let same = |a: &Grid, b: &Grid| {
        (a.origin, a.cell, a.rows, a.height) == (b.origin, b.cell, b.rows, b.height)
    };
    if !same(held, grid) {
        return None;
    }
    let bands = held.line - grid.line;
    let pixels = bands * i64::from(grid.cell) + i64::from(grid.shift) - i64::from(held.shift);
    Some((bands, pixels))
}

/// What of a frame's pixels already exist in a buffer, and what to do to
/// the buffer to have them where they belong.
struct Reuse<'held> {
    /// The fingerprints of what is held; empty when none of it can be used.
    held: &'held [u64],
    /// The grid's bands of the buffer are this many bands lower in the
    /// frame, once its pixel rows are moved by `pixels`. `None` when none
    /// of the grid's bands can be kept.
    shift: Option<i64>,
    pixels: i64,
}

impl<'held> Reuse<'held> {
    /// What of `held` the frame with `fingerprints` in `bands` can use. The
    /// grid is moved only when `may_move`, and when enough of it is kept
    /// to be worth it.
    fn new(
        held: &'held Held,
        grid: &Grid,
        bands: &[(u32, u32)],
        fingerprints: &[u64],
        may_move: bool,
    ) -> Reuse<'held> {
        let none = Reuse {
            held: &[],
            shift: None,
            pixels: 0,
        };
        let Some((moved, pixels)) = scrolled(&held.grid, grid) else {
            return none;
        };
        let reuse = |shift: Option<i64>, pixels| Reuse {
            held: &held.fingerprints,
            shift,
            pixels,
        };
        if pixels == 0 {
            return reuse(Some(0), 0);
        }
        if !may_move {
            return reuse(None, 0);
        }
        // Moving rows costs time: only when most of the grid is kept.
        let in_grid = (1..bands.len() - 1).filter(|&i| bands[i].0 != bands[i].1);
        let total = in_grid.clone().count();
        let kept = in_grid
            .filter(|&i| kept(i, fingerprints, &held.fingerprints, Some(moved)))
            .count();
        if kept > 0 && kept * 4 >= total {
            reuse(Some(moved), pixels)
        } else {
            reuse(None, 0)
        }
    }
}

/// The buffers a frame is worked out in, kept from frame to frame so that
/// they are not allocated again each time.
#[derive(Default)]
struct Scratch {
    bands: Vec<(u32, u32)>,
    hashers: Vec<<FixedState as BuildHasher>::Hasher>,
    /// The band fingerprints of the frame being drawn.
    fingerprints: Vec<u64>,
    /// The pixel rows that differ from the last frame presented.
    damage: Vec<(u32, u32)>,
    /// The pixel rows that differ from what the buffer drawn on holds.
    stale: Vec<(u32, u32)>,
    /// The pixel rows to repaint, one flag each.
    rows: Vec<bool>,
    /// The image column of each window column, for one image.
    columns: Vec<usize>,
}

impl Renderer {
    pub fn try_new(
        shm: &Shm,
        surface: WlSurface,
        size: (u32, u32),
        fonts: Fonts,
        theme: Theme,
    ) -> Result<Renderer, String> {
        let len = (size.0.max(1) * size.1.max(1) * 4) as usize;
        let pool = SlotPool::new(len, shm).map_err(|e| format!("wl_shm pool: {e}"))?;
        log::info!("rendering on the CPU");
        Ok(Renderer {
            surface,
            shm: Shm::from(shm.wl_shm().clone()),
            pool,
            buffers: Vec::new(),
            presented: Held::default(),
            glyphs: Glyphs {
                fonts,
                atlas: Atlas::new(
                    ATLAS_SIZE,
                    MAX_ATLAS_SIZE,
                    COLOR_ATLAS_SIZE,
                    MAX_COLOR_ATLAS_SIZE,
                ),
            },
            layers: Layers::default(),
            atlas_pixels: Vec::new(),
            color_pixels: Vec::new(),
            theme,
            size,
            scratch: Scratch::default(),
        })
    }

    /// Resizes the drawable, in physical pixels.
    pub fn resize(&mut self, size: (u32, u32)) {
        if size == self.size {
            return;
        }
        self.size = size;
        self.buffers.clear();
        self.presented = Held::default();
        // The pool only ever grows: after a window was large, most of it
        // would stay mapped for nothing.
        let len = (size.0.max(1) * size.1.max(1) * 4) as usize;
        if self.pool.len() > len.saturating_mul(POOL_SLACK) {
            match SlotPool::new(len, &self.shm) {
                Ok(pool) => self.pool = pool,
                Err(e) => log::debug!("keeping the large wl_shm pool: {e}"),
            }
        }
    }

    /// Draws and presents a frame (this commits the surface).
    pub fn draw(&mut self, frame: &Frame) -> Result<(), String> {
        let metrics = self.glyphs.fonts.metrics;
        let theme = self.theme.effective(frame.screen);
        let pixels = &mut self.atlas_pixels;
        let color_pixels = &mut self.color_pixels;
        // The image is (re)allocated when the atlas first needs it or has
        // grown; a grown atlas was repacked, so nothing in it is kept.
        let store = |x: u32, y: u32, side: u32, glyph: &Glyph| {
            let w = glyph.width as usize;
            let side = side as usize;
            if glyph.color {
                if color_pixels.len() != side * side * 4 {
                    *color_pixels = vec![0; side * side * 4];
                }
                for (row, src) in glyph.data.chunks_exact(w * 4).enumerate() {
                    let start = ((y as usize + row) * side + x as usize) * 4;
                    let dst = &mut color_pixels[start..start + w * 4];
                    for (d, &[r, g, b, a]) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(src.as_chunks::<4>().0)
                    {
                        *d = [b, g, r, a];
                    }
                }
                return;
            }
            if pixels.len() != side * side {
                *pixels = vec![0; side * side];
            }
            for (row, src) in glyph.data.chunks_exact(w).enumerate() {
                let start = (y as usize + row) * side + x as usize;
                pixels[start..start + w].copy_from_slice(src);
            }
        };
        self.glyphs.build(frame, &theme, &mut self.layers, store);
        let batch = &self.layers.batch;

        let (w, h) = (self.size.0.max(1), self.size.1.max(1));
        let background = premultiply(theme.background.to_f32(), theme.opacity);
        let scratch = &mut self.scratch;
        bands(
            frame.origin.1,
            metrics.height,
            frame.screen.rows(),
            h,
            frame.scroll_px.min(metrics.height.saturating_sub(1)),
            &mut scratch.bands,
        );
        let screen = frame.screen;
        let grid = Grid {
            origin: frame.origin.1,
            cell: metrics.height,
            rows: screen.rows(),
            height: h,
            line: screen.grid().scrolled as i64 - screen.display_offset() as i64,
            shift: frame.scroll_px.min(metrics.height.saturating_sub(1)),
        };
        let generation = self.glyphs.atlas.generation();
        fingerprint(
            batch,
            &scratch.bands,
            background,
            generation,
            &mut scratch.hashers,
            &mut scratch.fingerprints,
        );
        // The surface keeps what is in place; moved lines are damaged.
        let shown = Reuse::new(
            &self.presented,
            &grid,
            &scratch.bands,
            &scratch.fingerprints,
            false,
        );
        changed(
            &scratch.bands,
            &scratch.fingerprints,
            shown.held,
            shown.shift,
            &mut scratch.damage,
        );
        if scratch.damage.is_empty() {
            // Nothing changed; commit anyway so the frame callback fires.
            self.surface.damage_buffer(0, 0, 1, 1);
            self.surface.commit();
            return Ok(());
        }

        let free = self
            .buffers
            .iter()
            .position(|(b, _)| b.canvas(&mut self.pool).is_some());
        let index = match free {
            Some(i) => i,
            None => {
                let (buffer, _) = self
                    .pool
                    .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
                    .map_err(|e| format!("wl_shm buffer: {e}"))?;
                self.buffers.push((buffer, Held::default()));
                self.buffers.len() - 1
            }
        };
        let (buffer, held) = &mut self.buffers[index];
        let canvas = buffer
            .canvas(&mut self.pool)
            .ok_or("wl_shm buffer is busy")?;
        let images: Vec<Option<&Image>> = batch
            .images
            .iter()
            .map(|&(_, uid)| frame.screen.image(uid))
            .collect();
        let atlases = Atlases {
            coverage: &self.atlas_pixels,
            color: &self.color_pixels,
            images: &images,
        };
        repaint(
            batch,
            &atlases,
            canvas,
            (w, h),
            background,
            &grid,
            held,
            scratch,
        );
        buffer
            .attach_to(&self.surface)
            .map_err(|e| format!("wl_shm attach: {e:?}"))?;
        for &(y0, y1) in &scratch.damage {
            self.surface
                .damage_buffer(0, y0 as i32, w as i32, (y1 - y0) as i32);
        }
        self.surface.commit();
        held.fingerprints.clone_from(&scratch.fingerprints);
        held.grid = grid;
        mem::swap(&mut self.presented.fingerprints, &mut scratch.fingerprints);
        self.presented.grid = grid;
        Ok(())
    }
}

/// Brings `canvas` (ARGB8888, `size` pixels), which holds `held`, to the
/// frame whose bands and fingerprints are in `scratch`: moves the rows
/// that moved with the text, and repaints the bands that are not what it
/// has where they are. Leaves `held` unknown, as the canvas is changed
/// before it is known to be presented; the caller sets it then.
#[expect(clippy::too_many_arguments, reason = "the pieces of one frame")]
fn repaint(
    batch: &Batch,
    atlases: &Atlases,
    canvas: &mut [u8],
    size: (u32, u32),
    clear: [u8; 4],
    grid: &Grid,
    held: &mut Held,
    scratch: &mut Scratch,
) {
    let usable = Reuse::new(held, grid, &scratch.bands, &scratch.fingerprints, true);
    let (pixels, moved) = (usable.pixels, usable.shift.is_some());
    scratch.rows.clear();
    scratch.rows.resize(size.1 as usize, false);
    changed(
        &scratch.bands,
        &scratch.fingerprints,
        usable.held,
        usable.shift,
        &mut scratch.stale,
    );
    for &(y0, y1) in &scratch.stale {
        scratch.rows[y0 as usize..y1 as usize].fill(true);
    }
    held.fingerprints.clear();
    if moved {
        let rows = (scratch.bands[1].0, scratch.bands[scratch.bands.len() - 2].1);
        move_rows(canvas, size.0, rows, pixels);
    }
    paint(
        batch,
        atlases,
        canvas,
        size,
        clear,
        (&scratch.rows, &mut scratch.columns),
    );
}

/// A color with `alpha` as ARGB8888 bytes in memory order (little-endian:
/// blue, green, red, alpha), premultiplied.
fn premultiply([r, g, b]: [f32; 3], alpha: f32) -> [u8; 4] {
    let byte = |v: f32| (v * alpha * 255.0).round() as u8;
    [byte(b), byte(g), byte(r), (alpha * 255.0).round() as u8]
}

/// The window's horizontal bands, as pixel rows `[start, end)`: the padding
/// above the grid, the part of the line above the top row that shows when
/// the grid is `shift` pixels down (empty when it isn't), one band per text
/// row, the last cut to the grid's end, and the rest below. Replaces the
/// contents of `bands`, which has `rows + 3` of them.
fn bands(
    top: u32,
    cell_height: u32,
    rows: usize,
    height: u32,
    shift: u32,
    bands: &mut Vec<(u32, u32)>,
) {
    bands.clear();
    let at = |y: u32| y.min(height);
    let bottom = at(top + rows as u32 * cell_height);
    bands.push((0, at(top)));
    bands.push((at(top), at(top + shift)));
    for row in 0..rows as u32 {
        let y = at(top + shift + row * cell_height).min(bottom);
        bands.push((y, at(y + cell_height).min(bottom)));
    }
    bands.push((bottom, height));
}

/// A fingerprint per band of everything drawn in it, in `out`: what each
/// quad is and where it is from the band's top, and how high the band is,
/// so that bands showing the same at different places have the same one.
/// `hashers` is scratch space.
fn fingerprint(
    batch: &Batch,
    bands: &[(u32, u32)],
    clear: [u8; 4],
    atlas: u64,
    hashers: &mut Vec<<FixedState as BuildHasher>::Hasher>,
    out: &mut Vec<u64>,
) {
    let state = FixedState::default();
    hashers.clear();
    hashers.extend(bands.iter().map(|&(y0, y1)| {
        let mut hasher = state.build_hasher();
        hasher.write_u32(y1 - y0);
        hasher.write(&clear);
        // Quads only say where in the atlas their glyph is; after the
        // atlas is cleared, another glyph may be there.
        hasher.write_u64(atlas);
        hasher
    }));
    let mut images = batch.images.iter().peekable();
    for (i, quad) in batch
        .vertices
        .as_chunks::<{ 6 * VERTEX_FLOATS }>()
        .0
        .iter()
        .enumerate()
    {
        // The first vertex has the top-left corner, texture coordinate,
        // color and mode; the fifth the bottom-right corner and texture
        // coordinate.
        let first = &quad[..VERTEX_FLOATS];
        let last = &quad[4 * VERTEX_FLOATS..4 * VERTEX_FLOATS + 4];
        let image = images.next_if(|(v, _)| *v == i * 6).map(|&(_, uid)| uid);
        let (y0, y1) = (first[1].round() as i64, last[1].round() as i64);
        // The bands go down the window, so the first one this quad can touch
        // is found directly; there are thousands of quads per frame.
        let start = bands.partition_point(|band| i64::from(band.1) <= y0);
        // Hashed once, then added to each band it touches, with where it is
        // in the band.
        let mut quad_hasher = state.build_hasher();
        // Not the vertical positions: those are added per band.
        for v in [first[0], first[2], first[3]]
            .iter()
            .chain(&first[4..])
            .chain(&[last[0], last[2], last[3]])
        {
            quad_hasher.write_u32(v.to_bits());
        }
        // Image uids start at 1.
        quad_hasher.write_u64(image.unwrap_or(0));
        let quad = quad_hasher.finish();
        for (band, hasher) in bands.iter().zip(hashers.iter_mut()).skip(start) {
            if i64::from(band.0) >= y1 {
                break;
            }
            hasher.write_u64(quad);
            hasher.write_i64(y0 - i64::from(band.0));
            hasher.write_i64(y1 - i64::from(band.0));
        }
    }
    out.clear();
    out.extend(hashers.iter().map(Hasher::finish));
}

/// Whether band `i` of a frame with the fingerprints `new` shows what the
/// buffer holding `old` has in the band it came from: with the grid's
/// bands moved down by `shift` bands, the others where they are. Nothing
/// is kept from an unknown buffer, or when the grid's bands can't be kept
/// (`shift` is `None`).
fn kept(i: usize, new: &[u64], old: &[u64], shift: Option<i64>) -> bool {
    if old.len() != new.len() {
        return false;
    }
    let grid = 1..new.len() - 1;
    let from = if grid.contains(&i) {
        let Some(shift) = shift else {
            return false;
        };
        usize::try_from(i as i64 - shift)
            .ok()
            .filter(|f| grid.contains(f))
    } else {
        Some(i)
    };
    from.is_some_and(|from| old[from] == new[i])
}

/// The bands that don't show what `old` has in the band they come from (see
/// [`kept`]; all when `old` is unknown), merged into contiguous pixel row
/// ranges, in `ranges`.
fn changed(
    bands: &[(u32, u32)],
    new: &[u64],
    old: &[u64],
    shift: Option<i64>,
    ranges: &mut Vec<(u32, u32)>,
) {
    ranges.clear();
    for (i, &(y0, y1)) in bands.iter().enumerate() {
        if y0 == y1 || kept(i, new, old, shift) {
            continue;
        }
        match ranges.last_mut() {
            Some(last) if last.1 == y0 => last.1 = y1,
            _ => ranges.push((y0, y1)),
        }
    }
}

/// Moves the pixel rows `[y0, y1)` of `canvas` (ARGB8888, `width` pixels
/// wide, no row padding) down by `by` rows, up when negative. Rows that
/// are moved in from outside the range are left as they were.
fn move_rows(canvas: &mut [u8], width: u32, (y0, y1): (u32, u32), by: i64) {
    let stride = width as usize * 4;
    let distance = by.unsigned_abs().min(u64::from(y1 - y0)) as usize;
    let (y0, y1) = (y0 as usize, y1 as usize);
    if distance == 0 || distance >= y1 - y0 {
        return;
    }
    let (from, to) = if by > 0 {
        (y0..y1 - distance, y0 + distance)
    } else {
        (y0 + distance..y1, y0)
    };
    canvas.copy_within(from.start * stride..from.end * stride, to * stride);
}

/// The atlas images: coverage and color emoji (BGRA), both square and
/// empty until needed, and the image of each image quad of the batch.
struct Atlases<'pixels> {
    coverage: &'pixels [u8],
    color: &'pixels [u8],
    images: &'pixels [Option<&'pixels Image>],
}

impl Atlases<'_> {
    /// The side of the coverage image, or of the color one.
    fn side(&self, color: bool) -> i64 {
        let pixels = if color {
            self.color.len() / 4
        } else {
            self.coverage.len()
        };
        pixels.isqrt() as i64
    }
}

/// Repaints the pixel rows of `canvas` (ARGB8888, `size` pixels, no row
/// padding) marked in `rows`: clears them to `clear` and draws the parts of
/// the quads of `batch` on them, sampling glyphs from `atlases`. `columns`
/// is scratch space.
fn paint(
    batch: &Batch,
    atlases: &Atlases,
    canvas: &mut [u8],
    size: (u32, u32),
    clear: [u8; 4],
    (rows, columns): (&[bool], &mut Vec<usize>),
) {
    let width = size.0 as usize;
    let dirty_rows = canvas
        .chunks_exact_mut(width * 4)
        .zip(rows)
        .filter(|(_, dirty)| **dirty);
    for (pixels, _) in dirty_rows {
        for pixel in pixels.as_chunks_mut::<4>().0 {
            *pixel = clear;
        }
    }
    let (width, height) = (size.0 as i64, size.1 as i64);
    let mut images = batch.images.iter().zip(atlases.images).peekable();
    for (i, quad) in batch
        .vertices
        .as_chunks::<{ 6 * VERTEX_FLOATS }>()
        .0
        .iter()
        .enumerate()
    {
        // Quads are axis-aligned: the first vertex is the top-left corner,
        // the fifth the bottom-right one.
        let first = &quad[..VERTEX_FLOATS];
        let last = &quad[4 * VERTEX_FLOATS..5 * VERTEX_FLOATS];
        let [x0, y0] = [first[0], first[1]].map(|v| v.round() as i64);
        let [x1, y1] = [last[0], last[1]].map(|v| v.round() as i64);
        if let Some((_, image)) = images.next_if(|((v, _), _)| *v == i * 6) {
            if let Some(image) = image {
                let uv = [first[2], first[3], last[2], last[3]];
                paint_image(image, uv, [x0, y0, x1, y1], canvas, size, rows, columns);
            }
            continue;
        }
        let color = premultiply([first[4], first[5], first[6]], 1.0);
        let alpha = (first[7] * 255.0).round() as u32;
        let mode = first[8].round() as u8;
        if mode == 2 && atlases.color.is_empty() {
            continue;
        }
        // Glyphs are drawn 1:1, so a pixel maps to one atlas texel.
        let size = atlases.side(mode == 2);
        let [u0, v0] = [first[2], first[3]].map(|t| (t * size as f32).round() as i64);

        for y in y0.max(0)..y1.min(height) {
            if !rows[y as usize] {
                continue;
            }
            let row = (y * width) as usize * 4;
            for x in x0.max(0)..x1.min(width) {
                let pixel = &mut canvas[row + x as usize * 4..][..4];
                let texel = ((v0 + y - y0) * size + u0 + x - x0) as usize;
                match mode {
                    0 => blend(pixel, color, alpha),
                    1 => blend(
                        pixel,
                        color,
                        alpha * u32::from(atlases.coverage[texel]) / 255,
                    ),
                    _ => blend_premultiplied(pixel, &atlases.color[texel * 4..][..4]),
                }
            }
        }
    }
}

/// Draws the part `uv` (normalized) of an image into the pixel rectangle
/// `[x0, y0, x1, y1]` of the rows marked in `rows`, sampling the nearest
/// pixel. `columns` is scratch space.
fn paint_image(
    image: &Image,
    uv: [f32; 4],
    [x0, y0, x1, y1]: [i64; 4],
    canvas: &mut [u8],
    size: (u32, u32),
    rows: &[bool],
    columns: &mut Vec<usize>,
) {
    let (width, height) = (size.0 as i64, size.1 as i64);
    let (iw, ih) = (image.width as f32, image.height as f32);
    let [u0, v0, u1, v1] = uv;
    let (dw, dh) = ((x1 - x0).max(1) as f32, (y1 - y0).max(1) as f32);
    let (left, right) = (x0.max(0), x1.min(width));
    // The image column of each window column: the same on every row.
    columns.clear();
    columns.extend((left..right).map(|x| {
        let u = u0 + ((x - x0) as f32 + 0.5) / dw * (u1 - u0);
        ((u * iw) as i64).clamp(0, iw as i64 - 1) as usize
    }));
    for y in y0.max(0)..y1.min(height) {
        if !rows[y as usize] {
            continue;
        }
        let v = v0 + ((y - y0) as f32 + 0.5) / dh * (v1 - v0);
        let ty = ((v * ih) as i64).clamp(0, ih as i64 - 1) as usize;
        let row = (y * width) as usize * 4;
        for (x, &tx) in (left..right).zip(columns.iter()) {
            let i = (ty * image.width as usize + tx) * 4;
            let Some([r, g, b, a]) = image
                .pixels
                .get(i..i + 4)
                .and_then(|p| <[u8; 4]>::try_from(p).ok())
            else {
                continue;
            };
            let pixel = &mut canvas[row + x as usize * 4..][..4];
            match a {
                0 => {}
                // Most images are opaque: nothing to blend.
                255 => pixel.copy_from_slice(&[b, g, r, a]),
                _ => {
                    let pre = |c: u8| premultiply_channel(c, a);
                    blend_premultiplied(pixel, &[pre(b), pre(g), pre(r), a]);
                }
            }
        }
    }
}

/// Draws a premultiplied color over a premultiplied pixel.
pub(super) fn blend_premultiplied(pixel: &mut [u8], src: &[u8]) {
    let keep = 255 - u32::from(src[3]);
    for (dst, &s) in pixel.iter_mut().zip(src) {
        *dst = (u32::from(s) + (u32::from(*dst) * keep + 127) / 255).min(255) as u8;
    }
}

/// Draws opaque `color` with coverage `a` (0–255) over a premultiplied pixel.
fn blend(pixel: &mut [u8], color: [u8; 4], a: u32) {
    match a {
        0 => {}
        255 => pixel.copy_from_slice(&color),
        _ => {
            let keep = 255 - a;
            for (dst, src) in pixel.iter_mut().zip(color) {
                *dst = ((u32::from(src) * a + u32::from(*dst) * keep + 127) / 255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::Rgb;
    use crate::renderer::GlyphInfo;

    const CLEAR: [u8; 4] = [0x18, 0x18, 0x18, 0xff];

    // The functions under test fill buffers they are given; these return
    // fresh ones.
    fn bands(top: u32, cell_height: u32, rows: usize, height: u32) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        super::bands(top, cell_height, rows, height, 0, &mut out);
        out
    }

    fn fingerprint(batch: &Batch, bands: &[(u32, u32)], clear: [u8; 4], atlas: u64) -> Vec<u64> {
        let mut out = Vec::new();
        super::fingerprint(batch, bands, clear, atlas, &mut Vec::new(), &mut out);
        out
    }

    fn changed(bands: &[(u32, u32)], new: &[u64], old: &[u64]) -> Vec<(u32, u32)> {
        changed_by(bands, new, old, Some(0))
    }

    fn changed_by(
        bands: &[(u32, u32)],
        new: &[u64],
        old: &[u64],
        shift: Option<i64>,
    ) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        super::changed(bands, new, old, shift, &mut out);
        out
    }

    fn paint(
        batch: &Batch,
        atlases: &Atlases,
        canvas: &mut [u8],
        size: (u32, u32),
        clear: [u8; 4],
        rows: &[bool],
    ) {
        super::paint(batch, atlases, canvas, size, clear, (rows, &mut Vec::new()));
    }

    fn pixel(canvas: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * width + x) * 4) as usize;
        canvas[i..i + 4].try_into().unwrap()
    }

    fn atlases(coverage: &[u8]) -> Atlases<'_> {
        Atlases {
            coverage,
            color: &[],
            images: &[],
        }
    }

    fn atlas_with(texels: &[(u32, u32, u8)]) -> Vec<u8> {
        let mut atlas = vec![0; (ATLAS_SIZE * ATLAS_SIZE) as usize];
        for &(x, y, v) in texels {
            atlas[(y * ATLAS_SIZE + x) as usize] = v;
        }
        atlas
    }

    #[test]
    fn premultiplies_in_memory_order() {
        assert_eq!(premultiply([1.0, 0.5, 0.0], 1.0), [0, 128, 255, 255]);
        assert_eq!(premultiply([1.0, 1.0, 1.0], 0.5), [128, 128, 128, 128]);
    }

    #[test]
    fn fills_clipped_rectangles() {
        let mut batch = Batch::default();
        batch.rect(2.0, 1.0, 10.0, 1.0, Rgb::new(255, 0, 0));
        let mut canvas = vec![0; 4 * 4 * 3];
        paint(
            &batch,
            &atlases(&atlas_with(&[])),
            &mut canvas,
            (4, 3),
            CLEAR,
            &[true; 3],
        );
        assert_eq!(pixel(&canvas, 4, 1, 1), CLEAR);
        assert_eq!(pixel(&canvas, 4, 2, 1), [0, 0, 255, 255]);
        assert_eq!(pixel(&canvas, 4, 3, 1), [0, 0, 255, 255]);
        assert_eq!(pixel(&canvas, 4, 2, 2), CLEAR);
    }

    #[test]
    fn translucent_fill_blends() {
        let mut batch = Batch::default();
        batch.fill(0.0, 0.0, 1.0, 1.0, Rgb::new(255, 255, 255), 0.5);
        let mut canvas = vec![0; 4];
        paint(
            &batch,
            &atlases(&atlas_with(&[])),
            &mut canvas,
            (1, 1),
            [0; 4],
            &[true],
        );
        assert_eq!(pixel(&canvas, 1, 0, 0), [128, 128, 128, 128]);
    }

    #[test]
    fn glyphs_use_atlas_coverage() {
        // A 2×1 glyph at atlas position (4, 2): full, then half coverage.
        let atlas = atlas_with(&[(4, 2, 255), (5, 2, 128)]);
        let size = ATLAS_SIZE as f32;
        let glyph = GlyphInfo {
            uv: [4.0 / size, 2.0 / size, 6.0 / size, 3.0 / size],
            width: 2,
            height: 1,
            left: 1,
            top: 0,
            color: false,
        };
        let mut batch = Batch::default();
        batch.glyph(0.0, 0.0, &glyph, Rgb::new(255, 255, 255));
        let mut canvas = vec![0; 4 * 3];
        paint(
            &batch,
            &atlases(&atlas),
            &mut canvas,
            (3, 1),
            [0, 0, 0, 255],
            &[true],
        );
        assert_eq!(pixel(&canvas, 3, 0, 0), [0, 0, 0, 255]);
        assert_eq!(pixel(&canvas, 3, 1, 0), [255, 255, 255, 255]);
        assert_eq!(pixel(&canvas, 3, 2, 0), [128, 128, 128, 255]);
    }

    #[test]
    fn repaints_only_marked_rows() {
        let mut batch = Batch::default();
        batch.rect(0.0, 0.0, 1.0, 3.0, Rgb::new(255, 0, 0));
        let mut canvas = vec![7; 4 * 3];
        paint(
            &batch,
            &atlases(&atlas_with(&[])),
            &mut canvas,
            (1, 3),
            CLEAR,
            &[false, true, false],
        );
        assert_eq!(pixel(&canvas, 1, 0, 0), [7; 4]);
        assert_eq!(pixel(&canvas, 1, 0, 1), [0, 0, 255, 255]);
        assert_eq!(pixel(&canvas, 1, 0, 2), [7; 4]);
    }

    #[test]
    fn bands_cover_padding_and_rows() {
        assert_eq!(
            bands(4, 10, 2, 30),
            [(0, 4), (4, 4), (4, 14), (14, 24), (24, 30)]
        );
        // Clipped to the window.
        assert_eq!(
            bands(4, 10, 3, 30),
            [(0, 4), (4, 4), (4, 14), (14, 24), (24, 30), (30, 30)]
        );
    }

    #[test]
    fn a_shifted_grid_has_a_band_for_the_line_above_and_ends_cut() {
        let mut out = Vec::new();
        super::bands(4, 10, 2, 40, 3, &mut out);
        assert_eq!(out, [(0, 4), (4, 7), (7, 17), (17, 24), (24, 40)]);
    }

    #[test]
    fn bands_that_show_the_same_elsewhere_have_the_same_fingerprint() {
        let bands = bands(0, 10, 3, 30);
        let color = Rgb::new(1, 2, 3);
        let mut before = Batch::default();
        before.rect(0.0, 12.0, 5.0, 6.0, color);
        let before = fingerprint(&before, &bands, CLEAR, 0);
        // The same, a row up, as when the text scrolls by a line.
        let mut after = Batch::default();
        after.rect(0.0, 2.0, 5.0, 6.0, color);
        let after = fingerprint(&after, &bands, CLEAR, 0);
        // The grid's bands are one lower in the buffer.
        assert_eq!(changed_by(&bands, &after, &before, Some(-1)), [(20, 30)]);
        // Where they are, they differ, and nothing is kept without a shift.
        assert_eq!(changed_by(&bands, &after, &before, Some(0)), [(0, 20)]);
        assert_eq!(changed_by(&bands, &after, &before, None), [(0, 30)]);
        // Bands of different heights show different pixels.
        let mut short = Batch::default();
        short.rect(0.0, 2.0, 5.0, 6.0, color);
        let mut other = Vec::new();
        super::bands(0, 10, 3, 30, 3, &mut other);
        let shifted = fingerprint(&short, &other, CLEAR, 0);
        assert_ne!(shifted[2], after[2]);
    }

    #[test]
    fn rows_are_moved_within_their_range() {
        let mut canvas: Vec<u8> = (0..6).collect();
        // One byte per pixel, but 4 bytes make a pixel: use 1-pixel rows.
        let mut rows: Vec<u8> = canvas.iter().flat_map(|&v| [v; 4]).collect();
        super::move_rows(&mut rows, 1, (1, 5), 2);
        let first: Vec<u8> = rows.iter().step_by(4).copied().collect();
        assert_eq!(first, [0, 1, 2, 1, 2, 5]);
        super::move_rows(&mut rows, 1, (1, 5), -1);
        let first: Vec<u8> = rows.iter().step_by(4).copied().collect();
        assert_eq!(first, [0, 2, 1, 2, 2, 5]);
        // Too far to keep anything.
        canvas.clear();
        super::move_rows(&mut rows, 1, (1, 5), 9);
        assert_eq!(rows.iter().step_by(4).copied().collect::<Vec<u8>>(), first);
    }

    /// Draws the lines `top`.. of a text of colored lines in a 20×50
    /// window with a 5 pixel padding and rows of 10, `shift` pixels down,
    /// and a bar that doesn't move, over the padding only or the whole window.
    fn lines(top: i64, shift: u32, tall_bar: bool) -> (Batch, Grid) {
        let mut batch = Batch::default();
        for line in top - 1..top + 5 {
            let y = 5.0 + shift as f32 + (line - top) as f32 * 10.0;
            let (y0, y1) = (y.max(5.0), (y + 8.0).min(45.0));
            if y0 < y1 {
                let shade = (line.rem_euclid(7) * 30) as u8;
                batch.rect(
                    (line.rem_euclid(3) * 4) as f32,
                    y0,
                    4.0,
                    y1 - y0,
                    Rgb::new(shade, 255 - shade, 9),
                );
            }
        }
        batch.rect(
            16.0,
            0.0,
            2.0,
            if tall_bar { 50.0 } else { 5.0 },
            Rgb::new(200, 200, 0),
        );
        let grid = Grid {
            origin: 5,
            cell: 10,
            rows: 4,
            height: 50,
            line: top,
            shift,
        };
        (batch, grid)
    }

    /// Draws a frame on `canvas`, as `Renderer::draw` does, and returns how
    /// many pixel rows were repainted.
    fn present(
        (batch, grid): &(Batch, Grid),
        canvas: &mut [u8],
        held: &mut Held,
        scratch: &mut Scratch,
    ) -> usize {
        super::bands(
            grid.origin,
            grid.cell,
            grid.rows,
            grid.height,
            grid.shift,
            &mut scratch.bands,
        );
        super::fingerprint(
            batch,
            &scratch.bands,
            CLEAR,
            0,
            &mut scratch.hashers,
            &mut scratch.fingerprints,
        );
        let coverage = atlas_with(&[]);
        super::repaint(
            batch,
            &atlases(&coverage),
            canvas,
            (20, 50),
            CLEAR,
            grid,
            held,
            scratch,
        );
        held.fingerprints.clone_from(&scratch.fingerprints);
        held.grid = *grid;
        scratch.rows.iter().filter(|&&row| row).count()
    }

    #[test]
    fn scrolled_text_is_moved_and_looks_as_if_painted_whole() {
        let steps = [
            (10, 0),
            (10, 3),
            (10, 9),
            (11, 2),
            (11, 0),
            (12, 0),
            (9, 5),
            (9, 5),
            (30, 5),
            (31, 1),
        ];
        for tall_bar in [false, true] {
            let mut canvas = vec![0; 20 * 50 * 4];
            let mut held = Held::default();
            let mut scratch = Scratch::default();
            let mut repainted = Vec::new();
            for (top, shift) in steps {
                let frame = lines(top, shift, tall_bar);
                repainted.push(present(&frame, &mut canvas, &mut held, &mut scratch));
                let mut whole = vec![0; canvas.len()];
                let mut fresh = (Held::default(), Scratch::default());
                present(&frame, &mut whole, &mut fresh.0, &mut fresh.1);
                assert!(canvas == whole, "{top} {shift} differs from a whole paint");
            }
            if !tall_bar {
                // The first frame is painted whole. Moving the text by
                // pixels or by lines repaints only what scrolled in, less
                // than a whole paint; nothing, if nothing changed. A jump
                // far away keeps nothing.
                assert_eq!(repainted[0], 50);
                assert!(
                    repainted[1..6].iter().all(|&rows| rows <= 20),
                    "{repainted:?}"
                );
                assert_eq!(repainted[7], 0);
                assert_eq!(repainted[8], 40);
            }
        }
    }

    #[test]
    fn only_changed_bands_are_reported() {
        let bands = bands(0, 10, 3, 30);
        let mut batch = Batch::default();
        batch.rect(0.0, 10.0, 5.0, 10.0, Rgb::new(1, 2, 3));
        let before = fingerprint(&batch, &bands, CLEAR, 0);
        // Unknown contents: everything.
        assert_eq!(changed(&bands, &before, &[]), [(0, 30)]);
        assert!(changed(&bands, &before, &before).is_empty());
        // A glyph overhanging from the second row into the third.
        batch.rect(0.0, 18.0, 1.0, 4.0, Rgb::new(9, 9, 9));
        let after = fingerprint(&batch, &bands, CLEAR, 0);
        assert_eq!(changed(&bands, &after, &before), [(10, 30)]);
        // A new background color changes every band.
        let other = fingerprint(&batch, &bands, [0; 4], 0);
        assert_eq!(changed(&bands, &other, &after), [(0, 30)]);
        // So does clearing the atlas: another glyph may be at the same place.
        let cleared = fingerprint(&batch, &bands, CLEAR, 1);
        assert_eq!(changed(&bands, &cleared, &after), [(0, 30)]);
    }

    #[test]
    fn a_quad_moved_and_cut_by_a_scroll_region_changes_the_bands_it_leaves_and_enters() {
        let bands = bands(0, 10, 3, 30);
        let color = Rgb::new(1, 2, 3);
        let mut batch = Batch::default();
        batch.rect(0.0, 0.0, 5.0, 10.0, color);
        let before = fingerprint(&batch, &bands, CLEAR, 0);
        // Moved down by 15 pixels and cut to a region that ends at 20.
        let mut moved = Batch::default();
        moved.rect(0.0, 15.0, 5.0, 5.0, color);
        let after = fingerprint(&moved, &bands, CLEAR, 0);
        assert_eq!(changed(&bands, &after, &before), [(0, 20)]);
        // Only the band it is in differs from the same quad drawn higher.
        let mut higher = Batch::default();
        higher.rect(0.0, 12.0, 5.0, 8.0, color);
        let other = fingerprint(&higher, &bands, CLEAR, 0);
        assert_eq!(changed(&bands, &after, &other), [(10, 20)]);
    }

    #[test]
    fn color_glyphs_blend_premultiplied() {
        let mut color = vec![0; (COLOR_ATLAS_SIZE * COLOR_ATLAS_SIZE * 4) as usize];
        // Half-transparent blue (premultiplied BGRA), then opaque red.
        color[..8].copy_from_slice(&[128, 0, 0, 128, 0, 0, 255, 255]);
        let size = COLOR_ATLAS_SIZE as f32;
        let glyph = GlyphInfo {
            uv: [0.0, 0.0, 2.0 / size, 1.0 / size],
            width: 2,
            height: 1,
            left: 0,
            top: 0,
            color: true,
        };
        let mut batch = Batch::default();
        batch.glyph(0.0, 0.0, &glyph, Rgb::new(0, 255, 0));
        let mut canvas = vec![0; 8];
        let atlases = Atlases {
            coverage: &[],
            color: &color,
            images: &[],
        };
        paint(
            &batch,
            &atlases,
            &mut canvas,
            (2, 1),
            [0, 0, 100, 255],
            &[true],
        );
        assert_eq!(pixel(&canvas, 2, 0, 0), [128, 0, 50, 255]);
        assert_eq!(pixel(&canvas, 2, 1, 0), [0, 0, 255, 255]);
    }

    #[test]
    fn images_are_scaled_and_blended() {
        // Opaque red and half-transparent white, 2×1, drawn 4 pixels wide.
        let image = Image {
            uid: 1,
            id: 0,
            number: 0,
            width: 2,
            height: 1,
            pixels: vec![255, 0, 0, 255, 255, 255, 255, 128],
        };
        let mut batch = Batch::default();
        batch.image([0.0, 0.0, 4.0, 1.0], [0.0, 0.0, 1.0, 1.0], 1);
        let images = [Some(&image)];
        let atlases = Atlases {
            coverage: &[],
            color: &[],
            images: &images,
        };
        let mut canvas = vec![0; 4 * 4];
        paint(
            &batch,
            &atlases,
            &mut canvas,
            (4, 1),
            [0, 0, 0, 255],
            &[true],
        );
        assert_eq!(pixel(&canvas, 4, 1, 0), [0, 0, 255, 255]);
        assert_eq!(pixel(&canvas, 4, 2, 0), [128, 128, 128, 255]);
    }

    #[test]
    fn glyphs_partly_off_canvas_are_clipped() {
        let atlas = atlas_with(&[(0, 0, 255), (1, 0, 255)]);
        let size = ATLAS_SIZE as f32;
        let glyph = GlyphInfo {
            uv: [0.0, 0.0, 2.0 / size, 1.0 / size],
            width: 2,
            height: 1,
            left: -1,
            top: 0,
            color: false,
        };
        let mut batch = Batch::default();
        batch.glyph(0.0, 0.0, &glyph, Rgb::new(255, 255, 255));
        let mut canvas = vec![0; 4];
        paint(
            &batch,
            &atlases(&atlas),
            &mut canvas,
            (1, 1),
            [0, 0, 0, 255],
            &[true],
        );
        assert_eq!(pixel(&canvas, 1, 0, 0), [255, 255, 255, 255]);
    }
}
