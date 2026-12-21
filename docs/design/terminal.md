# Terminal and PTY

## Terminal emulation (`terminal/`)

`Terminal` owns a `vte::Parser` and a `Screen`. The parser splits the byte
stream into printable characters and control functions, and calls the
`vte::Perform` methods that `Screen` implements.

jotty uses its own fork of vte (`justanoobcoder/vte`),
which adds `Perform::print_ascii`: vte passes each run of printable ASCII in
one call instead of calling `print` per character. `Screen` writes such a run
to the grid a row at a time, which is most of what output is. Likewise
`Perform::print_text` passes runs of other printable characters (accented
letters, CJK, symbols, box drawing); `Screen` writes the ones that can't
join a cluster straight into the blank rest of a row, and hands the others
to the per-character path. Characters completed across reads still come
through `print`. The fork also drops
upstream's `ansi` module (jotty has its own terminal), skips invalid UTF-8
in place rather than rescanning the buffer, executes C1 controls split
across reads, lets CAN and SUB abandon an OSC string instead of
dispatching it truncated, and keeps the rest of an OSC string with more
than 16 fields, `;` included, in its last one (OSC 4 and 104 split it
again).

`Screen` holds:

- two `Grid`s, primary and alternate. Each grid has visible `Row`s, in a
  `VecDeque` so that scrolling the whole screen shifts none of them, plus a
  bounded `History`; the alternate grid keeps no history. History rows are
  stored without the blank cells at their end (see below), so a row's
  `width` can be larger than the cells it holds; readers treat the missing
  cells as blank. Rows on the screen and in the history are read alike
  through `RowRef`.
- the cursor: position, a template cell carrying the current attributes, the
  pending-wrap flag (set after writing the last column), and the G0/G1
  character sets.
- modes (application cursor, bracketed paste, autowrap, origin, insert, ...),
  the scroll region, and tab stops.
- outputs for the application to collect: `take_responses()` (replies to
  status queries: DSR, DA, XTVERSION, DECRQM, OSC 4/10/11/12 color queries,
  DECRQSS for SGR, the scroll region and the cursor style, XTSMGRAPHICS,
  `CSI 14/16/18 t` size reports, the kitty keyboard flags query `CSI ? u`,
  XTQMODKEYS, the OSC 99 `p=?` query, the OSC 2254 queries, and kitty
  graphics replies),
  `take_title()` (also set by popping the title stack, `CSI 23 t`),
  `take_bell()`, `take_notifications()` (notifications to show, close or
  list: OSC 9, 777 and 99), `take_clipboard_write()` (OSC 52),
  `take_finished_command()` (OSC 133) and `take_dirty()`.
- colors the program changed (OSC 4/10/11/12), which the renderer applies
  over the theme, and the configured defaults that queries report.
- tables of hyperlink targets (OSC 8), grapheme cluster tails, and the
  `Extra`s that combine them with an underline color, each by a 16-bit id.
  When a table fills up, `collect_strings` drops what no cell, template or
  saved cursor refers to and renumbers the rest.
