//! Font discovery (fontconfig) and glyph rasterization (ab_glyph).

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Mutex;
use std::{fmt, io};

use ab_glyph::{Font, FontRef, GlyphId, OutlinedGlyph, PxScale};
use fontconfig_sys as fc;
use fontconfig_sys::constants::{
    FC_CHARSET, FC_COLOR, FC_EMBOLDEN, FC_FAMILY, FC_FILE, FC_INDEX, FC_MATRIX, FC_SLANT,
    FC_SLANT_ITALIC, FC_SLANT_ROMAN, FC_WEIGHT, FC_WEIGHT_BOLD, FC_WEIGHT_REGULAR,
};

use crate::emoji::{self, EmojiFont};
use crate::shape::{self, Shaped, ShapingFace};
use crate::terminal::Underline;

/// The four faces of a font family. The discriminants index
/// `Fonts::styles`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Style {
    #[default]
    Regular,
    Bold,
    Italic,
    BoldItalic,
}

impl Style {
    #[must_use]
    pub fn new(bold: bool, italic: bool) -> Style {
        match (bold, italic) {
            (false, false) => Style::Regular,
            (true, false) => Style::Bold,
            (false, true) => Style::Italic,
            (true, true) => Style::BoldItalic,
        }
    }

    fn fc_weight_slant(self) -> (i32, i32) {
        let weight = match self {
            Style::Bold | Style::BoldItalic => FC_WEIGHT_BOLD,
            _ => FC_WEIGHT_REGULAR,
        };
        let slant = match self {
            Style::Italic | Style::BoldItalic => FC_SLANT_ITALIC,
            _ => FC_SLANT_ROMAN,
        };
        (weight, slant)
    }
}

/// Cell geometry in pixels, derived from the primary font.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellMetrics {
    pub width: u32,
    pub height: u32,
    /// Distance from the cell top to the baseline.
    pub baseline: u32,
    /// Distance from the cell top to the underline.
    pub underline: u32,
    /// Thickness of underlines, strikethrough and beam cursors.
    pub stroke: u32,
}

impl CellMetrics {
    fn new(advance: f32, ascent: f32, descent: f32, line_gap: f32) -> CellMetrics {
        let width = advance.round().max(1.0) as u32;
        let height = (ascent - descent + line_gap).ceil().max(1.0) as u32;
        // Split the line gap evenly above and below the glyphs.
        let baseline = ((line_gap / 2.0) + ascent)
            .round()
            .clamp(0.0, height as f32 - 1.0) as u32;
        let stroke = (height as f32 / 16.0).round().max(1.0) as u32;
        let underline = (baseline + stroke).min(height - stroke);
        CellMetrics {
            width,
            height,
            baseline,
            underline,
            stroke,
        }
    }
}

/// A rasterized glyph: an 8-bit coverage bitmap, or premultiplied RGBA
/// pixels for a color emoji, and its placement.
#[derive(Debug, Clone)]
pub struct Glyph {
    pub width: u32,
    pub height: u32,
    /// Offset of the bitmap's left edge from the cell's left edge.
    pub left: i32,
    /// Offset of the bitmap's top edge from the cell's top edge.
    pub top: i32,
    pub data: Vec<u8>,
    /// `data` is RGBA (4 bytes per pixel) rather than coverage.
    pub color: bool,
}

/// Why the configured font could not be used.
#[derive(Debug)]
#[must_use]
pub enum FontError {
    /// Fontconfig itself failed.
    Config(&'static str),
    NotFound(String),
    Load(PathBuf, &'static str),
}

impl fmt::Display for FontError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FontError::Config(e) => f.write_str(e),
            FontError::NotFound(family) => write!(f, "no font found for {family:?}"),
            FontError::Load(path, e) => write!(f, "{}: {e}", path.display()),
        }
    }
}

impl std::error::Error for FontError {}

/// A font file location as reported by fontconfig, and the styles to
/// fake because the family lacks them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FontFile {
    path: PathBuf,
    index: u32,
    synthetic: Synthetic,
}

/// Bold and italic made up from a face without them, as fontconfig asks
/// for (`embolden`, and a slanting `matrix`) when it matched a face of
/// another style: thicker strokes, and the slant of [`OBLIQUE_SHEAR`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
struct Synthetic {
    bold: bool,
    italic: bool,
}

/// Where a face comes from, for shaping it.
struct FaceSource {
    data: &'static [u8],
    /// The face's index in its file.
    index: u32,
    /// Its variable font axes, as set on the face.
    variations: Vec<([u8; 4], f32)>,
}

/// Most words kept shaped; past this, the cache of them starts over.
const SHAPED_WORDS: usize = 8192;

/// How far a made-up italic leans: a pixel right per this many pixels up,
/// as fontconfig's matrix (about 11°).
const OBLIQUE_SHEAR: f32 = 0.2;

/// A reference to a fontconfig configuration.
struct Fontconfig(*mut fc::FcConfig);

impl Fontconfig {
    /// The process's current configuration, which fontconfig loads anyway
    /// (`FcDefaultSubstitute` uses it): windows share it rather than each
    /// loading its own, which costs a scan of the font caches and about a
    /// MiB. If fonts or configuration files changed since it was loaded, a
    /// new one replaces it first, so that newly installed fonts are found;
    /// if the new one can't be loaded (a configuration file being edited),
    /// the old one is kept.
    ///
    /// Not to be called from several threads at once: `FcConfigUptoDate`
    /// writes the shared config unsynchronized.
    fn current() -> Result<Fontconfig, &'static str> {
        // SAFETY: FcConfigReference(NULL) returns the current config, loaded
        // on first use, with a reference we own, or null; FcConfigUptoDate
        // takes and releases a reference of its own. Replacing the current
        // config (FcInitReinitialize) only drops the global's reference to
        // the old one, so the reference held here, like those of other
        // windows, stays valid until released by `Drop`.
        unsafe {
            let config = fc::FcConfigReference(std::ptr::null_mut());
            if config.is_null() {
                return Err("fontconfig cannot load its configuration");
            }
            let config = Fontconfig(config);
            if fc::FcConfigUptoDate(config.0) != 0 {
                return Ok(config);
            }
            if fc::FcInitReinitialize() == 0 {
                log::warn!("fontconfig cannot reload its configuration; keeping the old one");
                return Ok(config);
            }
            let new = fc::FcConfigReference(std::ptr::null_mut());
            if new.is_null() {
                return Ok(config);
            }
            Ok(Fontconfig(new))
        }
    }

    /// Finds the best font file for `family` in `style`, optionally
    /// requiring it to cover `c`.
    fn find(&self, family: &str, style: Style, c: Option<char>) -> Option<FontFile> {
        let family = CString::new(family).ok()?;
        let (weight, slant) = style.fc_weight_slant();
        // SAFETY: standard fontconfig pattern lifecycle; every object created
        // here is destroyed before returning, and strings read from the match
        // are copied before it is destroyed.
        unsafe {
            let pattern = fc::FcPatternCreate();
            if pattern.is_null() {
                return None;
            }
            fc::FcPatternAddString(pattern, FC_FAMILY.as_ptr(), family.as_ptr().cast());
            fc::FcPatternAddInteger(pattern, FC_WEIGHT.as_ptr(), weight);
            fc::FcPatternAddInteger(pattern, FC_SLANT.as_ptr(), slant);
            if let Some(c) = c {
                // Null only when out of memory; then any font has to do.
                let charset = fc::FcCharSetCreate();
                if !charset.is_null() {
                    fc::FcCharSetAddChar(charset, c as u32);
                    fc::FcPatternAddCharSet(pattern, FC_CHARSET.as_ptr(), charset);
                    fc::FcCharSetDestroy(charset);
                }
                // Color (bitmap) fonts cannot be rendered by ab_glyph.
                fc::FcPatternAddBool(pattern, FC_COLOR.as_ptr(), 0);
            }
            fc::FcConfigSubstitute(self.0, pattern, fc::FcMatchPattern);
            fc::FcDefaultSubstitute(pattern);

            let mut result = fc::FcResultNoMatch;
            let matched = fc::FcFontMatch(self.0, pattern, &mut result);
            fc::FcPatternDestroy(pattern);
            if matched.is_null() {
                return None;
            }
            let mut file: *mut fc::FcChar8 = std::ptr::null_mut();
            let mut index = 0;
            let found = fc::FcPatternGetString(matched, FC_FILE.as_ptr(), 0, &mut file)
                == fc::FcResultMatch;
            fc::FcPatternGetInteger(matched, FC_INDEX.as_ptr(), 0, &mut index);
            let mut embolden: fc::FcBool = 0;
            let bold = fc::FcPatternGetBool(matched, FC_EMBOLDEN.as_ptr(), 0, &mut embolden)
                == fc::FcResultMatch
                && embolden != 0;
            // The matrix belongs to the pattern; it is read before that is
            // destroyed.
            let mut matrix: *mut fc::FcMatrix = std::ptr::null_mut();
            let italic = fc::FcPatternGetMatrix(matched, FC_MATRIX.as_ptr(), 0, &mut matrix)
                == fc::FcResultMatch
                && !matrix.is_null()
                && (*matrix).xy > 0.0;
            let font = found.then(|| FontFile {
                path: PathBuf::from(CStr::from_ptr(file.cast()).to_string_lossy().into_owned()),
                index: index.max(0) as u32,
                synthetic: Synthetic { bold, italic },
            });
            fc::FcPatternDestroy(matched);
            font
        }
    }
}

impl Fontconfig {
    /// The preferred color emoji font, if one is installed.
    fn find_color_emoji(&self) -> Option<FontFile> {
        // SAFETY: as in `find`.
        unsafe {
            let pattern = fc::FcPatternCreate();
            if pattern.is_null() {
                return None;
            }
            fc::FcPatternAddString(pattern, FC_FAMILY.as_ptr(), c"emoji".as_ptr().cast());
            fc::FcPatternAddBool(pattern, FC_COLOR.as_ptr(), 1);
            fc::FcConfigSubstitute(self.0, pattern, fc::FcMatchPattern);
            fc::FcDefaultSubstitute(pattern);
            let mut result = fc::FcResultNoMatch;
            let matched = fc::FcFontMatch(self.0, pattern, &mut result);
            fc::FcPatternDestroy(pattern);
            if matched.is_null() {
                return None;
            }
            // The match is the closest font, which may not be a color one.
            let mut color = 0;
            let mut file: *mut fc::FcChar8 = std::ptr::null_mut();
            let mut index = 0;
            let found = fc::FcPatternGetBool(matched, FC_COLOR.as_ptr(), 0, &mut color)
                == fc::FcResultMatch
                && color != 0
                && fc::FcPatternGetString(matched, FC_FILE.as_ptr(), 0, &mut file)
                    == fc::FcResultMatch;
            fc::FcPatternGetInteger(matched, FC_INDEX.as_ptr(), 0, &mut index);
            let font = found.then(|| FontFile {
                path: PathBuf::from(CStr::from_ptr(file.cast()).to_string_lossy().into_owned()),
                index: index.max(0) as u32,
                synthetic: Synthetic::default(),
            });
            fc::FcPatternDestroy(matched);
            font
        }
    }
}

/// Finds and loads the system's color emoji font.
#[cfg(test)]
#[must_use]
pub fn load_emoji_font() -> Option<EmojiFont> {
    load_emoji_font_with(&Fontconfig::current().ok()?)
}

/// Finds and loads the system's color emoji font with an already loaded
/// configuration: loading another one costs a full font scan.
fn load_emoji_font_with(fontconfig: &Fontconfig) -> Option<EmojiFont> {
    let file = fontconfig.find_color_emoji()?;
    let data = map_file(&file.path)
        .map_err(|e| log::info!("{}: {e}, emoji stay monochrome", file.path.display()))
        .ok()?;
    match EmojiFont::try_new(data, file.index & 0xffff) {
        Ok(font) => {
            log::info!("loading emoji font {}", file.path.display());
            Some(font)
        }
        Err(e) => {
            log::info!("{}: {e}, emoji stay monochrome", file.path.display());
            None
        }
    }
}

impl Drop for Fontconfig {
    fn drop(&mut self) {
        // SAFETY: we own a reference to the config; destroying releases it.
        unsafe { fc::FcConfigDestroy(self.0) }
    }
}

/// The configured font in its four styles, the fallback fonts loaded so
/// far and the emoji font, at one size.
pub struct Fonts {
    fontconfig: Fontconfig,
    faces: Vec<FontRef<'static>>,
    /// The styles each face fakes, by face index.
    synthetic: Vec<Synthetic>,
    /// Where each face comes from, by face index.
    sources: Vec<FaceSource>,
    /// Each face's shaping tables, by face index, read on first use
    /// (`None` inside: the font can't be shaped).
    shaping: Vec<Option<Option<ShapingFace>>>,
    /// Words shaped so far, by a hash of their text, cells and style
    /// (`None`: shaping changes none of their glyphs).
    shaped: foldhash::HashMap<u64, Option<Rc<Shaped>>>,
    /// Shape with the features that make ligatures.
    ligatures: bool,
    /// Font files mapped so far, shared by the faces and styles in them.
    files: HashMap<PathBuf, &'static [u8]>,
    /// Loaded faces by file and style (variable fonts differ per style).
    loaded: HashMap<(FontFile, Style), usize>,
    /// Face index for each style.
    styles: [usize; 4],
    /// Families searched, in order, for characters the primary faces lack:
    /// the configured fallbacks, then the primary family, so fontconfig
    /// picks fonts like it (DejaVu Sans Mono rather than DejaVu Sans for
    /// a monospace font), then any font.
    fallback_families: Vec<String>,
    /// The first of `fallback_families` (the last one: any font) that each
    /// fallback face was found through, by face and style.
    ranks: HashMap<(usize, Style), usize>,
    /// Face covering a character none of the primary faces have.
    fallback: HashMap<(char, Style), Option<usize>>,
    /// The color emoji font, loaded on first use (`None` inside: there is
    /// none).
    emoji: Option<Option<EmojiFont>>,
    px: f32,
    pub metrics: CellMetrics,
}

