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
otherwise the window is only marked urgent. For long commands, the summary
is the command line (sent by fish 4, otherwise read from the screen after
the `OSC 133 ; B` mark) and the body says how long it took and whether it
failed.

**Clipboard.** OSC 52 reads (`OSC 52 ; c ; ?`) are always refused, since
any program, or a file shown with `cat`, could read the clipboard. With
`osc52 = false` writes are dropped too; the terminfo entry still
advertises `Ms`.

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
