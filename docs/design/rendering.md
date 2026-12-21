# Rendering (`renderer/`, `font.rs`)

Rendering has two stages. The first is the same for both backends; the
second draws with the GPU (`renderer = "gpu"`) or the CPU (`"cpu"`).

**1. Building the frame** (`renderer::build`) walks the visible rows (from
history when scrolled back) and emits quads into a `Batch`: cell backgrounds
that differ from the default background, glyphs, underline and strikethrough,
the cursor (block, beam, underline, or a hollow box when unfocused), and the
preedit. Backgrounds go first, so a glyph that overhangs into the next cell is
never covered. Underlines other than plain ones are bitmaps from
`font::underline_glyph`, cached in the atlas like glyphs. Their patterns
repeat once per cell, so a curly underline is a continuous wave. Colors are resolved here: palette, 256-color cube, grayscale
ramp, bold-is-bright, dim, inverse, hidden, selection and block cursor.

Glyphs come through the `GlyphCache` trait. Tests pass in a fake
implementation; at run time `atlas::Cache` (from `Atlas::cache`) provides one that rasterizes on
first use, places the bitmap in an atlas image (coverage for text, RGBA
for color emoji), and hands it to the backend to store (a texture upload,
or a copy into memory). Cells with a grapheme cluster ask for the whole
cluster; continuation cells draw no glyph. The frame also carries the
hovered link (underlined), the search matches in view (found again for each
frame, in the rows shown and what wraps into them), the search bar, drawn
over the bottom row, and
three overlays drawn over the text: the labels of [hints](links-and-hints.md),
the vi-mode label at the top right, and the dialog in the middle that asks
before [closing](windows.md).

**Sub-row offset.** Touchpad scrolling moves the view by pixels: the
screen keeps `scroll_px` (less than a cell height, zero at the top of the
history and after any scroll by rows) next to `display_offset`, and
`Frame::scroll_px` carries it. The builder draws the grid, cursor and
images that far down, adds the line above the top row, and cuts each
line's quads as it draws them to the grid's rectangle (adjusting texture coordinates; only lines that stick out cost anything), so both
backends need nothing more and nothing spills into the padding. The
hints, the vi-mode label, the search bar and the close dialog are not
shifted, the preedit is (`draw_preedit` adds
`scroll_px`; it is not cut to the grid). Mouse positions subtract the offset in `cell_at`, which also
moves the cell by the offset of the scroll region it is in, the region's rows
lying `display_offset` rows lower while the view is scrolled back
(`scroll_region::drawn_cell`).

**Scroll regions.** For each smooth scroll region (OSC 2254, see
[Escape sequences](escape-sequences.md)) the builder first draws the cells
where they are. Then, for each region with a non-zero offset, it moves the
quads whose center is in the region's rectangle by the offset, down or right
when positive, and cuts them to the rectangle (`shift_quads`, which also
does the cutting of the sub-row offset above), so quads never spill into
the cells around the region. The line partly shown at the region's edge,
from `Screen::scroll_region_edge`, is drawn through the same line routine
just outside the rectangle, then moved and cut the same way; with no kept
line the edge stays blank. The cursor and selection are quads of the cells,
so they move along. Images that move with a region (`Placement::region`)
are moved by its offset and cut to its rectangle, whatever the offset;
placeholder images follow their cells. While the view is scrolled back or by
pixels the regions are drawn the same way: a region's rows are rows of the
screen, which the view shows lower by `display_offset` rows and `scroll_px`
pixels, so the rectangle moves down with them (and is cut to the grid), the
cells and images keep the offset, and the edge line is drawn that far
down. Rows of the history above the rectangle are never moved. Images that
belong to a region are cut to the rectangle and to the grid. The pointer
picks the cell drawn under it by the same geometry (`App::cell_at`). With no region this costs one emptiness check. Both backends need nothing more: the quads are final, and
the CPU backend's band fingerprints are taken from them.

Images become quads too (mode 3), with the image's uid recorded in
`Batch::images`. By z-index they go under the cell backgrounds (below
−2³⁰), between backgrounds and text (below 0), or over the text, and are
clipped to the grid.