impl Fonts {
    /// Loads `family` in all four styles at `px` pixels per em, to draw
    /// with ligatures or without.
    pub fn try_new(
        family: &str,
        fallback: &[String],
        px: f32,
        ligatures: bool,
    ) -> Result<Fonts, FontError> {
        let fontconfig = Fontconfig::current().map_err(FontError::Config)?;
        let mut fonts = Fonts {
            fontconfig,
            faces: Vec::new(),
            synthetic: Vec::new(),
            sources: Vec::new(),
            shaping: Vec::new(),
            shaped: foldhash::HashMap::default(),
            ligatures,
            files: HashMap::new(),
            loaded: HashMap::new(),
            styles: [0; 4],
            fallback_families: fallback.iter().cloned().chain([family.into()]).collect(),
            ranks: HashMap::new(),
            fallback: HashMap::new(),
            emoji: None,
            px,
            metrics: CellMetrics::new(1.0, 1.0, 0.0, 0.0),
        };
        let regular = fonts.find_and_load(family, Style::Regular, None)?;
        fonts.styles = [regular; 4];
        for (slot, style) in [Style::Bold, Style::Italic, Style::BoldItalic]
            .into_iter()
            .enumerate()
        {
            match fonts.find_and_load(family, style, None) {
                Ok(face) => fonts.styles[slot + 1] = face,
                Err(e) => log::warn!("{e}; using the regular face for {style:?}"),
            }
        }
        fonts.set_size(px);
        Ok(fonts)
    }

    fn find_and_load(
        &mut self,
        family: &str,
        style: Style,
        c: Option<char>,
    ) -> Result<usize, FontError> {
        let file = self
            .fontconfig
            .find(family, style, c)
            .ok_or_else(|| FontError::NotFound(family.into()))?;
        self.load(file, style)
    }

    fn load(&mut self, file: FontFile, style: Style) -> Result<usize, FontError> {
        use ab_glyph::VariableFont;
        if let Some(&face) = self.loaded.get(&(file.clone(), style)) {
            return Ok(face);
        }
        log::info!(
            "loading font {} (index {})",
            file.path.display(),
            file.index
        );
        let data = match self.files.get(&file.path) {
            Some(&data) => data,
            None => {
                let data = map_file(&file.path)
                    .map_err(|_| FontError::Load(file.path.clone(), "cannot read file"))?;
                self.files.insert(file.path.clone(), data);
                data
            }
        };
        // fontconfig puts the named instance of a variable font it picked
        // (counted from 1; 0 for none) in the high 16 bits.
        let face_index = file.index & 0xffff;
        let mut face = FontRef::try_from_slice_and_index(data, face_index)
            .map_err(|_| FontError::Load(file.path.clone(), "invalid font"))?;
        let axes: Vec<Axis> = face
            .variations()
            .iter()
            .map(|axis| Axis {
                tag: axis.tag,
                min: axis.min_value,
                max: axis.max_value,
            })
            .collect();
        let mut variations = Vec::new();
        if !axes.is_empty() {
            let instance = match (file.index >> 16).checked_sub(1) {
                Some(instance) => named_instance(data, face_index, instance).unwrap_or_else(|| {
                    log::debug!(
                        "no named instance {instance} in {}; using the default one",
                        file.path.display()
                    );
                    Vec::new()
                }),
                None => Vec::new(),
            };
            variations = variation_settings(&axes, &instance, style);
            for (tag, value) in &variations {
                face.set_variation(tag, *value);
            }
        }
        // What the font's own axes do needn't be faked as well.
        let has_axis = |tag: &[u8; 4]| axes.iter().any(|a| &a.tag == tag);
        let reaches_bold = axes.iter().any(|a| &a.tag == b"wght" && a.max >= 600.0);
        let synthetic = Synthetic {
            bold: file.synthetic.bold && !reaches_bold,
            italic: file.synthetic.italic && !has_axis(b"ital") && !has_axis(b"slnt"),
        };
        self.faces.push(face);
        self.synthetic.push(synthetic);
        self.sources.push(FaceSource {
            data,
            index: face_index,
            variations,
        });
        self.shaping.push(None);
        let index = self.faces.len() - 1;
        self.loaded.insert((file, style), index);
        Ok(index)
    }

    /// Changes the size to `px` pixels per em and recomputes the cell
    /// metrics. Glyphs rasterized before are the wrong size afterwards.
    pub fn set_size(&mut self, px: f32) {
        use ab_glyph::ScaleFont;
        self.px = px;
        // Shaped glyphs are placed in pixels.
        self.shaped.clear();
        let face = &self.faces[self.styles[0]];
        let scaled = face.as_scaled(px_scale(face, px));
        let advance = ['M', '0', 'x']
            .into_iter()
            .find(|&c| has_glyph(face, c))
            .map(|c| scaled.h_advance(face.glyph_id(c)))
            .unwrap_or(px * 0.6);
        self.metrics = CellMetrics::new(
            advance,
            scaled.ascent(),
            scaled.descent(),
            scaled.line_gap(),
        );
    }

    /// The face used to draw `c` in `style`.
    fn face_for(&mut self, c: char, style: Style) -> Option<usize> {
        let styled = self.styles[style as usize];
        if has_glyph(&self.faces[styled], c) {
            return Some(styled);
        }
        let regular = self.styles[0];
        if has_glyph(&self.faces[regular], c) {
            return Some(regular);
        }
        if let Some(&face) = self.fallback.get(&(c, style)) {
            return face;
        }
        // A fallback face loaded for another character often has this one,
        // and asking fontconfig is a blocking match per family. It stands
        // in only for the families after the one it was found through, so
        // that the order does not depend on what was shown before.
        let loaded = self
            .ranks
            .iter()
            .filter(|&(&(face, s), _)| s == style && has_glyph(&self.faces[face], c))
            .map(|(&(face, _), &rank)| (rank, face))
            .min();
        let families = self.fallback_families.len() + 1;
        let better = loaded.map_or(families, |(rank, _)| rank);
        // The configured families, then any font.
        let mut face = None;
        for rank in 0..better {
            let family = self
                .fallback_families
                .get(rank)
                .cloned()
                .unwrap_or_default();
            let Ok(found) = self.find_and_load(&family, style, Some(c)) else {
                continue;
            };
            let best = self.ranks.entry((found, style)).or_insert(rank);
            *best = (*best).min(rank);
            if has_glyph(&self.faces[found], c) {
                face = Some(found);
                break;
            }
        }
        let face = face.or(loaded.map(|(_, face)| face));
        if face.is_none() {
            log::debug!("no font covers {c:?} (U+{:04X})", c as u32);
        }
        self.fallback.insert((c, style), face);
        face
    }

    /// Draws `text` (a character or an emoji sequence) as a color emoji, if
    /// it is shown as one and the emoji font has it.
    fn rasterize_color(&mut self, text: &str, wide: bool) -> Option<Glyph> {
        if !emoji::wants_color(text) {
            return None;
        }
        let fontconfig = &self.fontconfig;
        let font = self
            .emoji
            .get_or_insert_with(|| load_emoji_font_with(fontconfig))
            .as_ref()?;
        let glyph = font.glyph_for(text)?;
        let m = self.metrics;
        let slot = m.width * if wide { 2 } else { 1 };
        let (width, height, data) = font.rasterize(glyph, slot, m.height)?;
        Some(Glyph {
            width,
            height,
            left: (slot as i32 - width as i32) / 2,
            top: (m.height as i32 - height as i32) / 2,
            data,
            color: true,
        })
    }

    /// Rasterizes `c` for a one-cell slot, or a two-cell slot when `wide`.
    /// Returns `None` for characters with no visible pixels.
    pub fn rasterize(&mut self, c: char, style: Style, wide: bool) -> Option<Glyph> {
        if c == ' ' {
            return None;
        }
        if let Some(glyph) = self.rasterize_color(c.encode_utf8(&mut [0; 4]), wide) {
            return Some(glyph);
        }
        self.rasterize_text(c, style, wide)
    }

    /// Like `rasterize`, always in the text font: a coverage bitmap, never
    /// a color emoji.
    fn rasterize_text(&mut self, c: char, style: Style, wide: bool) -> Option<Glyph> {
        use unicode_width::UnicodeWidthChar;
        if c == ' ' {
            return None;
        }
        if let Some(glyph) = box_glyph(c, self.metrics) {
            return Some(glyph);
        }
        let index = self.face_for(c, style).unwrap_or(self.styles[0]);
        let face = &self.faces[index];
        let m = self.metrics;
        let id = face.glyph_id(c);
        let scale = px_scale(face, self.px);
        // Place the baseline where the cell's is, so bounds are cell-relative.
        let origin = ab_glyph::point(0.0, m.baseline as f32);
        let mut outline = face.outline_glyph(id.with_scale_and_position(scale, origin))?;

        // A narrow glyph in a two-cell slot, as for emoji presentation
        // sequences (`❄` + VS16): enlarge it to fill the slot like an emoji
        // would, and center it.
        // Icons keep the size their font gives them (they only shrink, below).
        let icon = is_icon(c);
        let slot_width = 2.0 * m.width as f32;
        let fill_slot = wide && c.width() == Some(1) && !icon;
        if fill_slot {
            let b = outline.px_bounds();
            let factor = (slot_width * 0.9 / b.width())
                .min(m.height as f32 * 0.9 / b.height())
                .clamp(1.0, 2.0);
            let scale = PxScale::from(scale.y * factor);
            outline = face.outline_glyph(id.with_scale_and_position(scale, origin))?;
        }

        // Symbols can stick out of the cell (♥ in JetBrains Mono) and would
        // overlap their neighbors: shrink them to fit, centered across the
        // cell and on the baseline. A pixel of overhang is left alone, as
        // fonts draw ● and ○ a little wider than the cell on purpose.
        // Letters keep their shape, italic overhangs included, and so do
        // powerline separators, which must reach the cell edges.
        // Nerd Font icons are often wider than a cell, and anything drawn in
        // the next cell would cover the part that sticks out: they shrink to
        // fit their slot, which is two cells when a space follows them (see
        // `renderer::build`), and are centered in it.
        let b = outline.px_bounds();
        let (w, h) = (m.width as f32, m.height as f32);
        let slot = if wide { slot_width } else { w };
        let fit = if icon {
            b.width() > slot + 1.0 || b.height() > h
        } else {
            !wide
                && !is_private_use(c)
                && !c.is_alphanumeric()
                && (b.min.x < -1.0 || b.max.x > w + 1.0)
        };
        if fit {
            // Rounding the bounds outward can add a pixel: shrink a pixel
            // more if the first try doesn't fit.
            for width in [slot, slot - 1.0] {
                let factor = (width.max(1.0) / b.width()).min(h / b.height());
                if factor >= 1.0 {
                    break;
                }
                let scale = PxScale::from(scale.y * factor);
                outline = face.outline_glyph(id.with_scale_and_position(scale, origin))?;
                if outline.px_bounds().width() <= slot {
                    break;
                }
            }
        }

        let bounds = outline.px_bounds();
        let (width, height, data) = coverage(&outline)?;
        // Center the visible ink: bitmaps can have faint antialiasing rows
        // on one side only.
        let ink = ink_rows(&data, width, 64).unwrap_or((0, height - 1));
        let ink_height = (ink.1 - ink.0 + 1) as i32;
        let centered_top = (m.height as i32 - ink_height) / 2 - ink.0 as i32;
        let (left, top) = if fill_slot {
            ((slot_width as i32 - width as i32) / 2, centered_top)
        } else if icon && ink_height <= m.height as i32 {
            // Icon fonts center glyphs on the font's math axis, which sits
            // above the cell's middle; center them in the slot instead.
            ((slot as i32 - width as i32) / 2, centered_top)
        } else if fit {
            // Keep it on the baseline unless that leaves it out of the cell.
            let top = (bounds.min.y as i32).clamp(0, (m.height as i32 - height as i32).max(0));
            ((m.width as i32 - width as i32) / 2, top)
        } else {
            (bounds.min.x as i32, bounds.min.y as i32)
        };
        let glyph = Glyph {
            width,
            height,
            left,
            top,
            data,
            color: false,
        };
        // Icons keep their shape.
        if icon {
            return Some(glyph);
        }
        Some(self.fake_style(glyph, index, fill_slot || fit))
    }

    /// `glyph` of `face` made bold or slanted, where the face fakes that
    /// style; `centered` keeps a glyph centered in its slot so.
    fn fake_style(&self, mut glyph: Glyph, face: usize, centered: bool) -> Glyph {
        let synthetic = self.synthetic[face];
        if synthetic.bold {
            // As FreeType's emboldening: a 24th of the size.
            let strength = (self.px / 24.0).round().max(1.0) as u32;
            glyph = embolden(&glyph, strength);
            if centered {
                glyph.left -= (strength / 2) as i32;
            }
        }
        if synthetic.italic {
            glyph = oblique(&glyph, self.metrics.baseline as i32, OBLIQUE_SHEAR);
        }
        glyph
    }

    /// Rasterizes glyph `id` of `face`, as shaping chose it, with its
    /// origin at the cell's left edge on the baseline.
    pub fn rasterize_shaped(&self, face: usize, id: u16) -> Option<Glyph> {
        let font = self.faces.get(face)?;
        let origin = ab_glyph::point(0.0, self.metrics.baseline as f32);
        let scale = px_scale(font, self.px);
        let outline = font.outline_glyph(GlyphId(id).with_scale_and_position(scale, origin))?;
        let bounds = outline.px_bounds();
        let (width, height, data) = coverage(&outline)?;
        let glyph = Glyph {
            width,
            height,
            left: bounds.min.x as i32,
            top: bounds.min.y as i32,
            data,
            color: false,
        };
        Some(self.fake_style(glyph, face, /* centered= */ false))
    }

    /// How a word is drawn: the text of its cells (a character or a
    /// cluster each) in `text`, each starting at a byte offset of `starts`
    /// (the first 0, in order), in `style`. `None` when shaping leaves
    /// every cell's glyph as it is. Without ligatures, only words with
    /// clusters or letters that join their neighbors need shaping.
    pub fn shape(&mut self, text: &str, starts: &[usize], style: Style) -> Option<Rc<Shaped>> {
        use std::hash::BuildHasher;
        // ASCII has no clusters and no joining letters.
        if !self.ligatures && text.is_ascii() {
            return None;
        }
        let clusters = text.chars().count() > starts.len();
        if !clusters
            && (starts.len() < 2 || !self.ligatures && !text.chars().any(shape::joins_neighbors))
        {
            return None;
        }
        let key = foldhash::fast::FixedState::default().hash_one((text, starts, style));
        if let Some(shaped) = self.shaped.get(&key) {
            return shaped.clone();
        }
        if self.shaped.len() >= SHAPED_WORDS {
            self.shaped.clear();
        }
        let shaped = self.shape_word(text, starts, style).map(Rc::new);
        self.shaped.insert(key, shaped.clone());
        shaped
    }

