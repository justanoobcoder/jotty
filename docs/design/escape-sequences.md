# Escape sequences for programs

**Colors.** Programs can set and query colors while they run. *color* is
`#rrggbb`, `#rgb` or `rgb:rr/gg/bb`, and `?` queries the current value
(Neovim does with OSC 11 to pick a dark or light background). A full reset
restores the configured colors. Colors 16–255 are the xterm 6×6×6 cube and
24-step grayscale ramp.

| Sequence | Color | Reset with |
| --- | --- | --- |
| OSC 4 ; *n* ; *color* | palette entry *n* (0–255) | OSC 104 |
| OSC 10 ; *color* | default foreground | OSC 110 |
| OSC 11 ; *color* | default background (also the padding) | OSC 111 |
| OSC 12 ; *color* | cursor | OSC 112 |

**Cursor.** `CSI Ps SP q` (DECSCUSR) sets the cursor style; `CSI 0 SP q`
and a reset bring back the configured one. A blinking cursor toggles every
500 ms while the window is focused, and typing shows it at once.

**Window title.** `OSC 0` and `OSC 2` set it. `CSI 22 ; Ps t` pushes it on
a stack of up to 10 titles and `CSI 23 ; Ps t` pops the last one back, so a
full-screen program can leave the shell's title as it found it (`Ps` 0 and
2; the icon title, 1, is ignored). A pop with nothing pushed, or after a
push made before any title was set, changes nothing.

**Soft reset.** `CSI ! p` (DECSTR) puts the modes a program changes back to
their defaults (cursor shown, insert off, origin off, autowrap on,
application cursor keys and keypad off), clears the scroll region and the
text attributes, selects the default character sets and forgets the saved
cursors. The screen, the cursor position, the tab stops and the colors stay.

**Blinking text.** SGR 5 and 6 (both blink alike) toggle text every 500 ms
on their own clock, which typing doesn't restart, while the window is
focused and `terminal.text_blink` is on. In the off phase a cell's text and
decorations aren't drawn, leaving only its background (decorations in the
background color would show over a translucent one), except under a block
cursor. Blinking text that comes into view during an off phase restarts
the clock, so it shows at once.
`build` reports whether the frame shows blinking text that draws
something (`Layers::blinking_text`), and the blink timer runs only while
the cursor or such text blinks.

**Detailed mouse events.** `CSI ? 5523 h` turns on kitty's detailed mouse
reporting, which `CSI ? 5523 $ p` (DECRQM) reports whether or not mouse
tracking is on. It changes how the events of tracking modes 1000, 1002 and
1003 are encoded, and does nothing with 9 or 1001. The encodings 1005,
1006, 1015 and 1016 keep their values but aren't used while it is on.
Events carry a serial, the cell and pixel position (negative outside the
first cell), the held buttons, modifiers, the time of the compositor's
event, click counts, and scrolling in wheel fractions or pixels with a
gesture phase. The scroll multiplier and momentum flag are never sent.
kitty's specification is still under review, so details may change. A full
reset turns it off; jotty has no save and restore of modes.

**Grapheme clusters.** `CSI ? 2027 h` turns on grapheme cluster mode,
which `CSI ? 2027 $ p` (DECRQM) reports. A grapheme cluster then takes the
cells of its first character, two once another character that takes up
room joins it (an emoji after a ZWJ, a skin tone, the second letter of a
flag, a consonant after a virama); VS16 makes a character with an emoji
form two cells wide, and VS15 one with a text form one cell wide. Without
the mode, the characters of a cluster take their `wcwidth` cells, except
that VS16 still widens a narrow character to two cells, as most terminals
and prompts assume.

**Notifications.** `OSC 9 ; message ST` (iTerm2) uses the window title as
the summary; `OSC 777 ; notify ; title ; body ST` (rxvt-unicode) gives both.
`OSC 9` followed by a number (`OSC 9 ; 4 ; …`, progress bars) is ignored.
A program can show 4 notifications at once, then one every 2 seconds; more
are dropped. A click focuses the window when the daemon sends an
activation token (version 1.2 of the notification specification);
otherwise the window is only marked urgent.

`OSC 99 ; metadata ; payload ST` is kitty's protocol (`terminal/osc99.rs`).
Chunks (`d=0` until the last) are collected per identifier `i`, at most 8
notifications at a time; each chunk's payload is decoded on its own when
`e=1`. `p=title`, `body`, `buttons` (labels separated by U+2028) and `icon`
add to the notification; `p=close` and `p=alive` go to the application,
which knows what is shown; `p=?` is answered at once with what is supported:
`a=focus,report`, `c=1`, `o=unfocused,invisible` (never `always`: every
notification waits for the window to lose focus), `u=0,1,2`, `w=1`, the
standard sounds and every payload type. Identifiers keep only
`[a-zA-Z0-9_+.-]`, as they go back in reports. Icon data (PNG, JPEG or the
first frame of a GIF, at most 1 MiB and 1024 pixels a side;
`terminal/icon.rs`) is kept encoded and only decoded, once, when a
notification with it goes to the daemon, past the focus check and the rate
limit, so a flood of icons costs no more than its parsing; it is scaled
down to 128 pixels. With `g` it is cached: 32 icons and 4 MiB at most, the
least recently used dropped first. A reset keeps the cache but drops
notifications still coming in chunks. The universal
icon names (`error`, `warning`, `info`, ...) and sound names become their
freedesktop names; without `n`, the application name `f` is tried as an
icon name. Title and body are cut to 1024 characters, with control
characters replaced by spaces; without a title, the body takes its place. For long commands, the summary
is the command line (sent by fish 4, otherwise read from the screen after
the `OSC 133 ; B` mark) and the body says how long it took and whether it
failed.

