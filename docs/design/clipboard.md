# Clipboard (`app.rs`)

Copying creates a `wl_data_source` for `text/plain;charset=utf-8`,
`UTF8_STRING` and `text/plain`. When another client asks for the data, a
short-lived thread writes it to the pipe, so a slow reader can't block the
event loop. Pasting reads the current selection offer through a calloop
source on the pipe. When jotty owns the selection itself, it pastes directly
without a round trip. The primary selection works the same way through
`primary-selection-unstable-v1`: finishing a selection offers it, and a
middle click pastes it. Text a program sends with OSC 52 (`OSC 52 ; c ; <base64> ST`; `p` or `s`
for the primary selection, `pc` for both), when `terminal.osc52` is on,
takes the same path, after the read of child output that carried it; of several in one
read, the last for each selection wins. Before the window's first keyboard focus it waits for
the focus, whose serial the compositor accepts, and is dropped if a reload
turned `terminal.osc52` off meanwhile.

**Selection and output.** Before reading child output, the app takes a
fingerprint of each selected row on the live screen and the grid's count
of rows scrolled off the top. Afterwards it moves the selection up by the
number of rows that scrolled, and keeps it only if every fingerprinted row
still holds the same text. On rows a smooth scrolling region may move cells
in, it also records each cell's character, follows each through the
region's moves (a cell moved out of the rectangle is dropped) and compares
it with the cell where it went, as a row's fingerprint can't tell moved
cells from changed ones. Rows that a region reached only with the output
(it was defined in the same read) have no cells recorded, so the selection
over them is dropped. The buffers are kept between reads.

**Pasting.** Newlines (`\n` and `\r\n`) become `\r`, as typing Enter
sends. Pasted text is wrapped in bracketed-paste markers when the
application asked for them, and then ESC characters are removed so the
paste can't end bracketed mode early; without bracketed paste they are
kept.