    /// [`Fonts::shape`] without the cache: shapes each run of cells drawn
    /// in one face.
    fn shape_word(&mut self, text: &str, starts: &[usize], style: Style) -> Option<Shaped> {
        let end = |cell: usize| starts.get(cell + 1).copied().unwrap_or(text.len());
        let faces: Vec<Option<usize>> = (0..starts.len())
            .map(|cell| self.cell_face(&text[starts[cell]..end(cell)], style))
            .collect();
        let mut shaped = Shaped {
            cells: vec![None; starts.len()],
            glyphs: Vec::new(),
        };
        let mut first = 0;
        while first < starts.len() {
            let mut last = first + 1;
            while last < starts.len() && faces[last] == faces[first] {
                last += 1;
            }
            if let Some(face) = faces[first] {
                let run = &text[starts[first]..end(last - 1)];
                self.shape_run(face, run, &starts[first..last], first, &mut shaped);
            }
            first = last;
        }
        shaped.cells.iter().any(Option::is_some).then_some(shaped)
    }

    /// The face a cell's text is shaped in: the one its first character is
    /// drawn in, if that has the others too. `None` for cells drawn
    /// another way: box drawing, icons, color emoji, and text with a
    /// variation selector, which asks for an emoji or text form.
    fn cell_face(&mut self, text: &str, style: Style) -> Option<usize> {
        let mut chars = text.chars();
        let first = chars.next()?;
        if is_drawn(first)
            || is_icon(first)
            || emoji::wants_color(text)
            || text.contains(['\u{fe0e}', '\u{fe0f}'])
        {
            return None;
        }
        let face = self.face_for(first, style)?;
        chars
            .all(|c| is_joiner_or_selector(c) || has_glyph(&self.faces[face], c))
            .then_some(face)
    }

    /// Shapes `run`, the text of the word's cells from `first` on, all
    /// drawn in `face`, into `shaped`; `starts` are the byte offsets of
    /// those cells in the word.
    fn shape_run(
        &mut self,
        face: usize,
        run: &str,
        starts: &[usize],
        first: usize,
        shaped: &mut Shaped,
    ) {
        use ab_glyph::ScaleFont;
        let source = &self.sources[face];
        let shaper = self.shaping[face].get_or_insert_with(|| {
            ShapingFace::try_new(source.data, source.index, &source.variations)
                .inspect_err(|e| log::warn!("can't shape with face {face}: {e}"))
                .ok()
        });
        let Some(shaper) = shaper.as_mut() else {
            return;
        };
        let buffer = shaper.shape(run, self.ligatures);
        let font = &self.faces[face];
        let scale = font.as_scaled(px_scale(font, self.px)).h_scale_factor();
        let starts: Vec<usize> = starts.iter().map(|start| start - starts[0]).collect();
        let own_glyph = |cell: usize| {
            let end = starts.get(cell + 1).copied().unwrap_or(run.len());
            let mut chars = run[starts[cell]..end].chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Some(font.glyph_id(c).0),
                _ => None,
            }
        };
        let glyphs = (buffer.glyph_infos(), buffer.glyph_positions());
        shape::place(shaped, face, first, &starts, glyphs, scale, own_glyph);
    }
}

/// Draws `outline` as a coverage bitmap, `None` when it is empty.
fn coverage(outline: &OutlinedGlyph) -> Option<(u32, u32, Vec<u8>)> {
    let bounds = outline.px_bounds();
    let (width, height) = (bounds.width() as u32, bounds.height() as u32);
    if width == 0 || height == 0 {
        return None;
    }
    let mut data = vec![0; (width * height) as usize];
    // The pixels come in order, row by row: counting them spares working
    // out the index from `x` and `y`, which the rasterizer divides it
    // into, on every pixel.
    let mut pixel = 0;
    outline.draw(|x, y, coverage| {
        debug_assert_eq!((y * width + x) as usize, pixel);
        if let Some(px) = data.get_mut(pixel) {
            // Rounded by adding a half: `as` saturates, and `round` is a
            // library call without SSE4.1.
            *px = (coverage * 255.0 + 0.5) as u8;
        }
        pixel += 1;
    });
    Some((width, height, data))
}

/// `glyph` with strokes `strength` pixels thicker, toward the right: each
/// pixel is the most of those up to `strength` to its left.
fn embolden(glyph: &Glyph, strength: u32) -> Glyph {
    let width = glyph.width + strength;
    let mut data = vec![0u8; (width * glyph.height) as usize];
    for (src, dst) in glyph
        .data
        .chunks_exact(glyph.width as usize)
        .zip(data.chunks_exact_mut(width as usize))
    {
        for (x, &coverage) in src.iter().enumerate() {
            for d in &mut dst[x..=x + strength as usize] {
                *d = (*d).max(coverage);
            }
        }
    }
    Glyph {
        width,
        data,
        ..*glyph
    }
}

/// `glyph` slanted: each row moves right by `shear` times its height above
/// `baseline` (left below it), the fraction of a pixel split between two.
fn oblique(glyph: &Glyph, baseline: i32, shear: f32) -> Glyph {
    if glyph.height == 0 || glyph.width == 0 {
        return glyph.clone();
    }
    let shift = |y: u32| shear * (baseline as f32 - (glyph.top as f32 + y as f32 + 0.5));
    // Rows higher up move further right: the first row the most.
    let (most, least) = (shift(0), shift(glyph.height - 1));
    let left = least.floor() as i32;
    let width = ((glyph.width as f32 + most).ceil() as i32 - left) as u32;
    let mut sums = vec![0.0f32; (width * glyph.height) as usize];
    for (y, (src, dst)) in glyph
        .data
        .chunks_exact(glyph.width as usize)
        .zip(sums.chunks_exact_mut(width as usize))
        .enumerate()
    {
        let s = shift(y as u32);
        let whole = s.floor();
        let frac = s - whole;
        let start = (whole as i32 - left) as usize;
        for (x, &coverage) in src.iter().enumerate() {
            let c = f32::from(coverage);
            dst[start + x] += c * (1.0 - frac);
            if let Some(next) = dst.get_mut(start + x + 1) {
                *next += c * frac;
            }
        }
    }
    Glyph {
        width,
        left: glyph.left + left,
        data: sums
            .into_iter()
            .map(|v| v.round().clamp(0.0, 255.0) as u8)
            .collect(),
        ..*glyph
    }
}

impl Fonts {
    /// Rasterizes a grapheme cluster: a character with combining marks,
    /// and possibly characters that join it but take up cells of their own
    /// (Thai ำ after a consonant). When Unicode composes it into one
    /// character (`e` + U+0301 is `é`), that character is drawn; otherwise
    /// the marks are drawn centered over the character they follow, and
    /// spacing characters in their own cells.
    pub fn rasterize_cluster(&mut self, text: &str, style: Style, wide: bool) -> Option<Glyph> {
        use unicode_normalization::UnicodeNormalization;
        use unicode_width::UnicodeWidthChar;
        if let Some(glyph) = self.rasterize_color(text, wide) {
            return Some(glyph);
        }
        let composed: String = text.nfc().collect();
        let mut chars = composed.chars();
        let base = chars.next()?;
        // A narrow character fills a two-cell slot only when nothing else
        // is drawn in it, as for emoji presentation sequences (`❄` + VS16).
        let spacing = chars.clone().any(|c| c.width().unwrap_or(0) > 0);
        // VS15 asks for the text form, which `rasterize` wouldn't know.
        let mut glyph = if text.contains('\u{fe0e}') {
            self.rasterize_text(base, style, wide && !spacing)
        } else {
            self.rasterize(base, style, wide && !spacing)
        };
        let cell = self.metrics.width as i32;
        // The cell the last character drawn starts in, and its width.
        let (mut col, mut cols) = (0, if wide && !spacing { 2 } else { 1 });
        for c in chars {
            let width = c.width().unwrap_or(0) as i32;
            // Joiners and variation selectors have no ink of their own.
            if width == 0 && is_joiner_or_selector(c) {
                continue;
            }
            // A color bitmap has no room for marks, which `overlay` can only
            // combine with other coverage bitmaps.
            if glyph.as_ref().is_some_and(|g| g.color) {
                break;
            }
            // A spacing character takes its cells even when it has no ink
            // (a no-break space).
            if width > 0 {
                col += cols;
                cols = width;
            }
            let Some(mut part) = self.rasterize_text(c, style, /* wide= */ false) else {
                continue;
            };
            if width > 0 {
                part.left += col * cell;
            } else {
                part.left = col * cell + (cols * cell - part.width as i32) / 2;
            }
            glyph = Some(match glyph {
                Some(base) => overlay(&base, &part),
                None => part,
            });
        }
        glyph
    }
}

/// ZWJ, ZWNJ and variation selectors.
fn is_joiner_or_selector(c: char) -> bool {
    matches!(c, '\u{200c}' | '\u{200d}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}')
}

/// Combines two glyph bitmaps, positioned by their offsets, into one.
fn overlay(a: &Glyph, b: &Glyph) -> Glyph {
    let left = a.left.min(b.left);
    let top = a.top.min(b.top);
    let right = (a.left + a.width as i32).max(b.left + b.width as i32);
    let bottom = (a.top + a.height as i32).max(b.top + b.height as i32);
    let (width, height) = ((right - left) as u32, (bottom - top) as u32);
    let mut data = vec![0u8; (width * height) as usize];
    for g in [a, b] {
        let (dx, dy) = ((g.left - left) as u32, (g.top - top) as u32);
        for y in 0..g.height {
            for x in 0..g.width {
                let src = g.data[(y * g.width + x) as usize];
                let dst = &mut data[((y + dy) * width + x + dx) as usize];
                *dst = (*dst).max(src);
            }
        }
    }
    Glyph {
        width,
        height,
        left,
        top,
        data,
        color: false,
    }
}

/// Draws an underline of `style` spanning `cells` cells. The bitmap is as
/// wide as the cells and positioned relative to the cell top; patterns
/// repeat per cell so neighboring cells join seamlessly.
#[must_use]
pub fn underline_glyph(style: Underline, m: CellMetrics, cells: u32) -> Option<Glyph> {
    let (cw, ch) = (m.width, m.height);
    let width = cw * cells;
    let t = m.stroke.max(1);
    // Thinner lines when a double underline wouldn't fit the cell.
    let t = if style == Underline::Double {
        t.min((ch / 3).max(1))
    } else {
        t
    };
    let (top, height) = match style {
        Underline::None => return None,
        Underline::Double => (m.underline.min(ch.saturating_sub(3 * t)), 3 * t),
        Underline::Curly => {
            let band = curly_band(m);
            (
                m.underline.saturating_sub(1).min(ch.saturating_sub(band)),
                band,
            )
        }
        _ => (m.underline.min(ch.saturating_sub(t)), t),
    };
    let height = height.min(ch);
    let mut data = vec![0u8; (width * height) as usize];
    let mut fill = |x0: u32, x1: u32, y0: u32, y1: u32| {
        for y in y0..y1.min(height) {
            for x in x0..x1.min(width) {
                data[(y * width + x) as usize] = 255;
            }
        }
    };
    match style {
        Underline::None => unreachable!("no glyph is made for Underline::None"),
        Underline::Single => fill(0, width, 0, t),
        Underline::Double => {
            fill(0, width, 0, t);
            fill(0, width, 2 * t, 3 * t);
        }
        Underline::Dotted => {
            // Square dots, an even number per cell so the rhythm is regular.
            let dot = t.max(2);
            let per_cell = (cw / (2 * dot)).max(1);
            for cell in 0..cells {
                for i in 0..per_cell {
                    let x = (cell * cw + (2 * i + 1) * cw / (2 * per_cell)).saturating_sub(dot / 2);
                    fill(x, x + dot, 0, t);
                }
            }
        }
        Underline::Dashed => {
            // One dash per cell, with a gap split over both ends.
            for cell in 0..cells {
                let gap = cw / 6;
                fill(cell * cw + gap, (cell + 1) * cw - gap, 0, t);
            }
        }
        Underline::Curly => draw_wave(&mut data, width, height, cw, t),
    }
    Some(Glyph {
        width,
        height,
        left: 0,
        top: top as i32,
        data,
        color: false,
    })
}

/// Amplitude of the curly underline, in pixels.
fn curly_amplitude(m: CellMetrics) -> f32 {
    (m.height as f32 / 14.0).max(1.2)
}

/// Height of the bitmap holding the curly underline.
fn curly_band(m: CellMetrics) -> u32 {
    (2.0 * curly_amplitude(m) + m.stroke.max(1) as f32).ceil() as u32 + 1
}

/// A sine wave with one period per cell, antialiased by the distance of
/// each pixel center to the curve.
fn draw_wave(data: &mut [u8], width: u32, height: u32, period: u32, thickness: u32) {
    let amplitude = (height as f32 - 1.0 - thickness as f32) / 2.0;
    let mid = height as f32 / 2.0;
    let k = std::f32::consts::TAU / period as f32;
    for x in 0..width {
        let px = x as f32 + 0.5;
        let y_curve = mid - amplitude * (k * px).cos();
        let slope = amplitude * k * (k * px).sin();
        let scale = (1.0 + slope * slope).sqrt();
        for y in 0..height {
            let distance = ((y as f32 + 0.5) - y_curve).abs() / scale;
            let coverage = (thickness as f32 / 2.0 + 0.5 - distance).clamp(0.0, 1.0);
            data[(y * width + x) as usize] = (coverage * 255.0).round() as u8;
        }
    }
}

/// Arm weights (up, down, left, right) of U+2500–U+257F, sixteen
/// characters per row: 0 none, 1 light, 2 heavy, 3 double. `----` marks
/// the dashed, rounded and diagonal lines, which are drawn separately.
const BOX_ARMS: [&str; 8] = [
    "0011 0022 1100 2200 ---- ---- ---- ---- ---- ---- ---- ---- 0101 0102 0201 0202",
    "0110 0120 0210 0220 1001 1002 2001 2002 1010 1020 2010 2020 1101 1102 2101 1201",
    "2201 2102 1202 2202 1110 1120 2110 1210 2210 2120 1220 2220 0111 0121 0112 0122",
    "0211 0221 0212 0222 1011 1021 1012 1022 2011 2021 2012 2022 1111 1121 1112 1122",
    "2111 1211 2211 2121 2112 1221 1212 2122 1222 2221 2212 2222 ---- ---- ---- ----",
    "0033 3300 0103 0301 0303 0130 0310 0330 1003 3001 3003 1030 3010 3030 1103 3301",
    "3303 1130 3310 3330 0133 0311 0333 1033 3011 3033 1133 3311 3333 ---- ---- ----",
    "---- ---- ---- ---- 0010 1000 0001 0100 0020 2000 0002 0200 0012 1200 0021 2100",
];

/// Line weights of the four arms (up, down, left, right) of a box-drawing
/// character made of straight lines meeting at the center.
fn box_arms(c: char) -> Option<[u8; 4]> {
    let index = (c as u32).checked_sub(0x2500).filter(|&i| i < 0x80)? as usize;
    let entry = BOX_ARMS[index / 16].split(' ').nth(index % 16)?;
    let mut arms = [0; 4];
    for (arm, digit) in arms.iter_mut().zip(entry.bytes()) {
        *arm = digit.checked_sub(b'0').filter(|&d| d <= 3)?;
    }
    Some(arms)
}