- the scrollback view offset, and the prompt marker from OSC 133;B.
- the smooth scroll regions of the screen in use (OSC 2254, see
  `scroll_region.rs`): each has a rectangle in cells, a direction, a pixel
  offset smaller than a cell, a position, and the rows (columns) kept on both
  sides as copies of cells, so that they come back when scrolling reverses.
  The cell size in pixels, set by the window, gives the unit of the offsets.
  Scrolling moves whole rows of cells in the grid and the offset is left for
  the renderer to draw, with `Screen::scroll_regions()` and
  `Screen::scroll_region_edge()`. Operations that move rows under a region
  discard what it kept (a region at the top that uses the scrollback instead
  advances by the rows that went into the history). A resize keeps the
  regions that still fit the screen, without what they kept (a region that
  uses the scrollback must stay as wide as the screen), and a change of the
  cell size scales their offsets and positions; changes of the screen in use
  remove all regions. Images placed in a region move with it (the command
  that places an image adopts that placement, no other), and the ones that
  reach out of its rectangle are cut to it when it goes. Images on the rows
  a region moves out of its rectangle are kept with the rows (those of a
  region that uses the scrollback only at its bottom): an image of a region
  that lies entirely outside its rectangle is not shown, but lies at the
  lines (columns) next to it, so text, margin scrolls and the delete
  commands that go by position leave it alone (`Kept`). One that reaches
  into the rectangle is shown, and treated as any image by its whole extent,
  so text or a margin scroll next to the region cuts or moves its hidden
  part too. A line feed at the bottom of a scrolling margin that starts at
  the top leaves images kept before a region below the margin behind, at
  their lines, so they end up farther from the region. Images kept after a
  region that uses the scrollback go with the rows when the screen scrolls
  them, even in part, into the history. Each move of cells is logged (`RegionMove`: lines and
  columns of the rectangle in screen lines, the distance, and `scrolled`
  before and after, since a region that uses the scrollback also moves what
  is in the history); `Screen::take_region_moves()` hands the log over, and
  `FollowSteps` interleaves it with the scrolls of the output for what
  follows the text (selection, vi mode cursor, search, hints, file marks). Selected cells all
  inside the rectangle move along and are cut at its edge; selected cells
  only partly inside drop the selection. The log is forgotten on a reset (RIS), a
  resize and a switch of screens; DECSTR removes the regions but keeps it,
  as the moves in it happened to text that is still there. With no region defined the hooks in
  scrolling and editing cost one check.

Each `Row` also keeps the last OSC 133 mark set on it (prompt, command line
or output start), which moves into the history with the row and is cleared
when the row is erased. `Screen::command_output` walks these marks to find
the output a Ctrl+double click selects, and `Screen::scroll_to_prompt` to
find the prompts it scrolls between. Since a row keeps only its last mark,
a one-row prompt reads as its command line (`B`, or `C` when the output
starts on the same row); such a row starts a prompt unless the marked row
above it holds that prompt's `A`. `Screen::prompt_click` finds the prompt
the cursor is at in the same way, for clicks at the prompt (OSC 133;A
`click_events`).

A `Cell` is 16 bytes, since the grid and its history hold millions of them
and printing and scrolling are bound by writing them. It is a `char`,
foreground and background colors (default, 256-color index or RGB),
attribute flags that also hold the underline style (single, double, curly,
dotted, dashed; SGR `4:n`), and the id of its `Extra`: the hyperlink id,
cluster id and underline color (SGR 58), which few cells have. Id 0 is none
of them, so most cells never look the table up. A double-width character
occupies a `WIDE` cell followed by a `WIDE_SPACER` cell. Every write and
erase that lands on half of one calls `split_wide()` so a wide character
is never left half-overwritten; cells nothing wrote since their row was
made blank are skipped without a look.

**Grapheme clusters.** A printed character that continues the cluster of
the last one (by the Unicode segmentation rules) joins it instead of
starting a new cell: its text is added to the first cell's cluster tail.
Zero-width characters (combining marks, ZWJ, variation selectors) take no
room. Characters with a width (the emoji after a ZWJ, skin tones, the
second flag letter) still take their `wcwidth` cells, as `CONTINUATION`
cells that only reserve room, so the cursor stays where programs expect.
In grapheme cluster mode (`?2027`), which programs turn on when they count
widths by cluster, they make the cluster's first cell wide instead (moving
it to the next row from the last column, as a wide character would), and
VS15 after a wide character with a text form makes it narrow; a cluster
takes no `CONTINUATION` cells then.
Most characters (letters, CJK, symbols) can't join a lone one of their
kind, nor ASCII: a table of them, worked out a block of characters at a
time on first use, saves running the segmentation rules for them. It also
holds their width, so printing them takes one lookup.

