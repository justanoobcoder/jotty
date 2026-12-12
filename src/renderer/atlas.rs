//! The glyph atlas: glyph bitmaps packed into two images, a single-channel
//! one for coverage (text) and an RGBA one for color emoji, rasterized on
//! demand while a frame is built. Where the pixels live (a GL texture or
//! plain memory) is up to the renderer.

use std::hash::BuildHasher;
use std::rc::Rc;

use foldhash::HashMap;
use foldhash::fast::FixedState;

use super::{GlyphCache, GlyphInfo};
use crate::font::{self, Fonts, Glyph, Style};
use crate::shape::{Shaped, ShapedGlyph};
use crate::terminal::Underline;

/// Packs rectangles left to right into rows ("shelves") as tall as their
/// tallest member. Good enough for glyphs, which are of similar height.
#[derive(Debug)]
pub struct Packer {
    /// The side of the square area.
    size: u32,
    x: u32,
    y: u32,
    shelf_height: u32,
}

/// Gap between glyphs, so that a glyph never touches its neighbor's pixels
/// (both atlases are sampled 1:1 without filtering).
const PADDING: u32 = 1;

impl Packer {
    #[must_use]
    pub fn new(size: u32) -> Self {
        Packer {
            size,
            x: 0,
            y: 0,
            shelf_height: 0,
        }
    }

    #[must_use]
    pub fn size(&self) -> u32 {
        self.size
    }

    /// Reserves a `w`×`h` area and returns its top-left corner, or `None`
    /// when the atlas is full.
    pub fn alloc(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        if w > self.size || h > self.size {
            return None;
        }
        if self.x + w > self.size {
            self.y += self.shelf_height + PADDING;
            self.x = 0;
            self.shelf_height = 0;
        }
        if self.y + h > self.size {
            return None;
        }
        let pos = (self.x, self.y);
        self.x += w + PADDING;
        self.shelf_height = self.shelf_height.max(h);
        Some(pos)
    }

    /// Frees the whole area, for repacking from scratch.
    pub fn clear(&mut self) {
        *self = Packer::new(self.size);
    }
}

/// The glyph atlas both renderers start with; it doubles when a screen
/// needs more.
pub const ATLAS_SIZE: u32 = 1024;
/// The color emoji atlas to start with: room for a hundred emoji or so.
pub const COLOR_ATLAS_SIZE: u32 = 512;

/// What a cached atlas entry shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum GlyphKey {
    /// A character in a style, for a one- or two-cell slot.
    Char(char, Style, bool),
    /// A grapheme cluster, by a hash of its text, in a style and slot.
    Cluster(u64, Style, bool),
    /// An underline spanning a number of cells.
    Underline(Underline, u32),
    /// A glyph that shaping chose, by face and glyph id.
    Shaped(usize, u16),
}

/// Placement of glyphs in the atlas images, and which glyphs they hold.
/// There are two images: coverage for text, and RGBA for color emoji.
#[derive(Debug)]
pub struct Atlas {
    packer: Packer,
    color_packer: Packer,
    /// The largest side the coverage image may grow to.
    max_size: u32,
    /// The largest side the color image may grow to.
    color_max_size: u32,
    glyphs: HashMap<GlyphKey, Option<GlyphInfo>>,
    /// The atlas filled up and was cleared since the last `take_overflowed`.
    overflowed: bool,
    /// This frame is the redraw after an overflow. If it fills the atlas too,
    /// the screen needs more than it holds, and clearing again would only
    /// repeat forever: the glyphs that don't fit go undrawn instead.
    retrying: bool,
    /// Glyphs that didn't fit when the screen needed more than the largest
    /// image holds. They are never allowed to clear the atlas again, so that
    /// the same screen is built the same way every frame; they are drawn
    /// once the room they need is free (after a clear, for one), and a
    /// glyph not seen yet still gets a fresh start. Each keeps its size, so
    /// that it is rasterized again only once that room is found.
    dropped: HashMap<GlyphKey, Dropped>,
    /// Changes whenever bitmaps at known positions may have changed.
    generation: u64,
}

impl Atlas {
    /// Square atlas images of `size` (coverage) and `color_size` (RGBA)
    /// pixels to start with; one that fills up doubles, up to `max_size`
    /// and `color_max_size`.
    #[must_use]
    pub fn new(size: u32, max_size: u32, color_size: u32, color_max_size: u32) -> Self {
        Atlas {
            packer: Packer::new(size),
            color_packer: Packer::new(color_size),
            max_size: max_size.max(size),
            color_max_size: color_max_size.max(color_size),
            glyphs: HashMap::default(),
            overflowed: false,
            retrying: false,
            dropped: HashMap::default(),
            generation: 0,
        }
    }