**2. Drawing** (`renderer::gl`) uploads the batch into one vertex buffer and
draws it with `glDrawArrays`, split only at image quads (see below). A vertex has position, texture coordinate, color,
and a mode (solid, glyph, color glyph, or image). A single shader handles all
modes, writing premultiplied alpha. The EGL config has an alpha channel, so the
compositor blends the window: the clear color is the background at
`window.opacity`, and colored cell backgrounds use the same alpha when
`transparent_cell_backgrounds` is set. The atlas is a single-channel
(`R8`) texture sampled with `NEAREST`, since glyphs sit on whole pixels,
and color emoji go to an `RGBA8` texture; they start at 1024×1024 and
512×512 and double when a screen needs more, up to 4096×4096. When one
fills up (`atlas::Atlas`), it grows or, at its largest, is cleared, the
glyphs are repacked and `Glyphs::build` builds the frame once more before
anything is drawn. Each image is uploaded once as a premultiplied `RGBA8`
texture (sampled with `LINEAR`, as images are scaled) and freed when the
program deletes it; the draw call is split at image quads to bind their
texture.

**2b. Drawing on the CPU** (`renderer::software`, the default) paints the
same batch into an ARGB8888 `wl_shm` buffer: it clears to the background,
then fills each quad, blending glyph coverage from an atlas in memory
(1024×1024 to start with, up to 4096×4096), or color emoji from a BGRA
atlas (512×512 to start with, up to 2048×2048) allocated on first use.
Quads are axis-aligned and glyphs 1:1, so this is a plain blit with
premultiplied-alpha blending, and the result matches the GL output pixel
for pixel, except for scaled images: they sample the nearest pixel, where
GL interpolates.