/// Start of a band `thickness` wide centered in `size`.
fn band_start(thickness: u32, size: u32) -> u32 {
    (size - thickness.min(size)) / 2
}

/// A coverage bitmap the size of a cell.
struct Canvas {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl Canvas {
    fn new(width: u32, height: u32) -> Canvas {
        Canvas {
            width,
            height,
            data: vec![0; (width * height) as usize],
        }
    }

    /// Sets the pixels in `x0..x1` × `y0..y1`, clipped to the canvas.
    fn fill(&mut self, x0: u32, y0: u32, x1: u32, y1: u32, value: u8) {
        for y in y0.min(self.height)..y1.min(self.height) {
            for x in x0.min(self.width)..x1.min(self.width) {
                self.data[(y * self.width + x) as usize] = value;
            }
        }
    }

    /// Draws an antialiased line `thickness` wide, given the distance from
    /// a point to its center line.
    fn stroke(&mut self, thickness: f32, distance: impl Fn(f32, f32) -> f32) {
        for y in 0..self.height {
            for x in 0..self.width {
                let d = distance(x as f32 + 0.5, y as f32 + 0.5);
                let coverage = (thickness / 2.0 + 0.5 - d).clamp(0.0, 1.0);
                let px = &mut self.data[(y * self.width + x) as usize];
                *px = (*px).max((coverage * 255.0).round() as u8);
            }
        }
    }
}

impl Canvas {
    /// Fills the region where `inside` holds, given coordinates relative
    /// to the cell (0 to 1 across and down), at `value`. Each pixel is
    /// sampled 4×4 times for antialiased edges.
    fn shape(&mut self, value: u8, inside: impl Fn(f32, f32) -> bool) {
        let (w, h) = (self.width as f32, self.height as f32);
        for y in 0..self.height {
            for x in 0..self.width {
                let mut hits = 0;
                for sy in 0..4 {
                    for sx in 0..4 {
                        let u = (x as f32 + (sx as f32 + 0.5) / 4.0) / w;
                        let v = (y as f32 + (sy as f32 + 0.5) / 4.0) / h;
                        hits += u32::from(inside(u, v));
                    }
                }
                let px = &mut self.data[(y * self.width + x) as usize];
                *px = (*px).max((hits * u32::from(value) / 16) as u8);
            }
        }
    }
}

/// Draws straight box-drawing lines meeting at the center. A double line
/// is drawn as one wide band whose middle is then cleared.
fn draw_arms(canvas: &mut Canvas, stroke: u32, arms: [u8; 4]) {
    let (w, h) = (canvas.width, canvas.height);
    let thickness = |weight: u8| stroke * u32::from(weight);
    let band = |t: u32, size: u32| (band_start(t, size), band_start(t, size) + t);
    let [up, down, left, right] = arms;
    let (vertical, horizontal) = (thickness(up.max(down)), thickness(left.max(right)));
    // Arms run past the center to the far side of the band crossing them,
    // or of their own band when nothing crosses.
    let (x0, x1) = band(if vertical > 0 { vertical } else { horizontal }, w);
    let (y0, y1) = band(if horizontal > 0 { horizontal } else { vertical }, h);
    if up > 0 {
        let (a, b) = band(thickness(up), w);
        canvas.fill(a, 0, b, y1, 255);
    }
    if down > 0 {
        let (a, b) = band(thickness(down), w);
        canvas.fill(a, y0, b, h, 255);
    }
    if left > 0 {
        let (a, b) = band(thickness(left), h);
        canvas.fill(0, a, x1, b, 255);
    }
    if right > 0 {
        let (a, b) = band(thickness(right), h);
        canvas.fill(x0, a, w, b, 255);
    }

    // The gap between the two lines of a double band.
    let gap = |size: u32| {
        let a = band_start(3 * stroke, size) + stroke;
        (a, a + stroke)
    };
    // Spans along an axis where the gaps of its double arms (`before`,
    // `after`) are cleared, given the arms crossing them.
    let spans = |size: u32, [before, after]: [u8; 2], [p, q]: [u8; 2]| {
        let (lo, hi) = if p == 3 || q == 3 {
            // Double lines crossing: each pair of lines turns a corner.
            let (g0, g1) = gap(size);
            (g1, g0)
        } else if p.max(q) > 0 && !(before == 3 && after == 3 && (p == 0 || q == 0)) {
            // A single line crossing or turning the corner spans the gap.
            band(thickness(p.max(q)), size)
        } else {
            // Nothing crosses, or a single line meets the double line in a
            // tee and stops at its near side.
            (size, 0)
        };
        [
            (before == 3).then_some((0, lo)),
            (after == 3).then_some((hi, size)),
        ]
    };
    let (g0, g1) = gap(h);
    for (a, b) in spans(w, [left, right], [up, down]).into_iter().flatten() {
        canvas.fill(a, g0, b, g1, 0);
    }
    let (g0, g1) = gap(w);
    for (a, b) in spans(h, [up, down], [left, right]).into_iter().flatten() {
        canvas.fill(g0, a, g1, b, 0);
    }
}

/// Draws `count` dashes per cell, each centered in its share of the cell.
fn draw_dashes(canvas: &mut Canvas, thickness: u32, count: u32, vertical: bool) {
    let (length, across) = if vertical {
        (canvas.height, canvas.width)
    } else {
        (canvas.width, canvas.height)
    };
    let a = band_start(thickness, across);
    for i in 0..count {
        let (from, to) = (i * length / count, (i + 1) * length / count);
        let gap = ((to - from) / 3).max(1);
        // Saturating: the cell can be narrower than the dashes and gaps.
        let (from, to) = (from + gap / 2, to.saturating_sub(gap - gap / 2));
        if vertical {
            canvas.fill(a, from, a + thickness, to, 255);
        } else {
            canvas.fill(from, a, to, a + thickness, 255);
        }
    }
}

/// Draws a rounded corner: a quarter circle joining the middles of the
/// edges toward `dx` (1 right, -1 left) and `dy` (1 down, -1 up), meeting
/// the straight lines of the neighboring cells.
fn draw_arc(canvas: &mut Canvas, stroke: u32, dx: f32, dy: f32) {
    let (w, h) = (canvas.width as f32, canvas.height as f32);
    let s = stroke as f32;
    let mx = band_start(stroke, canvas.width) as f32 + s / 2.0;
    let my = band_start(stroke, canvas.height) as f32 + s / 2.0;
    let r = (if dx > 0.0 { w - mx } else { mx }).min(if dy > 0.0 { h - my } else { my });
    let (cx, cy) = (mx + dx * r, my + dy * r);
    canvas.stroke(s, |x, y| {
        let (vx, vy) = (x - cx, y - cy);
        let arc = if vx * dx <= 0.0 && vy * dy <= 0.0 {
            (vx.hypot(vy) - r).abs()
        } else {
            f32::INFINITY
        };
        // Straight runs from the arc's ends to the edges.
        let horizontal = if vx * dx >= 0.0 {
            (y - my).abs()
        } else {
            vx.hypot(y - my)
        };
        let vertical = if vy * dy >= 0.0 {
            (x - mx).abs()
        } else {
            (x - mx).hypot(vy)
        };
        arc.min(horizontal).min(vertical)
    });
}

/// Whether [`box_glyph`] may draw `c`, rather than a font.
fn is_drawn(c: char) -> bool {
    matches!(c,
        '\u{2500}'..='\u{259f}'
        | '\u{25d6}' | '\u{25d7}'
        | '\u{25e2}'..='\u{25e5}'
        | '\u{2800}'..='\u{28ff}'
        | '\u{2bca}' | '\u{2bcb}'
        | '\u{1cc00}'..='\u{1cebf}'
        | '\u{1fb00}'..='\u{1fbff}')
}

/// Draws box-drawing and block characters to fill the cell exactly, so
/// lines join across cells regardless of the font's metrics.
fn box_glyph(c: char, m: CellMetrics) -> Option<Glyph> {
    // Most characters are left to fonts; don't allocate a canvas for them.
    if !is_drawn(c) {
        return None;
    }
    let (w, h) = (m.width, m.height);
    let s = m.stroke;
    let mut canvas = Canvas::new(w, h);
    let eighth_h = |n: u32| (h * n + 4) / 8;
    let eighth_w = |n: u32| (w * n + 4) / 8;
    if let Some(arms) = box_arms(c) {
        draw_arms(&mut canvas, s, arms);
    } else {
        match c {
            // Triple and quadruple dashes: light and heavy, horizontal and
            // vertical.
            '┄'..='┋' => {
                let i = c as u32 - '┄' as u32;
                draw_dashes(&mut canvas, s * (1 + i % 2), 3 + i / 4, i / 2 % 2 == 1);
            }
            '╌'..='╏' => {
                let i = c as u32 - '╌' as u32;
                draw_dashes(&mut canvas, s * (1 + i % 2), 2, i / 2 == 1);
            }
            '╭' => draw_arc(&mut canvas, s, 1.0, 1.0),
            '╮' => draw_arc(&mut canvas, s, -1.0, 1.0),
            '╯' => draw_arc(&mut canvas, s, -1.0, -1.0),
            '╰' => draw_arc(&mut canvas, s, 1.0, -1.0),
            // Diagonals from corner to corner, so they join across cells.
            '╱'..='╳' => {
                let (wf, hf) = (w as f32, h as f32);
                let length = wf.hypot(hf);
                if c != '╲' {
                    canvas.stroke(s as f32, |x, y| (hf * x + wf * y - wf * hf).abs() / length);
                }
                if c != '╱' {
                    canvas.stroke(s as f32, |x, y| (hf * x - wf * y).abs() / length);
                }
            }
            '█' => canvas.fill(0, 0, w, h, 255),
            '▀' => canvas.fill(0, 0, w, eighth_h(4), 255),
            '▔' => canvas.fill(0, 0, w, eighth_h(1), 255),
            '▕' => canvas.fill(w - eighth_w(1), 0, w, h, 255),
            '▐' => canvas.fill(w - eighth_w(4), 0, w, h, 255),
            '░' => canvas.fill(0, 0, w, h, 64),
            '▒' => canvas.fill(0, 0, w, h, 128),
            '▓' => canvas.fill(0, 0, w, h, 192),
            // Lower one eighth to seven eighths (including the lower half).
            '▁'..='▇' => {
                let n = c as u32 - '▁' as u32 + 1;
                canvas.fill(0, h - eighth_h(n), w, h, 255);
            }
            // Left seven eighths down to one eighth (including the left half).
            '▉'..='▏' => {
                let n = 7 - (c as u32 - '▉' as u32);
                canvas.fill(0, 0, eighth_w(n), h, 255);
            }
            // Quadrants, as bits: upper left 1, upper right 2, lower left
            // 4, lower right 8.
            '▖'..='▟' => {
                let bits = [4, 8, 1, 13, 9, 7, 11, 2, 6, 14][(c as u32 - '▖' as u32) as usize];
                let (mx, my) = (eighth_w(4), eighth_h(4));
                for (bit, x0, y0, x1, y1) in [
                    (1, 0, 0, mx, my),
                    (2, mx, 0, w, my),
                    (4, 0, my, mx, h),
                    (8, mx, my, w, h),
                ] {
                    if bits & bit != 0 {
                        canvas.fill(x0, y0, x1, y1, 255);
                    }
                }
            }
            // Braille: square dots on a 2×4 grid spaced evenly across
            // cells, so braille graphs line up like pixels.
            '\u{2801}'..='\u{28FF}' => {
                let bits = c as u32 - 0x2800;
                let size = (w / 4).min(h / 8).max(1);
                let start = |i: u32, cells: u32, length: u32| {
                    ((2 * i + 1) * length / (2 * cells)).saturating_sub(size / 2)
                };
                // Dots 1–3 and 7 down the left column, 4–6 and 8 down the
                // right, as bits 0–7.
                for (bit, column, row) in [
                    (0, 0, 0),
                    (1, 0, 1),
                    (2, 0, 2),
                    (3, 1, 0),
                    (4, 1, 1),
                    (5, 1, 2),
                    (6, 0, 3),
                    (7, 1, 3),
                ] {
                    if bits & (1 << bit) != 0 {
                        let (x, y) = (start(column, 2, w), start(row, 4, h));
                        canvas.fill(x, y, x + size, y + size, 255);
                    }
                }
            }
            // Double diagonals, as two light ones a stroke to either side:
            // corner to corner, shifted across so they continue into the
            // next cells, and chevrons, shifted down and up.
            '\u{1CC1F}' | '\u{1CC20}' | '\u{1CE09}' | '\u{1CE0A}' => {
                // Shifts that put the lines a stroke from the middle at
                // right angles to them.
                let (wf, hf, t) = (w as f32, h as f32, s as f32);
                let across = t * wf.hypot(hf) / hf;
                let half = wf / 2.0;
                let down = t * half.hypot(hf / 2.0) / half;
                let (points, shift): (&[usize], (f32, f32)) = match c {
                    '\u{1CC1F}' => (&[2, 6], (across, 0.0)),
                    '\u{1CC20}' => (&[0, 8], (across, 0.0)),
                    '\u{1CE09}' => (&[6, 4, 8], (0.0, down)),
                    _ => (&[0, 4, 2], (0.0, down)),
                };
                draw_polyline(&mut canvas, s, points, shift);
                draw_polyline(&mut canvas, s, points, (-shift.0, -shift.1));
            }
            // A circle over a 4×4 block of cells, with another a block of
            // 2×2 cells across inside it, in pieces numbered across then
            // down: the outer cells hold twelfths of the large one, the
            // inner cells quarters of the small one.
            '\u{1CC30}'..='\u{1CC3F}' => {
                let i = c as u32 - 0x1cc30;
                let (col, row) = ((i % 4) as f32, (i / 4) as f32);
                let inner = (1.0..=2.0).contains(&col) && (1.0..=2.0).contains(&row);
                let (wf, hf, t) = (w as f32, h as f32, s as f32);
                let scale = if inner { 1.0 } else { 2.0 };
                let (rx, ry) = (scale * wf - t / 2.0, scale * hf - t / 2.0);
                canvas.stroke(t, |x, y| {
                    // Distance to the ellipse through the block's center,
                    // to first order.
                    let (dx, dy) = (col * wf + x - 2.0 * wf, row * hf + y - 2.0 * hf);
                    let f = (dx / rx).hypot(dy / ry);
                    let gradient = (dx / (rx * rx)).hypot(dy / (ry * ry)) / f;
                    (f - 1.0).abs() / gradient
                });
            }
            // Two half circles centered on opposite edges, for chains of
            // circles across cells: left and right, then top and bottom.
            '\u{1CE00}' | '\u{1CE01}' => {
                let (wf, hf) = (w as f32, h as f32);
                let centers = if c == '\u{1CE00}' {
                    [(0.0, hf / 2.0), (wf, hf / 2.0)]
                } else {
                    [(wf / 2.0, 0.0), (wf / 2.0, hf)]
                };
                draw_circles(&mut canvas, s, &centers, wf / 2.0, /* filled= */ false);
            }
            // Half discs with their flat side on the cell edge, so ◗ and ◖
            // round off whatever is next to them and pairs make a circle a
            // cell wide.
            '◖' | '◗' => {
                let x = if c == '◖' { w as f32 } else { 0.0 };
                draw_circles(
                    &mut canvas,
                    s,
                    &[(x, h as f32 / 2.0)],
                    w as f32 / 2.0,
                    /* filled= */ true,
                );
            }
            // The upper and lower halves of a disc a cell wide.
            '⯊' | '⯋' => {
                let (wf, hf) = (w as f32, h as f32);
                let upper = c == '⯊';
                canvas.shape(255, |u, v| {
                    (v < 0.5) == upper && (u * wf - wf / 2.0).hypot(v * hf - hf / 2.0) < wf / 2.0
                });
            }
            '◢' => canvas.shape(255, |u, v| u + v > 1.0),
            '◣' => canvas.shape(255, |u, v| v > u),
            '◤' => canvas.shape(255, |u, v| u + v < 1.0),
            '◥' => canvas.shape(255, |u, v| v < u),
            _ if draw_legacy(&mut canvas, c, s) => {}
            _ => return None,
        }
    }
    Some(Glyph {
        width: w,
        height: h,
        left: 0,
        top: 0,
        data: canvas.data,
        color: false,
    })
}

/// Smooth mosaics (U+1FB3C–U+1FB67): the part of the cell on one side of
/// a line, as the line's two ends and the corner on the filled side, in
/// (x, y) pairs with x in halves and y in thirds of the cell.
const MOSAICS: [[u8; 6]; 44] = [
    [0, 2, 1, 3, 0, 3],
    [0, 2, 2, 3, 0, 3],
    [0, 1, 1, 3, 0, 3],
    [0, 1, 2, 3, 0, 3],
    [0, 0, 1, 3, 0, 3],
    [0, 1, 1, 0, 2, 3],
    [0, 1, 2, 0, 2, 3],
    [0, 2, 1, 0, 2, 3],
    [0, 2, 2, 0, 2, 3],
    [0, 3, 1, 0, 2, 3],
    [0, 2, 2, 1, 2, 3],
    [1, 3, 2, 2, 2, 3],
    [0, 3, 2, 2, 2, 3],
    [1, 3, 2, 1, 2, 3],
    [0, 3, 2, 1, 2, 3],
    [1, 3, 2, 0, 2, 3],
    [1, 0, 2, 1, 0, 3],
    [0, 0, 2, 1, 0, 3],
    [1, 0, 2, 2, 0, 3],
    [0, 0, 2, 2, 0, 3],
    [1, 0, 2, 3, 0, 3],
    [0, 1, 2, 2, 0, 3],
    [0, 2, 1, 3, 2, 0],
    [0, 2, 2, 3, 2, 0],
    [0, 1, 1, 3, 2, 0],
    [0, 1, 2, 3, 2, 0],
    [0, 0, 1, 3, 2, 0],
    [0, 1, 1, 0, 0, 0],
    [0, 1, 2, 0, 0, 0],
    [0, 2, 1, 0, 0, 0],
    [0, 2, 2, 0, 0, 0],
    [0, 3, 1, 0, 0, 0],
    [0, 2, 2, 1, 0, 0],
    [1, 3, 2, 2, 0, 0],
    [0, 3, 2, 2, 0, 0],
    [1, 3, 2, 1, 0, 0],
    [0, 3, 2, 1, 0, 0],
    [1, 3, 2, 0, 0, 0],
    [1, 0, 2, 1, 2, 0],
    [0, 0, 2, 1, 2, 0],
    [1, 0, 2, 2, 2, 0],
    [0, 0, 2, 2, 2, 0],
    [1, 0, 2, 3, 2, 0],
    [0, 1, 2, 2, 2, 0],
];

/// The triangle between the cell's center and its left, upper, right or
/// lower edge (`edge` 0 to 3), in cell coordinates.
fn in_quarter(edge: u32, u: f32, v: f32) -> bool {
    match edge {
        0 => u < v && u < 1.0 - v,
        1 => v < u && v < 1.0 - u,
        2 => u > v && u > 1.0 - v,
        _ => v > u && v > 1.0 - u,
    }
}

/// Distance from (`x`, `y`) to the segment from `a` to `b`.
fn segment_distance(x: f32, y: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let t = (((x - a.0) * dx + (y - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    (x - a.0 - t * dx).hypot(y - a.1 - t * dy)
}

/// Draws circles of `radius` around `centers`, in pixels: filled, or as
/// light lines just inside the radius.
fn draw_circles(
    canvas: &mut Canvas,
    stroke: u32,
    centers: &[(f32, f32)],
    radius: f32,
    filled: bool,
) {
    let distance = |x: f32, y: f32| {
        centers
            .iter()
            .map(|&(cx, cy)| (x - cx).hypot(y - cy))
            .fold(f32::INFINITY, f32::min)
    };
    if filled {
        let (w, h) = (canvas.width as f32, canvas.height as f32);
        canvas.shape(255, |u, v| distance(u * w, v * h) < radius);
    } else {
        let t = stroke as f32;
        canvas.stroke(t, |x, y| (distance(x, y) - (radius - t / 2.0)).abs());
    }
}

/// Draws a light line through `points` of a 3×3 grid over the cell,
/// numbered across then down, moved by `shift` pixels. The corners are the
/// cell's, as for ╱ and ╲, and the middles are where ─ and │ run.
fn draw_polyline(canvas: &mut Canvas, stroke: u32, points: &[usize], shift: (f32, f32)) {
    let (w, h) = (canvas.width as f32, canvas.height as f32);
    let s = stroke as f32;
    let xs = [0.0, band_start(stroke, canvas.width) as f32 + s / 2.0, w];
    let ys = [0.0, band_start(stroke, canvas.height) as f32 + s / 2.0, h];
    let point = |i: usize| (xs[i % 3] + shift.0, ys[i / 3] + shift.1);
    canvas.stroke(s, |x, y| {
        points
            .windows(2)
            .map(|p| segment_distance(x, y, point(p[0]), point(p[1])))
            .fold(f32::INFINITY, f32::min)
    });
}

/// Draws the Symbols for Legacy Computing (U+1FB00–U+1FBEF) that are
/// made of blocks, wedges, shades and lines, so that they tile like the
/// block elements. Returns `false` for other characters.
fn draw_legacy(canvas: &mut Canvas, c: char, stroke: u32) -> bool {
    const SHADE: u8 = 128;
    let (w, h) = (canvas.width, canvas.height);
    let eighth_h = |n: u32| (h * n + 4) / 8;
    let eighth_w = |n: u32| (w * n + 4) / 8;
    let i = (c as u32).wrapping_sub(0x1fb00);
    match i {
        // Sextants: a 2×3 grid, numbered across then down, without the
        // left and right halves, which are ▌ and ▐.
        0x00..=0x3b => {
            let mut bits = i + 1;
            if bits >= 21 {
                bits += 1;
            }
            if bits >= 42 {
                bits += 1;
            }
            let third = |n: u32| (h * n + 1) / 3;
            for cell in 0..6 {
                if bits & (1 << cell) != 0 {
                    let (x0, x1) = if cell % 2 == 0 {
                        (0, eighth_w(4))
                    } else {
                        (eighth_w(4), w)
                    };
                    canvas.fill(x0, third(cell / 2), x1, third(cell / 2 + 1), 255);
                }
            }
        }
        0x3c..=0x67 => {
            let [x1, y1, x2, y2, cx, cy] = MOSAICS[(i - 0x3c) as usize].map(f32::from);
            let side = |x: f32, y: f32| (x2 - x1) * (y - y1) - (y2 - y1) * (x - x1);
            let corner = side(cx, cy) > 0.0;
            canvas.shape(255, |u, v| (side(u * 2.0, v * 3.0) > 0.0) == corner);
        }
        // Triangles from the center to an edge: all but one, then one.
        0x68..=0x6f => canvas.shape(255, |u, v| in_quarter(i % 4, u, v) != (i < 0x6c)),
        // One-eighth columns and rows 2 to 7.
        0x70..=0x75 => canvas.fill(eighth_w(i - 0x70 + 1), 0, eighth_w(i - 0x70 + 2), h, 255),
        0x76..=0x7b => canvas.fill(0, eighth_h(i - 0x76 + 1), w, eighth_h(i - 0x76 + 2), 255),
        // Pairs of one-eighth edges: left and lower, left and upper, right
        // and upper, right and lower, upper and lower.
        0x7c..=0x80 => {
            let (left, right, upper, lower) = [
                (true, false, false, true),
                (true, false, true, false),
                (false, true, true, false),
                (false, true, false, true),
                (false, false, true, true),
            ][(i - 0x7c) as usize];
            if left {
                canvas.fill(0, 0, eighth_w(1), h, 255);
            }
            if right {
                canvas.fill(w - eighth_w(1), 0, w, h, 255);
            }
            if upper {
                canvas.fill(0, 0, w, eighth_h(1), 255);
            }
            if lower {
                canvas.fill(0, h - eighth_h(1), w, h, 255);
            }
        }
        // Rows 1, 3, 5 and 8.
        0x81 => {
            for row in [0, 2, 4, 7] {
                canvas.fill(0, eighth_h(row), w, eighth_h(row + 1), 255);
            }
        }
        // Upper and right blocks of 2, 3, 5, 6 and 7 eighths.
        0x82..=0x8b => {
            let n = [2, 3, 5, 6, 7][((i - 0x82) % 5) as usize];
            if i < 0x87 {
                canvas.fill(0, 0, w, eighth_h(n), 255);
            } else {
                canvas.fill(w - eighth_w(n), 0, w, h, 255);
            }
        }
        // Half shades, and halves of a shade and a block.
        0x8c => canvas.fill(0, 0, eighth_w(4), h, SHADE),
        0x8d => canvas.fill(w - eighth_w(4), 0, w, h, SHADE),
        0x8e => canvas.fill(0, 0, w, eighth_h(4), SHADE),
        0x8f => canvas.fill(0, h - eighth_h(4), w, h, SHADE),
        0x90 => canvas.fill(0, 0, w, h, SHADE),
        0x91 => {
            canvas.fill(0, 0, w, eighth_h(4), 255);
            canvas.fill(0, eighth_h(4), w, h, SHADE);
        }
        0x92 => {
            canvas.fill(0, 0, w, eighth_h(4), SHADE);
            canvas.fill(0, eighth_h(4), w, h, 255);
        }
        0x94 => {
            canvas.fill(0, 0, eighth_w(4), h, SHADE);
            canvas.fill(eighth_w(4), 0, w, h, 255);
        }
        // Checker boards of 4×8 squares, and 4 horizontal bars.
        0x95..=0x97 => {
            for row in 0..8 {
                for col in 0..4 {
                    let on = match i {
                        0x95 => (row + col) % 2 == 0,
                        0x96 => (row + col) % 2 == 1,
                        _ => row % 2 == 1,
                    };
                    if on {
                        canvas.fill(
                            w * col / 4,
                            eighth_h(row),
                            w * (col + 1) / 4,
                            eighth_h(row + 1),
                            255,
                        );
                    }
                }
            }
        }
        // Four diagonal stripes, parallel to the cell's diagonals so they
        // continue across cells.
        0x98 => canvas.shape(255, |u, v| (u - v).rem_euclid(0.25) < 0.125),
        0x99 => canvas.shape(255, |u, v| (u + v).rem_euclid(0.25) < 0.125),
        0x9a => canvas.shape(255, |u, v| in_quarter(1, u, v) || in_quarter(3, u, v)),
        0x9b => canvas.shape(255, |u, v| in_quarter(0, u, v) || in_quarter(2, u, v)),
        // Shaded triangles: upper left, upper right, lower right, lower left.
        0x9c => canvas.shape(SHADE, |u, v| u + v < 1.0),
        0x9d => canvas.shape(SHADE, |u, v| v < u),
        0x9e => canvas.shape(SHADE, |u, v| u + v > 1.0),
        0x9f => canvas.shape(SHADE, |u, v| v > u),
        // Lines between the middles of the edges, meeting the lines of
        // box-drawing characters next to them. Bits: upper to left 1, upper
        // to right 2, left to lower 4, right to lower 8.
        0xa0..=0xae => {
            let bits = [1, 2, 4, 8, 5, 10, 12, 3, 9, 6, 14, 13, 11, 7, 15][(i - 0xa0) as usize];
            let s = stroke as f32;
            let mx = band_start(stroke, w) as f32 + s / 2.0;
            let my = band_start(stroke, h) as f32 + s / 2.0;
            let (up, down) = ((mx, 0.0), (mx, h as f32));
            let (left, right) = ((0.0, my), (w as f32, my));
            let segments = [(up, left), (up, right), (left, down), (right, down)];
            canvas.stroke(s, |x, y| {
                segments
                    .iter()
                    .enumerate()
                    .filter(|(bit, _)| bits & (1 << bit) != 0)
                    .map(|(_, &(a, b))| segment_distance(x, y, a, b))
                    .fold(f32::INFINITY, f32::min)
            });
        }
        // A horizontal line crossed by a short vertical stroke.
        0xaf => {
            draw_arms(canvas, stroke, [0, 0, 1, 1]);
            let x = band_start(stroke, w);
            canvas.fill(x, h / 3, x + stroke, h - h / 3, 255);
        }
        // Light diagonals between corners, edge middles and the center,
        // as points numbered across then down a 3×3 grid.
        0xd0..=0xdf => {
            let points: &[usize] = [
                &[5, 6][..],
                &[2, 3],
                &[0, 5],
                &[3, 8],
                &[0, 7],
                &[1, 8],
                &[2, 7],
                &[1, 6],
                &[0, 4, 2],
                &[2, 4, 8],
                &[6, 4, 8],
                &[0, 4, 6],
                &[0, 7, 2],
                &[2, 3, 8],
                &[6, 1, 8],
                &[0, 5, 6],
            ][(i - 0xd0) as usize];
            draw_polyline(canvas, stroke, points, (0.0, 0.0));
        }
        // Half circles centered on the top, right, bottom or left edge, so
        // two cells make a circle a cell wide: white, then black.
        0xe0..=0xe3 | 0xe8..=0xeb => {
            let (w, h) = (w as f32, h as f32);
            let center = [(w / 2.0, 0.0), (w, h / 2.0), (w / 2.0, h), (0.0, h / 2.0)];
            draw_circles(
                canvas,
                stroke,
                &[center[(i % 4) as usize]],
                w / 2.0,
                i >= 0xe8,
            );
        }
        // Black quarter circles centered on the top right, bottom left,
        // bottom right or top left corner: four make a circle a cell wide.
        0xec..=0xef => {
            let (w, h) = (w as f32, h as f32);
            let center = [(w, 0.0), (0.0, h), (w, h), (0.0, 0.0)];
            draw_circles(
                canvas,
                stroke,
                &[center[(i - 0xec) as usize]],
                w / 2.0,
                true,
            );
        }
        _ => return false,
    }
    true
}

/// The first and last bitmap rows with a pixel of at least `threshold`
/// coverage.
fn ink_rows(data: &[u8], width: u32, threshold: u8) -> Option<(u32, u32)> {
    let mut rows = data
        .chunks(width as usize)
        .enumerate()
        .filter(|(_, row)| row.iter().any(|&c| c >= threshold))
        .map(|(y, _)| y as u32);
    let first = rows.next()?;
    Some((first, rows.next_back().unwrap_or(first)))
}

/// Characters in the Private Use Areas, where Nerd Fonts put their icons
/// and powerline symbols.
fn is_private_use(c: char) -> bool {
    matches!(c,
        '\u{E000}'..='\u{F8FF}' | '\u{F0000}'..='\u{FFFFD}' | '\u{100000}'..='\u{10FFFD}')
}

/// Icons in the Private Use Areas, as used by Nerd Fonts, except powerline
/// separators (U+E0A0–U+E0D7), which must keep their position to line up
/// with the cell backgrounds next to them.
#[must_use]
pub fn is_icon(c: char) -> bool {
    matches!(c,
        '\u{E000}'..='\u{E09F}'
        | '\u{E0D8}'..='\u{F8FF}'
        | '\u{F0000}'..='\u{FFFFD}'
        | '\u{100000}'..='\u{10FFFD}')
}

/// Maps a font file into memory for the rest of the process. Unlike
/// reading it, only the parts in use take memory, and the kernel can share
/// and reclaim them; that matters for fallback fonts such as Noto CJK,
/// which are tens of megabytes. Mappings are never unmapped, as faces keep
/// them, so a file gets one mapping however often the config is reloaded.
fn map_file(path: &Path) -> io::Result<&'static [u8]> {
    use std::os::unix::fs::MetadataExt;
    // By device and inode.
    type Mappings = HashMap<(u64, u64), &'static [u8]>;
    static MAPPINGS: Mutex<Option<Mappings>> = Mutex::new(None);
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    // By file, not by name: an update replaces the file under the same name.
    let key = (metadata.dev(), metadata.ino());
    // A panic while the lock was held may have left the map half updated.
    let mut mappings = MAPPINGS
        .lock()
        .map_err(|_| io::Error::other("the font mappings lock is poisoned"))?;
    let mappings = mappings.get_or_insert_default();
    if let Some(&data) = mappings.get(&key) {
        return Ok(data);
    }
    let data = map_new_file(&file, metadata.len())?;
    mappings.insert(key, data);
    Ok(data)
}

fn map_new_file(file: &File, len: u64) -> io::Result<&'static [u8]> {
    use std::os::fd::AsRawFd;
    let len = usize::try_from(len).map_err(io::Error::other)?;
    if len == 0 {
        return Err(io::Error::other("empty file"));
    }
    // SAFETY: a private read-only mapping of an open file, which stays valid
    // after the descriptor is closed. Font files are not modified in place
    // (package updates replace them), as FreeType also assumes when it maps
    // them.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            file.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the mapping is `len` readable bytes and is never unmapped.
    Ok(unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) })
}