    fn packer(&mut self, color: bool) -> &mut Packer {
        if color {
            &mut self.color_packer
        } else {
            &mut self.packer
        }
    }

    /// The side of the coverage image, or of the color one.
    #[cfg(test)]
    fn size(&self, color: bool) -> u32 {
        if color {
            self.color_packer.size()
        } else {
            self.packer.size()
        }
    }

    /// Forgets all glyphs, after a font size change.
    pub fn clear(&mut self) {
        self.packer.clear();
        self.color_packer.clear();
        self.glyphs.clear();
        self.dropped.clear();
        self.generation += 1;
    }

    /// Changes when the atlas is cleared, so that drawings that look the
    /// same by glyph position can be told apart.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether the atlas overflowed since the last call. Glyphs placed
    /// before that are stale, so the frame must be drawn again, once.
    pub fn take_overflowed(&mut self) -> bool {
        self.retrying = std::mem::take(&mut self.overflowed);
        self.retrying
    }

    /// Finds room for a glyph. When the image is full it grows, or at its
    /// largest is cleared, unless that just happened; either way the glyphs
    /// placed earlier this frame are stale, so the caller redraws once more.
    fn allocate(&mut self, w: u32, h: u32, color: bool) -> Option<(u32, u32)> {
        if let Some(pos) = self.packer(color).alloc(w, h) {
            return Some(pos);
        }
        let size = self.packer(color).size();
        let max_size = if color {
            self.color_max_size
        } else {
            self.max_size
        };
        if size < max_size {
            // Bigger, and from scratch: the positions so far are in the
            // old image. A screen that fits now never clears it again.
            let grown = size.saturating_mul(2).min(max_size);
            log::info!("growing the glyph atlas to {grown}×{grown}");
            *self.packer(color) = Packer::new(grown);
        } else if self.retrying {
            log::debug!("the glyph atlas can't hold this screen; dropping a glyph");
            return None;
        }
        self.clear();
        self.overflowed = true;
        self.packer(color).alloc(w, h)
    }

    /// A [`GlyphCache`] that rasterizes missing glyphs with `fonts` and
    /// hands each new bitmap to `store` with its position in its atlas
    /// image (the color one when `glyph.color`) and that image's side,
    /// which grows as needed.
    pub fn cache<'cache, S: FnMut(u32, u32, u32, &Glyph)>(
        &'cache mut self,
        fonts: &'cache mut Fonts,
        store: S,
    ) -> Cache<'cache, S> {
        Cache {
            atlas: self,
            fonts,
            store,
        }
    }
}

/// A [`GlyphCache`] over an atlas and the fonts, which calls `store` to
/// upload each newly placed glyph.
pub struct Cache<'cache, S> {
    atlas: &'cache mut Atlas,
    fonts: &'cache mut Fonts,
    store: S,
}

impl<S: FnMut(u32, u32, u32, &Glyph)> Cache<'_, S> {
    /// Returns the cached entry for `key`, or creates it with `make`.
    fn cached(
        &mut self,
        key: GlyphKey,
        make: impl FnOnce(&mut Fonts) -> Option<Glyph>,
    ) -> Option<GlyphInfo> {
        if let Some(info) = self.atlas.glyphs.get(&key) {
            return *info;
        }
        // A dropped glyph only gets the room that is left: it never makes
        // the atlas overflow again, but it comes back once it fits. Its room
        // is looked for before it is rasterized again.
        let was_dropped = self.atlas.dropped.get(&key).copied();
        let room = match was_dropped {
            Some(Dropped {
                width,
                height,
                color,
            }) => Some(self.atlas.packer(color).alloc(width, height)?),
            None => None,
        };
        let Some(glyph) = make(self.fonts) else {
            self.atlas.dropped.remove(&key);
            self.atlas.glyphs.insert(key, None);
            return None;
        };
        let size = Dropped {
            width: glyph.width,
            height: glyph.height,
            color: glyph.color,
        };
        let pos = match room {
            // The same key rasterizes to the same size until a clear; if it
            // didn't, the room found doesn't fit it.
            Some(pos) => (was_dropped == Some(size)).then_some(pos),
            None => self.atlas.allocate(glyph.width, glyph.height, glyph.color),
        };
        let Some(pos) = pos else {
            self.atlas.dropped.insert(key, size);
            return None;
        };
        self.atlas.dropped.remove(&key);
        let info = self.place(pos, &glyph);
        self.atlas.glyphs.insert(key, Some(info));
        Some(info)
    }

    /// Uploads `glyph` at `(x, y)`, room that was allocated for its size.
    fn place(&mut self, (x, y): (u32, u32), glyph: &Glyph) -> GlyphInfo {
        let side = self.atlas.packer(glyph.color).size();
        (self.store)(x, y, side, glyph);
        let size = side as f32;
        GlyphInfo {
            uv: [
                x as f32 / size,
                y as f32 / size,
                (x + glyph.width) as f32 / size,
                (y + glyph.height) as f32 / size,
            ],
            width: glyph.width,
            height: glyph.height,
            left: glyph.left,
            top: glyph.top,
            color: glyph.color,
        }
    }
}