Only what changed is repainted. The window is divided into horizontal
bands: the padding above the grid, the part of the line above the top row
that shows when the grid is shifted by pixels (empty otherwise), one band
per text row (the last cut to the grid's end), and the rest. Each frame,
every quad is hashed into each band it touches, which gives a fingerprint
per band that also covers glyphs overhanging from neighboring rows. A
quad's vertical place enters the hash relative to the band's top, and so
does the band's height, so a band that shows the same lines elsewhere has
the same fingerprint. Buffers come from SCTK's `SlotPool`; a buffer the
compositor still holds is skipped, so usually two alternate. Each buffer
remembers the fingerprints of what it holds, with the grid's layout and the
absolute number of the line in its top row (`Grid`), so only bands that
differ from it are repainted; only bands that differ from the previous
frame are damaged.

When the text moves, by new output or by scrolling the view (the line
number and `scroll_px` changed, the rest of the layout not), the new
frame's bands correspond to bands of the buffer a whole number of rows up
or down, and the buffer's pixel rows of the grid are moved by that many
pixels (`move_rows`, a `memmove`) before painting. A band is kept if its
fingerprint equals that of the band it came from, so the line number only
tells where to look: a wrong guess repaints more, never draws wrong. The
rest (the line that scrolled in, anything that doesn't move with the text,
such as an overlay over the grid, and bands that changed) is repainted. The
move is made only when at least a quarter of the grid's bands are kept.
The compositor keeps nothing of a moved grid in place, so all of the grid
is damaged. Both copies of the fingerprints (the buffer's and the
presented frame's) have to be of the same layout, else everything is
repainted.

**Fonts.** fontconfig picks the regular, bold, italic and bold-italic faces,
and finds fallback faces per character (excluding color fonts), with the
results cached. All windows use fontconfig's current configuration of the
process; a window opened or reloaded after fonts or configuration files
changed loads a new one in its place, so newly installed fonts are found.
A grapheme cluster that isn't shaped (below) is drawn as the single
character it composes to under NFC when there is one (`e` + U+0301 → `é`);
otherwise its combining marks are drawn over the first character, centered.

**Shaping** (`shape.rs`, harfrust). Before a row's cells are drawn,
`renderer::build` splits it into words: runs of cells in one style, ended
by blanks, hidden cells and image placeholders. `Fonts::shape` splits a word
further into runs of cells drawn in one face (box drawing, icons, color
emoji and text with a variation selector keep their own drawing and end a
run) and shapes each left to right, with `liga`, `calt` and `dlig` turned
off unless `font.ligatures` is set. There is no bidirectional reordering.
Each glyph belongs to the cell its cluster starts in and is placed from
that cell's left edge, with the advances of the glyphs before it in the
cluster: the pen starts over at every cell, so the glyphs never drift off
the grid. A cell whose only glyph is its character's own, unmoved, is drawn
as before, by character; the others draw their glyphs by id
(`GlyphKey::Shaped`), and a cell a ligature covers draws none of its own.
Shaped glyphs are drawn after the row's cells, cut at the cell edges within
their word: each piece takes the text color of the cell it covers, so a
ligature under the cursor, partly selected or between two colors shows
each cell's colors. What sticks out of the word goes with its first or last
cell. Words are cached by a hash of their text, cell offsets and
style (8192 of them, then the cache starts over), so a frame mostly looks
them up. Without ligatures, ASCII words and words of one plain character
skip shaping entirely, and only words with clusters or letters of a joining
script (Arabic, Syriac, N'Ko, Mongolian) are shaped.

**Color emoji** (`emoji.rs`) come from the font fontconfig picks for
`emoji` with color, loaded on first use. Characters that are emoji by
default and sequences (VS16, ZWJ, flags, skin tones, keycaps) are mapped to
glyphs, and the font's ligature substitutions (GSUB lookup type 4) turn a
sequence into one glyph. Its PNG (CBDT) or BGRA (sbix) bitmap is decoded,
premultiplied, and scaled by area averaging to fit the cell slot. `ab_glyph` (built on `ttf-parser`) rasterizes TrueType, CFF
and CFF2 outlines. For a variable font, the axis coordinates of the named
instance fontconfig picked (the high 16 bits of its index, read from the
`fvar` table, which `ttf-parser` doesn't expose) are set, as FreeType
would; where the instance lacks the style's weight or slant, `wght` is set
to 400 or 700 and `ital` to its maximum or else `slnt` to its minimum.
When fontconfig matched a face of another style, it asks for `embolden`
and a slanting `matrix` (its `90-synthetic.conf`); unless the face's own
axes give the weight or slant, the glyph's bitmap is then widened by a
24th of the size (as FreeType emboldens) and its rows shifted by 0.2 pixel
per pixel above the baseline. Icons are left as they are.
Cell size comes from the primary face's advance width and line metrics.
Font files are memory-mapped rather than read, so a large fallback font
(Noto Sans CJK is over 30 MB) only takes memory for the parts in use.
Box-drawing lines and block elements are drawn procedurally to fill the cell
exactly, so they join without gaps.

**Memory.** The CPU renderer loads no GPU driver, so jotty stays around
20–30 MiB; output or smooth scrolling that moves the whole screen costs a
copy of the grid and damages all of it, so on a large high-DPI window
constant fast scrolling costs more CPU than the GPU renderer. Loading OpenGL loads the GPU driver into the process: about
100 MiB with the NVIDIA driver, plus as much again for Mesa when both are
installed, since EGL loads every installed vendor before picking one.
Setting `__EGL_VENDOR_LIBRARY_FILENAMES` to the NVIDIA vendor file
(`/run/opengl-driver/share/glvnd/egl_vendor.d/10_nvidia.json` on NixOS)
skips Mesa. If EGL or OpenGL ES 3 is missing, jotty logs a warning and uses
the CPU renderer.

Glyphs that stick out of the cell by more than a pixel (such as ♥ in some
fonts) are shrunk to fit. The fallback order for a missing character is
the regular face, the `fallback` families, a font fontconfig considers like
`family` (DejaVu Sans Mono rather than DejaVu Sans), then any installed
font that has it. Each new character may cost one blocking fontconfig
lookup per configured family ranked above the face that ends up used (the
result is cached per character). Box drawing, block elements, braille, the triangles
`◢◣◤◥`, the half discs `◖◗` and `⯊⯋`, and the Symbols for
Legacy Computing are drawn procedurally.

**Frame pacing.** `eglSwapInterval(0)` keeps `eglSwapBuffers` from blocking.
Each draw first requests a `wl_surface.frame` callback, and new content only
marks the window dirty until that callback arrives. Output therefore costs at
most one frame per display refresh, and nothing is drawn while the window is
hidden. `eglSwapBuffers` (or the CPU renderer's attach) also commits the
surface.