/// A variation axis of a variable font.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Axis {
    tag: [u8; 4],
    min: f32,
    max: f32,
}

/// The axis coordinates of named instance `instance` (counted from 0) of
/// face `index` in `data`, from its `fvar` table.
fn named_instance(data: &[u8], index: u32, instance: u32) -> Option<Vec<([u8; 4], f32)>> {
    let face = ttf_parser::RawFace::parse(data, index).ok()?;
    instance_coordinates(face.table(ttf_parser::Tag::from_bytes(b"fvar"))?, instance)
}

/// The axis coordinates of named instance `instance` in an `fvar` table:
/// a header, the axis records, then the instance records, each a subfamily
/// name id, flags and a 16.16 fixed-point coordinate per axis.
fn instance_coordinates(fvar: &[u8], instance: u32) -> Option<Vec<([u8; 4], f32)>> {
    let u16_at = |at: usize| Some(u16::from_be_bytes(fvar.get(at..at + 2)?.try_into().ok()?));
    let axes_offset = usize::from(u16_at(4)?);
    let axis_count = usize::from(u16_at(8)?);
    let axis_size = usize::from(u16_at(10)?);
    let instance_count = u32::from(u16_at(12)?);
    let instance_size = usize::from(u16_at(14)?);
    if instance >= instance_count || axis_size < 20 || instance_size < 4 + 4 * axis_count {
        return None;
    }
    let instances = axes_offset + axis_count * axis_size;
    let record = instances + instance as usize * instance_size;
    (0..axis_count)
        .map(|i| {
            let tag = fvar
                .get(axes_offset + i * axis_size..)?
                .get(..4)?
                .try_into()
                .ok()?;
            let at = record + 4 + 4 * i;
            let fixed = i32::from_be_bytes(fvar.get(at..at + 4)?.try_into().ok()?);
            Some((tag, fixed as f32 / 65536.0))
        })
        .collect()
}