/// The size of a glyph left out of the atlas, which a place for it needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dropped {
    width: u32,
    height: u32,
    color: bool,
}

impl<S: FnMut(u32, u32, u32, &Glyph)> GlyphCache for Cache<'_, S> {
    fn glyph(&mut self, c: char, style: Style, wide: bool) -> Option<GlyphInfo> {
        self.cached(GlyphKey::Char(c, style, wide), |fonts| {
            fonts.rasterize(c, style, wide)
        })
    }

    fn cluster(&mut self, text: &str, style: Style, wide: bool) -> Option<GlyphInfo> {
        let hash = FixedState::default().hash_one(text);
        self.cached(GlyphKey::Cluster(hash, style, wide), |fonts| {
            fonts.rasterize_cluster(text, style, wide)
        })
    }

    fn underline(&mut self, style: Underline, cells: u32) -> Option<GlyphInfo> {
        self.cached(GlyphKey::Underline(style, cells), |fonts| {
            font::underline_glyph(style, fonts.metrics, cells)
        })
    }

    fn shape(&mut self, text: &str, starts: &[usize], style: Style) -> Option<Rc<Shaped>> {
        self.fonts.shape(text, starts, style)
    }

    fn shaped(&mut self, glyph: &ShapedGlyph) -> Option<GlyphInfo> {
        self.cached(GlyphKey::Shaped(glyph.face, glyph.id), |fonts| {
            fonts.rasterize_shaped(glyph.face, glyph.id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlaps(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> bool {
        a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3
    }

    #[test]
    fn a_full_atlas_grows_then_starts_over() {
        let mut atlas = Atlas::new(10, 20, 10, 20);
        assert!(atlas.allocate(10, 10, /* color= */ false).is_some());
        let generation = atlas.generation();
        // Full: the image doubles and is repacked, which needs a redraw.
        assert_eq!(atlas.allocate(10, 10, /* color= */ false), Some((0, 0)));
        assert_eq!(atlas.size(false), 20);
        assert_eq!(atlas.size(true), 10);
        assert_ne!(atlas.generation(), generation);
        assert!(atlas.take_overflowed());
        // At its largest, a glyph that doesn't fit in the redraw is dropped.
        assert_eq!(atlas.allocate(10, 10, /* color= */ false), None);
        assert!(!atlas.take_overflowed());
        // The next frame can start over.
        assert!(atlas.allocate(10, 10, /* color= */ false).is_some());
        assert!(atlas.take_overflowed());
    }

    /// Needs fonts installed; skipped (passes) where none are available.
    #[test]
    fn a_screen_too_big_for_the_atlas_is_built_the_same_every_frame() {
        let fonts = {
            let _lock = font::lock_fontconfig();
            Fonts::try_new("monospace", &[], 16.0, /* ligatures= */ false)
        };
        let Ok(mut fonts) = fonts else {
            eprintln!("no system fonts, skipping");
            return;
        };
        // Room for a few glyphs only.
        let mut atlas = Atlas::new(32, 32, 32, 32);
        let chars: Vec<char> = ('!'..='~').collect();
        let frame = |atlas: &mut Atlas, fonts: &mut Fonts| {
            let mut builds = 0;
            loop {
                builds += 1;
                let mut cache = atlas.cache(fonts, |_, _, _, _| {});
                for &c in &chars {
                    cache.glyph(c, Style::Regular, /* wide= */ false);
                }
                if !atlas.take_overflowed() || builds == 16 {
                    return builds;
                }
            }
        };
        assert!(frame(&mut atlas, &mut fonts) > 1);
        let generation = atlas.generation();
        for _ in 0..3 {
            assert_eq!(frame(&mut atlas, &mut fonts), 1);
            assert_eq!(atlas.generation(), generation);
        }
    }

    /// Needs fonts installed; skipped (passes) where none are available.
    #[test]
    fn a_dropped_glyph_comes_back_once_it_fits() {
        let fonts = {
            let _lock = font::lock_fontconfig();
            Fonts::try_new("monospace", &[], 16.0, /* ligatures= */ false)
        };
        let Ok(mut fonts) = fonts else {
            eprintln!("no system fonts, skipping");
            return;
        };
        let mut atlas = Atlas::new(32, 32, 32, 32);
        let chars: Vec<char> = ('!'..='~').collect();
        let drawn = |atlas: &mut Atlas, fonts: &mut Fonts| {
            let mut cache = atlas.cache(fonts, |_, _, _, _| {});
            let n = chars
                .iter()
                .filter(|&&c| cache.glyph(c, Style::Regular, false).is_some())
                .count();
            (n, atlas.take_overflowed())
        };
        while drawn(&mut atlas, &mut fonts).1 {}
        let (full, _) = drawn(&mut atlas, &mut fonts);
        assert!(full < chars.len() && !atlas.dropped.is_empty());
        // Room frees up without a clear: the dropped glyphs return.
        atlas.packer.clear();
        let (n, overflowed) = drawn(&mut atlas, &mut fonts);
        assert!(!overflowed);
        assert!(n > full);
    }

    /// Needs fonts installed; skipped (passes) where none are available.
    #[test]
    fn a_dropped_glyph_is_rasterized_again_only_once_it_fits() {
        let fonts = {
            let _lock = font::lock_fontconfig();
            Fonts::try_new("monospace", &[], 16.0, /* ligatures= */ false)
        };
        let Ok(mut fonts) = fonts else {
            eprintln!("no system fonts, skipping");
            return;
        };
        // Room for one 20x20 glyph, and no room to grow.
        let mut atlas = Atlas::new(32, 32, 32, 32);
        let made = std::cell::Cell::new(0);
        let frame = |atlas: &mut Atlas, fonts: &mut Fonts| {
            let mut cache = atlas.cache(fonts, |_, _, _, _| {});
            let drawn = (1..=2)
                .filter(|&cells| {
                    let key = GlyphKey::Underline(Underline::Single, cells);
                    let glyph = cache.cached(key, |_| {
                        made.set(made.get() + 1);
                        Some(Glyph {
                            width: 20,
                            height: 20,
                            left: 0,
                            top: 0,
                            data: vec![0; 400],
                            color: false,
                        })
                    });
                    glyph.is_some()
                })
                .count();
            atlas.take_overflowed();
            drawn
        };
        // Let the overflow and its retry settle.
        for _ in 0..4 {
            frame(&mut atlas, &mut fonts);
        }
        assert_eq!(atlas.dropped.len(), 1);
        let before = made.get();
        // The same screen: the dropped glyph still has no room, and isn't
        // rasterized for nothing.
        for _ in 0..3 {
            assert_eq!(frame(&mut atlas, &mut fonts), 1);
        }
        assert_eq!(made.get(), before);
    }

    #[test]
    fn each_image_grows_up_to_its_own_largest_size() {
        let mut atlas = Atlas::new(10, 40, 10, 20);
        // A glyph each frame: the images fill and grow until they can't.
        for color in [false, true] {
            for _ in 0..4 {
                atlas.allocate(10, 10, color);
                atlas.take_overflowed();
                atlas.take_overflowed();
            }
        }
        assert_eq!(atlas.size(false), 40);
        assert_eq!(atlas.size(true), 20);
    }

    #[test]
    fn packs_without_overlap() {
        let mut packer = Packer::new(64);
        let mut placed = Vec::new();
        for i in 0..40 {
            let (w, h) = (5 + i % 7, 8 + i % 5);
            let Some((x, y)) = packer.alloc(w, h) else {
                break;
            };
            assert!(x + w <= 64 && y + h <= 64);
            let rect = (x, y, w, h);
            assert!(placed.iter().all(|&r| !overlaps(r, rect)));
            placed.push(rect);
        }
        assert!(placed.len() > 20);
    }

    #[test]
    fn starts_new_shelf_when_row_is_full() {
        let mut packer = Packer::new(10);
        assert_eq!(packer.alloc(6, 5), Some((0, 0)));
        assert_eq!(packer.alloc(6, 3), Some((0, 6)));
        assert_eq!(packer.alloc(3, 2), Some((7, 6)));
    }

    #[test]
    fn reports_full_and_clears() {
        let mut packer = Packer::new(10);
        assert_eq!(packer.alloc(11, 1), None);
        assert!(packer.alloc(10, 10).is_some());
        assert_eq!(packer.alloc(1, 1), None);
        packer.clear();
        assert_eq!(packer.alloc(1, 1), Some((0, 0)));
    }
}