**Reflow.** When the width changes, `Grid::reflow` joins soft-wrapped rows
of the primary screen and its history into lines, re-wraps them to the new
width (moving a wide character that would straddle a row boundary to the
next row), and maps the cursor, the saved cursor, the prompt marker and
shell-integration marks to their new positions. The alternate screen is
cut off or padded instead.

**Synchronized output.** While mode 2026 is set, the application holds
drawing until it is reset, or for at most 150 ms.

**Images (`terminal/graphics.rs`).** vte drops APC strings, so
`Terminal::feed_until_decode` takes `ESC _ … ESC \` out of the byte stream first (also
when split across reads) and hands kitty graphics commands (`G…`) to the
screen. It takes out OSC 52 strings (`ESC ] 52 ; …`) the same way, since
clipboard text outgrows the 16 KiB vte keeps of an OSC string; as in vte,
BEL or any `ESC` ends them. Each screen buffer has its own `Graphics`: images decoded to RGBA
(raw RGB/RGBA or PNG, optionally zlib-compressed, sent inline in chunks or
read from a file, a temporary file or POSIX shared memory) and placements.
A placement's row is counted from the grid's `scrolled` counter, so it
moves into the history with the text; region scrolls, inserted and deleted
lines, `ED 2`/`ED 3` and the alternate screen move or drop placements
explicitly. Virtual placements (`U=1`) are drawn wherever a cell holds
U+10EEEE: its foreground color gives the image id, its underline color the
placement, and combining diacritics the image row and column. The screen
also answers `CSI 14/16/18 t`, and the pty's window size carries the grid's
size in pixels, from which programs compute the cell size.

**Decoding images off the event loop.** Reading, decompressing and decoding
a large image takes long enough to stall every window, so a transmission
whose payload is over 64 KiB, compressed, a PNG declaring more than 1 MiB
of RGBA pixels (512×512), or that names a file or shared memory, is not finished on the
spot: `Terminal::feed_until_decode` stops right after it
and returns a `graphics::Decode`, and `TermWindow::feed` runs it on a
thread, pausing that window's pty source and keeping the output read after
it; the pty reader goes on until its queue is full. When the `Decoded`
result comes back over a channel, `Terminal::finish_decode` stores and
places the image, as if it had been decoded at once, and the waiting
output is fed. What follows an image may
depend on where it left the cursor, so nothing after it is processed
first. A thread that dies without a result (a panic in a decoder) closes
the channel, and the transmission fails with `Decode::failed` instead of
leaving the window waiting; jobs are numbered so that a late result can't
resume a later pause. Small inline images, the common case for many small
icons, are decoded on the spot.

**Sixel (`terminal/sixel.rs`).** A sixel image (`DCS q … ST`) is decoded
as vte passes its bytes (`hook`, `put`, `unhook`) onto an RGBA canvas that
grows with it, and then placed at the cursor like a kitty image, flagged as
a sixel. The cursor ends on the image's last row, in the column it started
at, as in xterm and foot. Text written over a sixel image, and a sixel image
placed over another, cuts the cells it covers out of it: the placement is
replaced by up to four pieces that show parts of the image (`Placement::crop`).
When the cell size changes, each image is cut again from its whole at the
new size: the cells that none of its pieces covered stay cut out, since
the text stays in them (`Graphics::recut_sixels`).
Printing checks a line bound first, so it costs next to nothing while no sixel image is
where it writes. Primary device attributes (DA1) report sixel support (`4`), and
XTSMGRAPHICS answers the number of color registers and the largest size.

When a row scrolls off the top of a scroll region that starts at the top
row, on the primary screen, a copy of it moves into history. If the user is looking at history
at that moment, the view offset grows by the same amount so the view stays
put.

The copy leaves out the `Cell::default()` cells at the end of the row
(`Row::trimmed_len`), which most rows mostly are, so the history takes
memory for what was written rather than for its full width. Blanks with a
background color are kept, and so is all of a soft-wrapped row, whose
trailing blanks are text that reflow joins. The history packs the cells of
its rows into pages of 8192 cells, which a row never straddles, and keeps
each row's place, width, wrap flag and mark beside them. Every line of
output pushes a row and, once the history is full, drops the oldest one,
and neither allocates nor frees: a page is allocated only when the last one
fills up, and freed (one is kept to reuse) once every row on it is gone.

The row itself becomes the new blank row at the bottom while it is still in
the cache. Blanking copies cells from a blank row the grid keeps for the
current background, which is one vectorized copy: setting cells to a blank
value would write them a field at a time, since the bytes a color doesn't
use are undefined and can't be written along. A `Row` remembers how far it
was written since it was last blank (`occupied`), so copying and blanking
it touch only that far, and printing skips looking for wide characters to
break in the cells past it. Code that writes cells goes through
`Row::cells_in` or `Row::cell_mut`, which extend that mark, or
`Row::cells_mut`, which gives up on it.

## PTY (`pty.rs`)

`openpty(3)` creates the pair. The child gets the slave as stdin, stdout and
stderr, becomes a session leader (`setsid`), and takes the pty as its
controlling terminal (`TIOCSCTTY`). It also gets `TERM`, `COLORTERM=truecolor`
and `TERM_PROGRAM=jotty`. The master is non-blocking:

- Reading happens on a thread of its own (`pty_reader.rs`), which queues the
  output for the window and wakes its event loop. The kernel hands a pty's
  output over a few hundred bytes at a time and holds little of it, so a
  program writing a lot waits whenever its reader stops; reading on the
  event loop stopped it for every frame drawn. The window takes the whole
  queue when woken, about 1 MiB at most, past which the thread waits, so a
  flood of output can't starve input handling and drawing. Output after a pause
  wakes the window at once; while output streams in, it is woken at most
  once a millisecond, since a wake-up costs it about as much as parsing a
  few kilobytes. Once the window has taken 4 KiB within a millisecond, the
  event loop stops sleeping: it takes the queue on every turn until a
  millisecond passes without that much (`PtyReader::streaming`). The writing
  program gets faster for it: the kernel moves a pty's output to the reader
  with a worker thread, and when the worker finds an idle core it catches
  up, sleeps and has to be woken for every write; a busy window leaves it
  fewer idle cores. Output that trickles in (a line now and then) keeps the
  loop sleeping as before. `EIO` means the child and all its descendants
  closed the pty; the window then closes.
- Writing goes through a queue. If the pty is full (for example when pasting
  a large text into a program that isn't reading), the remainder waits and a
  temporary writable-fd source drains it, so the loop never blocks.

**`TERM` and terminfo (`terminfo.rs`).** The entry in
`extra/jotty.terminfo` is `xterm-256color` plus styled and colored
underlines (`Smulx`, `Setulc`, `Su`), `Tc`, and cursor shape and color;
`Ms` (OSC 52) comes from `xterm-256color`. With it, programs know what jotty supports without probing
at startup, which matters behind tools that relay the terminal and swallow
the probes (`devenv shell` does, so Neovim falls back to plain underlines
unless `TERM=jotty`). With `term = "auto"`, jotty looks for the compiled
entry next to its executable (`<prefix>/share/terminfo`, where the Nix
package and the dev shell put it), then in `$TERMINFO`, `~/.terminfo`,
`$TERMINFO_DIRS` and the system directories. If it finds one, the child
gets `TERM=jotty` and `TERMINFO` pointing at that directory, and a
`TERMINFO` of the user's own moves to the front of `TERMINFO_DIRS`; otherwise
`TERM=xterm-256color`. The child also gets `TERM_PROGRAM_VERSION`.
`tic -x -o ~/.terminfo extra/jotty.terminfo` installs the entry by hand.