/// The variation coordinates to set for `style`: those of the named
/// instance fontconfig picked, then the weight and slant `style` needs
/// where the instance doesn't give them. Without an instance, a variable
/// font starts at an arbitrary one, often the lightest.
fn variation_settings(
    axes: &[Axis],
    instance: &[([u8; 4], f32)],
    style: Style,
) -> Vec<([u8; 4], f32)> {
    let axis = |tag: &[u8; 4]| axes.iter().find(|a| &a.tag == tag);
    let given = |tag: &[u8; 4]| instance.iter().find(|(t, _)| t == tag).map(|&(_, v)| v);
    let mut settings: Vec<([u8; 4], f32)> = instance
        .iter()
        .filter(|(tag, _)| axis(tag).is_some())
        .copied()
        .collect();
    let mut set = |tag: [u8; 4], value: f32| {
        settings.retain(|(t, _)| *t != tag);
        settings.push((tag, value));
    };
    let bold = matches!(style, Style::Bold | Style::BoldItalic);
    let italic = matches!(style, Style::Italic | Style::BoldItalic);
    if let Some(wght) = axis(b"wght") {
        match given(b"wght") {
            Some(w) if !bold || w >= 600.0 => {}
            _ => {
                let weight: f32 = if bold { 700.0 } else { 400.0 };
                set(*b"wght", weight.clamp(wght.min, wght.max));
            }
        }
    }
    let slanted =
        given(b"ital").is_some_and(|v| v > 0.0) || given(b"slnt").is_some_and(|v| v != 0.0);
    if italic && !slanted {
        // An italic axis, or else the most a slant axis leans (negative
        // angles lean right).
        if let Some(ital) = axis(b"ital") {
            set(*b"ital", ital.max);
        } else if let Some(slnt) = axis(b"slnt") {
            set(*b"slnt", slnt.min);
        }
    }
    settings
}

fn has_glyph(face: &FontRef, c: char) -> bool {
    face.glyph_id(c).0 != 0
}

/// The ab_glyph scale for a size of `px` pixels per em. ab_glyph scales by
/// the ascent-to-descent height instead of the em size.
fn px_scale(face: &FontRef, px: f32) -> PxScale {
    match face.units_per_em() {
        Some(units) if units > 0.0 => PxScale::from(px * face.height_unscaled() / units),
        _ => PxScale::from(px),
    }
}

/// Converts a size in points to pixels at the given scale (96 DPI).
#[must_use]
pub fn points_to_px(points: f32, scale: f32) -> f32 {
    points * 96.0 / 72.0 * scale
}