**Smooth scrolling (OSC 2254).** `OSC 2254 ; key=value:key=value ST` is
kitty's smooth scrolling protocol (`terminal/scroll_region.rs`), whose
specification is still under review, so the details may change. A program
defines up to four rectangular regions (`a=d`), scrolls them by pixels
(`a=s`, by `d` or to the position `P`), removes them (`a=r`) and queries them
(`a=q`). The cells of a region move by whole rows (columns, with `o=h`) and
the rest of a row is the region's pixel offset, which the renderer draws.
Rows that move out are kept, up to the capacity `k` on each side (and no
more than the region has lines), and come
back when they move in again; a full-width region at the top of the main
screen puts its rows into the scrollback instead, unless it is defined with
`p=1`, and takes back only those. The kept rows are discarded, and the region
drawn unshifted, when the rows of the screen move under it (line feeds at the
bottom, SU, SD, IL, DL), except for a region at the top that uses the
scrollback: when rows go into the history it advances as if it had scrolled
by that many rows, and only the rows after it are dropped. They are also
discarded when the screen is erased (ED 2, 22 or DECALN), by clearing the
scrollback (ED 3) for the regions that use it, and, for horizontal regions,
by ICH, DCH and insert mode. All regions are
removed by RIS and DECSTR and by switching between the main and alternate
screens. A resize keeps the regions that still fit the screen, without
what they kept (a region that uses the scrollback must stay as wide as the
screen), and a change of the cell size scales their offsets and positions. Commands that are malformed
are ignored entirely and nothing is answered except queries: a plain query
`a=q` gets `a=q:n=4` (before the reply to a device attributes request sent
along with it), a feature query `a=q:e=...` the supported keys with
non-default values, and `a=q:i=N` the state of a region
(`a=q:i=N:P=position:r=offset:b=before:f=after`). Wide characters crossing the
rectangle's side edges are erased when it scrolls. Images that lie in the
region's columns and reach its rows move with it from when they are placed (and only then: a command that
places nothing adopts nothing);
they are deleted once past the kept rows, and when a region is removed or
discards its rows, those that reach out of its rectangle are cut to it. A selection,
the vi mode cursor, the search match, hint targets and file marks move with the cells of a
region: what goes out of its rectangle is cut off (a hint, a mark or a search match
that is cut is dropped), and a selection or match that is only partly in it is dropped. Images of
regions that use the scrollback move with the rows as they do for SU, not
with the region; those on the rows it moves out at its bottom are kept
with the rows, up to its capacity, and come back with them.

**Clipboard.** OSC 52 reads (`OSC 52 ; c ; ?`) are always refused, since
any program, or a file shown with `cat`, could read the clipboard. With
`osc52 = false` writes are dropped too; the terminfo entry still
advertises `Ms`.

**Password prompts (OSC 7700).** `OSC 7700 ; password ; 1 ST` says the
program in front, a multiplexer's focused pane, is reading a password;
`OSC 7700 ; password ; 0 ST` says it no longer is. This is jotty's own
sequence, for programs whose pty jotty can't read the echo setting of. While
it is on, input methods get a password field. Any other value is ignored.
A full reset and leaving the alternate screen turn it off, so a multiplexer
that ends without sending `0` doesn't leave it on. A multiplexer can tell
it runs in jotty from the reply to `CSI > q` (XTVERSION):
`DCS > | jotty <version> ST`.

**Shell marks (OSC 133).** `A` marks the start of the prompt, `B` its end,
`C` the start of a command's output, and `D ; status` its end. Selecting a
command's output needs `A` (where it ends) and `C`, or `B` for a one-row
command line (where it starts). Scrolling between prompts needs `A` or
`B`; with only `B`, a prompt of several rows is shown from its command
line. Long-command notifications need `C` and `D`. The text reported to
input methods starts after `B`. An `A` with kitty's `click_events=1` or
`click_events=2` asks for clicks at the prompt; an `A` without it stops
them, except a secondary prompt's (`k=s`), and a reset forgets it.
A plain left click (no modifier, no drag, the program not tracking the
mouse) is then sent as an SGR press, `CSI < 0 ; x ; y M` from 1, when the
cursor is visible on the normal screen and at a prompt (the nearest mark
at or above its row is `A` or `B`, not `C`) and the click is on or below
that prompt's first row;
with `click_events=2`, `y` counts from that row. As in kitty, no release
follows, and shells that don't ask get nothing (no arrow keys are faked).

**The editor.** Command output opened in `terminal.editor` is written as
plain text to a file in `$XDG_RUNTIME_DIR` that only the user can read, and
removed when the editor's window closes. That window closes when the
editor exits, so an editor that hands the file to a running process and
exits (`code` or `subl` without `--wait`) finds it gone. `$VISUAL` and
`$EDITOR` are split at spaces.