/// Held by the tests that call `Fontconfig::current`, which must not run
/// on two threads at once.
#[cfg(test)]
pub(crate) fn lock_fontconfig() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .expect("a test holding the Fontconfig lock panicked")
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use super::*;

    fn bitmap(width: u32, rows: &[&[u8]], left: i32, top: i32) -> Glyph {
        Glyph {
            width,
            height: rows.len() as u32,
            left,
            top,
            data: rows.concat(),
            color: false,
        }
    }

    #[test]
    fn emboldening_widens_strokes_to_the_right() {
        let glyph = bitmap(3, &[&[0, 255, 0], &[100, 0, 0]], 2, 5);
        let bold = embolden(&glyph, 1);
        assert_eq!((bold.width, bold.height, bold.left, bold.top), (4, 2, 2, 5));
        assert_eq!(bold.data, [0, 255, 255, 0, 100, 100, 0, 0]);
        let bolder = embolden(&bitmap(2, &[&[0, 9]], 0, 0), 2);
        assert_eq!(
            (bolder.width, bolder.data.as_slice()),
            (4, [0, 9, 9, 9].as_slice())
        );
    }

    #[test]
    fn slanting_shifts_rows_by_their_height_above_the_baseline() {
        // Two rows ending at the baseline (row 10): the top one is 1.5 rows
        // above it at its middle, the bottom one 0.5.
        let glyph = bitmap(1, &[&[200], &[200]], 0, 8);
        let slanted = oblique(&glyph, 10, 0.5);
        // Shifts of 0.75 and 0.25 pixel, split between two columns.
        assert_eq!((slanted.width, slanted.left, slanted.top), (2, 0, 8));
        assert_eq!(slanted.data, [50, 150, 150, 50]);
        // Below the baseline, rows lean left.
        let below = oblique(&bitmap(1, &[&[200]], 0, 10), 10, 0.5);
        assert_eq!((below.width, below.left), (2, -1));
        assert_eq!(below.data, [50, 150]);
        // Whole-pixel shifts (3 and 1) move rows without blurring them.
        let whole = oblique(&bitmap(2, &[&[10, 20], &[30, 40]], 0, 0), 2, 2.0);
        assert_eq!((whole.width, whole.left), (4, 1));
        assert_eq!(whole.data, [0, 0, 10, 20, 30, 40, 0, 0]);
    }

    /// An `fvar` table with `wght` (100–900) and `slnt` (-15–0) axes and
    /// two instances: (400, 0) and (700, -15).
    fn fvar() -> Vec<u8> {
        let mut t: Vec<u8> = Vec::new();
        for v in [1u16, 0, 16, 2, 2, 20, 2, 12] {
            t.extend(v.to_be_bytes());
        }
        let fixed = |v: f32| ((v * 65536.0) as i32).to_be_bytes();
        for (tag, min, def, max) in [(b"wght", 100.0, 400.0, 900.0), (b"slnt", -15.0, 0.0, 0.0)] {
            t.extend(tag);
            for v in [min, def, max] {
                t.extend(fixed(v));
            }
            t.extend([0u8; 4]);
        }
        for (wght, slnt) in [(400.0, 0.0), (700.0, -15.0)] {
            t.extend([0u8; 4]);
            t.extend(fixed(wght));
            t.extend(fixed(slnt));
        }
        t
    }

    #[test]
    fn reads_named_instances() {
        let fvar = fvar();
        assert_eq!(
            instance_coordinates(&fvar, 1),
            Some(vec![(*b"wght", 700.0), (*b"slnt", -15.0)])
        );
        assert_eq!(
            instance_coordinates(&fvar, 0),
            Some(vec![(*b"wght", 400.0), (*b"slnt", 0.0)])
        );
        assert_eq!(instance_coordinates(&fvar, 2), None);
        assert_eq!(instance_coordinates(&fvar[..40], 1), None);
    }

    const WGHT: Axis = Axis {
        tag: *b"wght",
        min: 100.0,
        max: 900.0,
    };
    const SLNT: Axis = Axis {
        tag: *b"slnt",
        min: -15.0,
        max: 0.0,
    };
    const ITAL: Axis = Axis {
        tag: *b"ital",
        min: 0.0,
        max: 1.0,
    };

    #[test]
    fn styles_set_weight_and_slant_the_instance_lacks() {
        // Without an instance: the weight, and the slant for italics.
        assert_eq!(
            variation_settings(&[WGHT, SLNT], &[], Style::Regular),
            [(*b"wght", 400.0)]
        );
        assert_eq!(
            variation_settings(&[WGHT, SLNT], &[], Style::BoldItalic),
            [(*b"wght", 700.0), (*b"slnt", -15.0)]
        );
        // An italic axis wins over slant.
        assert_eq!(
            variation_settings(&[SLNT, ITAL], &[], Style::Italic),
            [(*b"ital", 1.0)]
        );
        // The instance fontconfig picked is kept when it fits the style.
        let instance = [(*b"wght", 650.0), (*b"slnt", -10.0)];
        assert_eq!(
            variation_settings(&[WGHT, SLNT], &instance, Style::BoldItalic),
            instance
        );
        // An upright instance for an italic, or a light one for a bold.
        let regular = [(*b"wght", 400.0), (*b"slnt", 0.0)];
        assert_eq!(
            variation_settings(&[WGHT, SLNT], &regular, Style::BoldItalic),
            [(*b"wght", 700.0), (*b"slnt", -15.0)]
        );
        // Static fonts and axes the font lacks are left alone.
        assert_eq!(variation_settings(&[], &[], Style::BoldItalic), []);
        assert_eq!(
            variation_settings(&[WGHT], &[(*b"wdth", 75.0)], Style::Regular),
            [(*b"wght", 400.0)]
        );
    }

    #[test]
    fn vs15_asks_for_the_text_form_in_a_cluster() {
        let _lock = lock_fontconfig();
        let Ok(mut fonts) = Fonts::try_new("monospace", &[], 16.0, /* ligatures= */ false) else {
            return;
        };
        let glyph =
            fonts.rasterize_cluster("\u{231a}\u{fe0e}", Style::Regular, /* wide= */ true);
        assert!(glyph.is_none_or(|g| !g.color));
    }

    #[test]
    fn an_inkless_spacing_character_in_a_cluster_takes_its_cell() {
        let _lock = lock_fontconfig();
        let Ok(mut fonts) = Fonts::try_new("monospace", &[], 16.0, /* ligatures= */ false) else {
            return;
        };
        let cell = fonts.metrics.width as i32;
        let alone = fonts.rasterize('b', Style::Regular, /* wide= */ false);
        let cluster = fonts.rasterize_cluster("a\u{a0}b", Style::Regular, /* wide= */ false);
        let (Some(alone), Some(cluster)) = (alone, cluster) else {
            return;
        };
        // `b` is in the third cell, past the no-break space.
        assert_eq!(
            cluster.left + cluster.width as i32,
            2 * cell + alone.left + alone.width as i32
        );
    }

    #[test]
    fn marks_are_not_combined_with_a_color_glyph() {
        let _lock = lock_fontconfig();
        let Ok(mut fonts) = Fonts::try_new("monospace", &[], 16.0, /* ligatures= */ false) else {
            return;
        };
        // A color bitmap has four bytes per pixel, which must stay intact.
        if let Some(glyph) =
            fonts.rasterize_cluster("\u{1f600}\u{301}", Style::Regular, /* wide= */ true)
        {
            let bytes = if glyph.color { 4 } else { 1 };
            assert_eq!(
                glyph.data.len(),
                (glyph.width * glyph.height * bytes) as usize
            );
        }
    }

    #[test]
    fn style_selection() {
        assert_eq!(Style::new(false, false), Style::Regular);
        assert_eq!(Style::new(true, true), Style::BoldItalic);
        assert_eq!(Style::BoldItalic as usize, 3);
    }

    #[test]
    fn cell_metrics_from_line_metrics() {
        let m = CellMetrics::new(8.4, 12.0, -3.0, 1.0);
        assert_eq!(m.width, 8);
        assert_eq!(m.height, 16);
        assert_eq!(m.baseline, 13);
        assert_eq!(m.stroke, 1);
        assert!(m.underline < m.height);
    }

    #[test]
    fn degenerate_metrics_stay_positive() {
        let m = CellMetrics::new(0.0, 0.0, 0.0, 0.0);
        assert_eq!((m.width, m.height), (1, 1));
        assert!(m.underline < m.height);
    }

    #[test]
    fn points_conversion() {
        assert_eq!(points_to_px(12.0, 1.0), 16.0);
        assert_eq!(points_to_px(12.0, 2.0), 32.0);
    }

    fn coverage(glyph: &Glyph, x: u32, y: u32) -> u8 {
        glyph.data[(y * glyph.width + x) as usize]
    }

    #[test]
    fn box_lines_reach_cell_edges() {
        let m = CellMetrics::new(8.0, 13.0, -3.0, 1.0);
        let (w, h) = (m.width, m.height);
        let horizontal = box_glyph('─', m).unwrap();
        assert_eq!((horizontal.width, horizontal.height), (w, h));
        let mid = (0..h).find(|&y| coverage(&horizontal, 0, y) > 0).unwrap();
        assert!((0..w).all(|x| coverage(&horizontal, x, mid) == 255));
        assert_eq!(coverage(&horizontal, 0, 0), 0);

        let vertical = box_glyph('│', m).unwrap();
        let mid = (0..w).find(|&x| coverage(&vertical, x, 0) > 0).unwrap();
        assert!((0..h).all(|y| coverage(&vertical, mid, y) == 255));

        // A corner covers the center and reaches only its two edges.
        let corner = box_glyph('┌', m).unwrap();
        assert!((0..h).any(|y| coverage(&corner, w - 1, y) > 0));
        assert!((0..w).any(|x| coverage(&corner, x, h - 1) > 0));
        assert!((0..h).all(|y| coverage(&corner, 0, y) == 0));
        assert!((0..w).all(|x| coverage(&corner, x, 0) == 0));
    }

    #[test]
    fn whole_box_drawing_range_is_drawn() {
        let m = CellMetrics::new(10.0, 16.0, -5.0, 0.0);
        for c in '\u{2500}'..='\u{259F}' {
            let glyph = box_glyph(c, m).unwrap_or_else(|| panic!("{c} not drawn"));
            assert!(glyph.data.iter().any(|&p| p > 0), "{c} is blank");
        }
    }

    /// Ink in a column (or row, when `row`) of a glyph, as indices.
    fn ink(glyph: &Glyph, index: u32, row: bool) -> Vec<u32> {
        let (len, cov): (u32, Box<dyn Fn(u32) -> u8>) = if row {
            (glyph.width, Box::new(|x| coverage(glyph, x, index)))
        } else {
            (glyph.height, Box::new(|y| coverage(glyph, index, y)))
        };
        (0..len).filter(|&i| cov(i) > 127).collect()
    }

    #[test]
    fn double_lines_join() {
        let m = CellMetrics::new(10.0, 16.0, -5.0, 0.0);
        let (w, h) = (m.width, m.height);
        // ═ is two lines across the cell; ║ two lines down it.
        let horizontal = ink(&box_glyph('═', m).unwrap(), 0, /* row= */ false);
        assert_eq!(horizontal.len(), 2);
        assert_eq!(
            horizontal,
            ink(&box_glyph('═', m).unwrap(), w - 1, /* row= */ false)
        );
        let vertical = ink(&box_glyph('║', m).unwrap(), 0, /* row= */ true);
        assert_eq!(vertical.len(), 2);
        // Each corner and tee continues them at its edges.
        for c in ['╔', '╦', '╬', '╠', '╚'] {
            let glyph = box_glyph(c, m).unwrap();
            assert_eq!(ink(&glyph, w - 1, /* row= */ false), horizontal, "{c}");
        }
        for c in ['╔', '╦', '╬', '╣', '╗'] {
            let glyph = box_glyph(c, m).unwrap();
            assert_eq!(ink(&glyph, h - 1, /* row= */ true), vertical, "{c}");
        }
        // The outer lines of ╔ meet; the inner ones turn a corner inside.
        let corner = box_glyph('╔', m).unwrap();
        assert_eq!(coverage(&corner, vertical[0], horizontal[0]), 255);
        assert_eq!(coverage(&corner, vertical[1], horizontal[0] + 1), 0);
        assert_eq!(coverage(&corner, vertical[1], horizontal[1]), 255);
    }

    #[test]
    fn single_line_stops_at_a_double_tee() {
        let m = CellMetrics::new(10.0, 16.0, -5.0, 0.0);
        let lines = ink(&box_glyph('═', m).unwrap(), 0, /* row= */ false);
        let middle = ink(&box_glyph('│', m).unwrap(), 0, /* row= */ true)[0];
        // ╤ reaches only the lower line; ╪ crosses both, and so does ╒,
        // which turns into the upper one.
        let tee = box_glyph('╤', m).unwrap();
        assert_eq!(coverage(&tee, middle, lines[0] + 1), 0);
        for c in ['╪', '╒'] {
            let glyph = box_glyph(c, m).unwrap();
            assert_eq!(coverage(&glyph, middle, lines[0] + 1), 255, "{c}");
        }
    }

    #[test]
    fn arcs_meet_straight_lines() {
        for m in [
            CellMetrics::new(10.0, 16.0, -5.0, 0.0),
            CellMetrics::new(11.0, 24.0, -8.0, 0.0),
        ] {
            let (w, h) = (m.width, m.height);
            let row = ink(&box_glyph('─', m).unwrap(), 0, /* row= */ false);
            let column = ink(&box_glyph('│', m).unwrap(), 0, /* row= */ true);
            for (c, x, y) in [
                ('╭', w - 1, h - 1),
                ('╮', 0, h - 1),
                ('╯', 0, 0),
                ('╰', w - 1, 0),
            ] {
                let arc = box_glyph(c, m).unwrap();
                assert_eq!(ink(&arc, x, /* row= */ false), row, "{c} at its side edge");
                assert_eq!(ink(&arc, y, /* row= */ true), column, "{c} at its end edge");
            }
        }
    }

    #[test]
    fn braille_dots_are_evenly_spaced() {
        let m = CellMetrics::new(10.0, 16.0, -5.0, 0.0);
        let (w, h) = (m.width, m.height);
        assert!(box_glyph('\u{2800}', m).is_none());
        // Dot 1 alone is in the top left quarter.
        let one = box_glyph('⠁', m).unwrap();
        let first_ink = one.data.iter().position(|&p| p > 0).unwrap() as u32;
        assert!(first_ink % w < w / 2 && first_ink / w < h / 4);
        // All eight dots: the gaps between them, including those to the
        // next cell over, are equal (within a pixel of rounding).
        let full = box_glyph('⣿', m).unwrap();
        let starts = |ink: Vec<u32>, size: u32| {
            let mut starts: Vec<u32> = ink
                .iter()
                .copied()
                .filter(|&i| i == 0 || !ink.contains(&(i - 1)))
                .collect();
            starts.push(starts[0] + size);
            starts.windows(2).map(|p| p[1] - p[0]).collect::<Vec<_>>()
        };
        let corner = full.data.iter().position(|&p| p > 0).unwrap() as u32;
        let row = ink(&full, corner / w, /* row= */ true);
        let column = ink(&full, corner % w, /* row= */ false);
        for (pitches, cells) in [(starts(row, w), 2), (starts(column, h), 4)] {
            assert_eq!(pitches.len(), cells, "{pitches:?}");
            let (lo, hi) = (pitches.iter().min().unwrap(), pitches.iter().max().unwrap());
            assert!(hi - lo <= 1, "{pitches:?}");
        }
    }

    #[test]
    fn legacy_computing_symbols() {
        let m = CellMetrics::new(10.0, 16.0, -5.0, 0.0);
        let (w, h) = (m.width, m.height);
        let ranges = [
            '\u{1FB00}'..='\u{1FBAF}',
            '\u{1FBD0}'..='\u{1FBE3}',
            '\u{1FBE8}'..='\u{1FBEF}',
            '\u{1CC30}'..='\u{1CC3F}',
            '\u{1CE00}'..='\u{1CE01}',
            '\u{1CC1F}'..='\u{1CC20}',
            '\u{1CE09}'..='\u{1CE0A}',
        ];
        for c in ranges.into_iter().flatten() {
            if c == '\u{1FB93}' {
                continue; // unassigned
            }
            let glyph = box_glyph(c, m).unwrap_or_else(|| panic!("{c} not drawn"));
            assert!(glyph.data.iter().any(|&p| p > 0), "{c} is blank");
        }

        // Sextant 1 is the upper left cell of the 2×3 grid; sextant
        // 2-3-4-5-6 everything else.
        let one = box_glyph('🬀', m).unwrap();
        assert_eq!(coverage(&one, 0, 0), 255);
        assert_eq!(coverage(&one, w - 1, 0), 0);
        assert_eq!(coverage(&one, 0, h / 2), 0);
        let most = box_glyph('🬻', m).unwrap();
        assert_eq!(coverage(&most, 0, 0), 0);
        assert!(
            [(w - 1, 0), (0, h / 2), (w - 1, h - 1), (0, h - 1)]
                .iter()
                .all(|&(x, y)| coverage(&most, x, y) == 255)
        );

        // Each smooth mosaic fills its corner and leaves the opposite one.
        for (i, &[.., cx, cy]) in MOSAICS.iter().enumerate() {
            let c = char::from_u32(0x1fb3c + i as u32).unwrap();
            let glyph = box_glyph(c, m).unwrap();
            let (x, y) = (
                if cx == 0 { 0 } else { w - 1 },
                if cy == 0 { 0 } else { h - 1 },
            );
            assert_eq!(coverage(&glyph, x, y), 255, "{c} corner");
            assert_eq!(coverage(&glyph, w - 1 - x, h - 1 - y), 0, "{c} opposite");
        }

        // Black triangles are halves of the cell: ◢ and ◤ split it along
        // the same diagonal.
        let (lower, upper) = (box_glyph('◢', m).unwrap(), box_glyph('◤', m).unwrap());
        assert_eq!(
            (coverage(&lower, w - 1, h - 1), coverage(&lower, 0, 0)),
            (255, 0)
        );
        assert!(
            lower
                .data
                .iter()
                .zip(&upper.data)
                .all(|(&p, &q)| p.max(q) > 0)
        );

        // The checker boards are each other's inverse.
        let (a, b) = (box_glyph('🮕', m).unwrap(), box_glyph('🮖', m).unwrap());
        assert!(a.data.iter().zip(&b.data).all(|(p, q)| p ^ q == 255));
    }

    #[test]
    fn dashes_and_quadrants() {
        let m = CellMetrics::new(12.0, 16.0, -5.0, 0.0);
        let row = ink(&box_glyph('─', m).unwrap(), 0, /* row= */ false)[0];
        let dashes = |c| {
            let glyph = box_glyph(c, m).unwrap();
            let ink = ink(&glyph, row, /* row= */ true);
            ink.windows(2).filter(|p| p[1] != p[0] + 1).count() + 1
        };
        assert_eq!((dashes('╌'), dashes('┄'), dashes('┈')), (2, 3, 4));

        let quadrants = box_glyph('▚', m).unwrap();
        let (w, h) = (m.width, m.height);
        assert_eq!(coverage(&quadrants, 0, 0), 255);
        assert_eq!(coverage(&quadrants, w - 1, 0), 0);
        assert_eq!(coverage(&quadrants, 0, h - 1), 0);
        assert_eq!(coverage(&quadrants, w - 1, h - 1), 255);
    }

    fn columns_with_ink(glyph: &Glyph) -> Vec<u32> {
        (0..glyph.width)
            .filter(|&x| (0..glyph.height).any(|y| coverage(glyph, x, y) > 0))
            .collect()
    }

    #[test]
    fn underlines_fit_in_the_cell() {
        let m = CellMetrics::new(9.0, 17.0, -5.0, 0.0);
        // A cell shorter than a double underline.
        let tiny = CellMetrics {
            width: 3,
            height: 4,
            baseline: 3,
            underline: 3,
            stroke: 2,
        };
        use Underline::*;
        for m in [m, tiny] {
            for style in [Single, Double, Curly, Dotted, Dashed] {
                for cells in [1, 2] {
                    let g = underline_glyph(style, m, cells).unwrap();
                    assert_eq!(g.width, m.width * cells, "{style:?}");
                    assert!(
                        g.top >= 0 && g.top as u32 + g.height <= m.height,
                        "{style:?} {g:?}"
                    );
                    assert!(g.data.iter().any(|&c| c > 0), "{style:?}");
                }
            }
        }
        assert!(underline_glyph(None, m, 1).is_none());
    }

    #[test]
    fn solid_underlines_cover_every_column() {
        let m = CellMetrics::new(9.0, 17.0, -5.0, 0.0);
        for style in [Underline::Single, Underline::Double, Underline::Curly] {
            let g = underline_glyph(style, m, 2).unwrap();
            assert_eq!(columns_with_ink(&g).len() as u32, g.width, "{style:?}");
        }
        let double = underline_glyph(Underline::Double, m, 1).unwrap();
        let rows: Vec<_> = (0..double.height)
            .map(|y| coverage(&double, 0, y))
            .collect();
        assert_eq!(rows, [255, 0, 255]);
    }

    #[test]
    fn broken_underlines_have_gaps_and_repeat_per_cell() {
        let m = CellMetrics::new(12.0, 17.0, -5.0, 0.0);
        for style in [Underline::Dotted, Underline::Dashed] {
            let one = underline_glyph(style, m, 1).unwrap();
            let two = underline_glyph(style, m, 2).unwrap();
            let inked = columns_with_ink(&one);
            assert!(
                !inked.is_empty() && (inked.len() as u32) < one.width,
                "{style:?}"
            );
            // The second cell repeats the first.
            let shifted: Vec<_> = columns_with_ink(&two)
                .into_iter()
                .filter(|&x| x >= m.width)
                .map(|x| x - m.width)
                .collect();
            assert_eq!(shifted, inked, "{style:?}");
        }
    }

    #[test]
    fn curly_wave_joins_across_cells() {
        let m = CellMetrics::new(10.0, 18.0, -4.0, 0.0);
        let g = underline_glyph(Underline::Curly, m, 2).unwrap();
        let column = |x: u32| {
            (0..g.height)
                .map(|y| coverage(&g, x, y))
                .collect::<Vec<_>>()
        };
        // Same phase at the start of each cell, and it actually waves.
        assert_eq!(column(0), column(m.width));
        assert_ne!(column(0), column(m.width / 2));
    }

    #[test]
    fn ink_rows_ignore_faint_pixels() {
        let data = [0, 0, 10, 0, 200, 0, 90, 90, 20, 0, 0, 0];
        assert_eq!(ink_rows(&data, 3, 64), Some((1, 2)));
        assert_eq!(ink_rows(&[0; 6], 3, 64), None);
    }

    #[test]
    fn icon_ranges() {
        assert!(is_icon('\u{F43A}')); // nf-oct-clock
        assert!(is_icon('\u{E7A8}')); // nf-dev-rust
        assert!(is_icon('\u{F08C7}')); // nf-md-arch
        assert!(!is_icon('\u{E0B0}')); // powerline arrow
        assert!(!is_icon('\u{E0B6}')); // powerline round cap
        // Powerline separators and icons are never shrunk to fit the cell.
        assert!(is_private_use('\u{E0B0}'));
        assert!(is_private_use('\u{F43A}'));
        assert!(!is_private_use('☺'));
        assert!(!is_icon('A'));
        assert!(!is_icon('中'));
    }

    #[test]
    fn block_elements() {
        let m = CellMetrics::new(8.0, 12.0, -4.0, 0.0);
        let full = box_glyph('█', m).unwrap();
        assert!(full.data.iter().all(|&c| c == 255));
        let upper = box_glyph('▀', m).unwrap();
        assert_eq!(coverage(&upper, 0, 0), 255);
        assert_eq!(coverage(&upper, 0, m.height - 1), 0);
        let lower = box_glyph('▄', m).unwrap();
        assert_eq!(coverage(&lower, 0, 0), 0);
        assert_eq!(coverage(&lower, 0, m.height - 1), 255);
        let left = box_glyph('▌', m).unwrap();
        assert_eq!(coverage(&left, 0, 0), 255);
        assert_eq!(coverage(&left, m.width - 1, 0), 0);
        assert_eq!(box_glyph('▒', m).unwrap().data[0], 128);
        assert!(box_glyph('a', m).is_none());
    }

    #[test]
    fn overlay_unites_bitmaps() {
        let a = Glyph {
            width: 2,
            height: 1,
            left: 0,
            top: 5,
            data: vec![10, 20],
            color: false,
        };
        let b = Glyph {
            width: 1,
            height: 2,
            left: 1,
            top: 3,
            data: vec![30, 40],
            color: false,
        };
        let c = overlay(&a, &b);
        assert_eq!((c.left, c.top, c.width, c.height), (0, 3, 2, 3));
        assert_eq!(c.data, [0, 30, 0, 40, 10, 20]);
    }

    /// Needs fonts installed; skipped (passes) where none are available.
    #[test]
    fn windows_share_the_fontconfig_configuration() {
        let _lock = lock_fontconfig();
        let (Ok(a), Ok(b)) = (
            Fonts::try_new("monospace", &[], 16.0, /* ligatures= */ false),
            Fonts::try_new("monospace", &[], 20.0, /* ligatures= */ false),
        ) else {
            eprintln!("no system fonts, skipping");
            return;
        };
        assert_eq!(a.fontconfig.0, b.fontconfig.0);
    }

    /// Needs fonts installed; skipped (passes) where none are available,
    /// such as the Nix build sandbox.
    #[test]
    fn loads_system_monospace() {
        let _lock = lock_fontconfig();
        let Ok(mut fonts) = Fonts::try_new("monospace", &[], 16.0, /* ligatures= */ false) else {
            eprintln!("no system fonts, skipping");
            return;
        };
        let m = fonts.metrics;
        assert!(m.width > 0 && m.height > m.width);
        let glyph = fonts
            .rasterize('A', Style::Regular, /* wide= */ false)
            .expect("glyph for A");
        assert_eq!(glyph.data.len(), (glyph.width * glyph.height) as usize);
        assert!(glyph.top >= 0);
        assert!(
            fonts
                .rasterize(' ', Style::Regular, /* wide= */ false)
                .is_none()
        );

        // In a two-cell slot, a narrow glyph is enlarged and centered.
        let wide = fonts
            .rasterize('A', Style::Regular, /* wide= */ true)
            .expect("wide glyph for A");
        assert!(wide.height > glyph.height);
        assert!(wide.height <= m.height);
        let right_gap = 2 * m.width as i32 - (wide.left + wide.width as i32);
        assert!((wide.left - right_gap).abs() <= 1);

        // Icons, when some installed font has them, are centered vertically.
        if let Some(icon) = fonts.rasterize('\u{F43A}', Style::Regular, /* wide= */ false) {
            let (first, last) = ink_rows(&icon.data, icon.width, 64).unwrap();
            let top_gap = icon.top + first as i32;
            let bottom_gap = m.height as i32 - (icon.top + last as i32 + 1);
            assert!(
                (top_gap - bottom_gap).abs() <= 1,
                "{top_gap} vs {bottom_gap}"
            );
        }

        // Icons never stick out of their slot, one cell or two, and are
        // centered across it.
        for c in ['\u{F08C7}', '\u{F43A}', '\u{E7A8}'] {
            for (wide, cells) in [(false, 1), (true, 2)] {
                let Some(icon) = fonts.rasterize(c, Style::Regular, wide) else {
                    continue;
                };
                let slot = cells * m.width as i32;
                let right_gap = slot - (icon.left + icon.width as i32);
                assert!(icon.left >= -1 && right_gap >= -1, "{c:?} {wide}");
                assert!((icon.left - right_gap).abs() <= 1, "{c:?} {wide}");
                assert!(icon.height <= m.height, "{c:?} {wide}");
            }
        }

        // Thai ส + ำ is one cluster over two cells: ส keeps its size and
        // ำ, a spacing vowel, is drawn in the second cell.
        let base = fonts.rasterize('ส', Style::Regular, /* wide= */ false);
        let vowel = fonts.rasterize('ำ', Style::Regular, /* wide= */ false);
        let cluster = fonts.rasterize_cluster("สำ", Style::Regular, /* wide= */ true);
        if let (Some(base), Some(vowel), Some(cluster)) = (base, vowel, cluster) {
            let top = base.top.min(vowel.top);
            let bottom = (base.top + base.height as i32).max(vowel.top + vowel.height as i32);
            assert_eq!(
                (cluster.top, cluster.top + cluster.height as i32),
                (top, bottom)
            );
            assert!(cluster.left + cluster.width as i32 > m.width as i32);
        }

        // Symbols, often from a fallback font, stay inside their cell.
        for c in ['☺', '♀', '♥'] {
            if let Some(glyph) = fonts.rasterize(c, Style::Regular, /* wide= */ false) {
                // A pixel of overhang is allowed on either side.
                assert!(glyph.left >= -1, "{c}");
                assert!(glyph.left + glyph.width as i32 <= m.width as i32 + 1, "{c}");
                assert!(glyph.top >= 0, "{c}");
                assert!(glyph.top + glyph.height as i32 <= m.height as i32, "{c}");
            }
        }

        fonts.set_size(32.0);
        assert!(fonts.metrics.height > m.height);
    }

    /// `family` with `fallback`, if fontconfig picks a file whose name
    /// contains `file` for the characters of `sample`: the tests that need
    /// a particular font skip without it.
    fn fonts_with(
        family: &str,
        fallback: &[&str],
        ligatures: bool,
        sample: &str,
        file: &str,
    ) -> Option<Fonts> {
        let fallback: Vec<String> = fallback.iter().map(|f| f.to_string()).collect();
        let mut fonts = {
            let _lock = lock_fontconfig();
            Fonts::try_new(family, &fallback, 16.0, ligatures).ok()?
        };
        let found = sample.chars().all(|c| {
            let face = fonts.face_for(c, Style::Regular);
            fonts
                .loaded
                .iter()
                .any(|((f, _), &i)| Some(i) == face && f.path.to_string_lossy().contains(file))
        });
        if !found {
            eprintln!("no {file} font, skipping");
        }
        found.then_some(fonts)
    }

    /// The file of the face drawing `c` in `fonts`.
    fn file_for(fonts: &mut Fonts, c: char) -> Option<PathBuf> {
        let face = fonts.face_for(c, Style::Regular)?;
        fonts
            .loaded
            .iter()
            .find(|&(&(_, _), &i)| i == face)
            .map(|((file, _), _)| file.path.clone())
    }

    /// Needs fonts installed; skipped (passes) where none are available.
    #[test]
    fn fallback_does_not_depend_on_what_was_shown_before() {
        let probes = [
            '\u{4e2d}', '\u{633}', '\u{5d0}', '\u{2665}', '\u{e0b0}', '\u{3b1}',
        ];
        let new = || {
            let _lock = lock_fontconfig();
            Fonts::try_new("monospace", &["Noto Sans CJK JP".to_string()], 16.0, false).ok()
        };
        let (Some(mut forward), Some(mut backward)) = (new(), new()) else {
            eprintln!("no system fonts, skipping");
            return;
        };
        let first: Vec<_> = probes.iter().map(|&c| file_for(&mut forward, c)).collect();
        let mut second: Vec<_> = probes
            .iter()
            .rev()
            .map(|&c| file_for(&mut backward, c))
            .collect();
        second.reverse();
        assert_eq!(first, second);
    }

    /// The glyphs drawn from each cell of a shaped word.
    fn shaped_cells(shaped: &Shaped) -> Vec<Option<Vec<u16>>> {
        let ids =
            |range: &Range<usize>| shaped.glyphs[range.clone()].iter().map(|g| g.id).collect();
        shaped
            .cells
            .iter()
            .map(|cell| cell.as_ref().map(ids))
            .collect()
    }

    #[test]
    fn ligatures_are_shaped_only_when_on() {
        const FAMILY: &str = "JetBrainsMono Nerd Font";
        let Some(mut on) = fonts_with(FAMILY, &[], true, "a->", "JetBrainsMonoNerdFont-") else {
            return;
        };
        let shaped = on
            .shape("a->b", &[0, 1, 2, 3], Style::Regular)
            .expect("JetBrains Mono joins -> into an arrow");
        let cells = shaped_cells(&shaped);
        assert_eq!((&cells[0], &cells[3]), (&None, &None));
        assert!(cells[1].is_some() && cells[2].is_some(), "{cells:?}");
        let arrow = shaped
            .glyphs
            .iter()
            .filter_map(|g| on.rasterize_shaped(g.face, g.id));
        assert!(arrow.count() > 0);
        // Without them, ASCII isn't even shaped.
        let mut off = fonts_with(FAMILY, &[], false, "a->", "JetBrainsMonoNerdFont-").unwrap();
        assert!(off.shape("a->b", &[0, 1, 2, 3], Style::Regular).is_none());
        // Nor are words of one cell.
        assert!(on.shape("-", &[0], Style::Regular).is_none());
    }

    #[test]
    fn arabic_letters_join_without_ligatures() {
        const ARABIC: &str = "\u{633}\u{644}\u{627}\u{645}";
        let Some(mut fonts) = fonts_with(
            "monospace",
            &["Noto Sans Arabic"],
            false,
            ARABIC,
            "NotoSansArabic",
        ) else {
            return;
        };
        let shaped = fonts
            .shape(ARABIC, &[0, 2, 4, 6], Style::Regular)
            .expect("Arabic letters take their joining forms");
        let cells = shaped_cells(&shaped);
        // Lam and alef make the required lam-alef ligature, ligatures or
        // not: it covers the alef's cell.
        assert_eq!(cells[2], Some(Vec::new()), "{cells:?}");
        assert!(cells.iter().all(Option::is_some));
    }

    #[test]
    fn marks_are_composed_or_placed_over_their_letter() {
        let Some(mut fonts) = fonts_with(
            "JetBrainsMono Nerd Font",
            &[],
            false,
            "eq\u{301}",
            "JetBrainsMonoNerdFont-",
        ) else {
            return;
        };
        // é has a glyph of its own.
        let shaped = fonts.shape("e\u{301}", &[0], Style::Regular).unwrap();
        let precomposed = fonts.faces[fonts.styles[0]].glyph_id('é').0;
        assert_eq!(shaped_cells(&shaped), [Some(vec![precomposed])]);
        // q́ doesn't: the accent goes over the q.
        let shaped = fonts.shape("xq\u{301}", &[0, 1], Style::Regular).unwrap();
        assert_eq!(shaped.cells[0], None);
        let glyphs = &shaped.glyphs[shaped.cells[1].clone().unwrap()];
        assert_eq!(glyphs.len(), 2);
        let accent = fonts
            .rasterize_shaped(glyphs[1].face, glyphs[1].id)
            .unwrap();
        let ink = glyphs[1].x + accent.left..glyphs[1].x + accent.left + accent.width as i32;
        let cell = 0..fonts.metrics.width as i32 + 1;
        assert!(
            cell.contains(&ink.start) && cell.contains(&ink.end),
            "the accent's ink {ink:?} is over the q's cell {cell:?}"
        );
    }

    #[test]
    fn box_drawing_is_never_left_to_a_font() {
        let m = CellMetrics::new(10.0, 16.0, -4.0, 0.0);
        let drawn = ('\u{2000}'..='\u{2fff}').chain('\u{1cc00}'..='\u{1fbff}');
        for c in drawn.filter(|&c| box_glyph(c, m).is_some()) {
            assert!(
                is_drawn(c),
                "U+{:04X} is drawn, but is_drawn says no",
                c as u32
            );
        }
    }
}
