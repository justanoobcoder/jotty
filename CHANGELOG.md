CHANGELOG
=========

## Unreleased

## 2.7.0

### Features

- Scrolling the history with a mouse wheel glides smoothly instead of jumping three lines. Turn it off with `terminal.smooth_scroll = false`
- Scrolling the history with a touchpad moves smoothly instead of a whole line at a time
- Programs can ask for kitty's detailed mouse events, with pixel positions, click counts, button state and smooth scrolling
- Programs can scroll parts of the screen smoothly, by pixels, with kitty's smooth scrolling protocol

### Fixes

- Scrolling back smoothly no longer jumps while output keeps arriving, a wheel glide no longer stalls before it ends, and typing ends it and goes back to the bottom
- While the history is scrolled by part of a line, clicks, search highlights and the input method's popup line up with the text again
- Selections, the vi cursor, search matches, hints and file marks move with the text a smooth scrolling region moves, and go away when the program changes that text
- Images in a smooth scrolling region move with it, are cut at its edges instead of deleted, and are no longer lost or damaged when the region or the rows next to it scroll
- Smooth scrolling regions keep their place when the window is resized, the font size changes or the view is scrolled back, and clicks in them go to the cell under the pointer
- Clearing the scrollback no longer clears what a smooth scrolling region keeps on the screen
- An image cut down to nothing by a smooth scrolling region no longer crashes jotty
- Detailed mouse events report entering, leaving and button releases in a consistent order

### Performance

- The CPU renderer moves the rows it already drew when the text scrolls, from output or smooth scrolling, and paints only the new ones
- Smooth scrolling regions and detailed mouse events take less work to draw and report

## 2.6.0

### Features

- Closing a window while a program runs in it now asks first. Windows with only a shell prompt, or with ditto, tmux, zellij or screen, still close at once. Turn it off with `window.confirm_close = false`
- New `--app-id`, `--title` and `--working-directory` options set one window's application ID (for a window rule of its own), title and starting directory
- Searching highlights every match on the screen, with the current one in a different color. Change the colors with `colors.search_background` and `colors.search_current_background`
- Password prompts in ditto panes are passed to the input method as password fields, so it types the keys as they are
- Programs can show notifications with kitty's notification protocol, with icons, buttons, urgency and sounds, update or close them later, and hear when you click or close them
- Programs can soft reset the terminal and save and restore the window title, so a full-screen program leaves the shell's title as it found it

### Fixes

- Window titles and notifications with many semicolons in them are no longer cut short, and programs can set or reset any number of palette colors at once
- Sixel images with text written over them no longer fall apart when the font size changes
- Programs that use the kitty keyboard protocol and ask for alternate keys are told which US key was pressed on every layout, including AZERTY, Dvorak and punctuation keys, for shortcuts that go by the key's place
- Programs that read the terminfo entry no longer think jotty supports left and right margins or xterm's reply formats
- Glyphs that did not fit in the glyph cache come back once there is room, instead of staying blank
- With single instance on and `--config` naming a symlink (such as a file home-manager made), a new jotty still finds the running one after the link changes

## 2.5.0

### Features

- Programs such as Vim can tell Ctrl+Enter, Shift+Enter, Ctrl+Tab and similar keys apart from the plain key, with xterm's `modifyOtherKeys`
- On Cyrillic, Greek and other non-Latin keyboard layouts, programs that use the kitty keyboard protocol and ask for alternate keys can tell which Latin letter a key stands for, for shortcuts such as Ctrl+C
- Programs can ask for the mouse position in pixels instead of cells, for smoother dragging, and for the older urxvt and UTF-8 mouse formats
- Clicking in fish's command line moves the cursor there, and clicking a completion in its list picks it
- Sixel images support xterm's display mode, which draws them at the top left of the screen, and the mode that leaves the cursor to the right of an image

### Fixes

- Hints label whole IPv6 addresses with a zone, a prefix length or an IPv4 part, such as `fe80::1%eth0` or `2001:db8::/32`
- Programs can clear the clipboard by copying nothing (OSC 52 with no text), as in xterm
- Text that programs copy to the clipboard (OSC 52) with stray characters in it is still copied, as in xterm
- Sixel images with non-square pixels are no longer squashed
- Files with a line number opened from hints now open at the right line in Helix, VS Code, Zed and Sublime Text too, and at the right column in most editors
- Text being composed with an input method near the end of a line is no longer cut off: it moves left to fit
- Shortcuts such as Ctrl+Shift+C, and Ctrl+R and Ctrl+S in search, work with a Cyrillic, Greek or other non-Latin keyboard layout active
- With `window.blur`, windows opened after the first one are blurred too
- A sixel image could crash jotty; it no longer can
- Kitty graphics: a small compressed or PNG image that unpacks to a huge one no longer freezes every window, and an image larger than the 320 MiB limit is refused
- Search no longer slows down as you keep typing a query that matches nothing
- A notification whose text holds a NUL character is no longer lost, and notifications keep working if connecting to the session bus fails unexpectedly
- Holding Ctrl over a link underlines it again after Ctrl was released and pressed elsewhere
- A character after a no-break space in the same cluster is drawn in its own cell, and double and curly underlines stay inside very short cells
- Programs started in jotty still find the terminfo entries in your own `TERMINFO` directory
- With `--single-instance`, running out of file descriptors no longer makes jotty spin at full CPU
- An empty extension in a `[files]` kind no longer makes every word ending in a dot a file
- `jotty config`: `R` with a filter that matches nothing no longer resets a section you can't see, and Ctrl+C quits while typing a filter

### Performance

- Hints, marking and dragging files, and hovering links with Ctrl no longer freeze every window while they check files on a slow network drive
- Drawing each frame, and following output with a selection or marked files, cost less CPU
- With a sixel image in the history, printing text no longer checks every image
- Large pastes and images drawn by the CPU renderer are faster

## 2.4.0

### Features

- Programs can switch the whole screen to reverse video, swapping the text and background colors
- Hints (Ctrl+Shift+E) also label file paths followed by a line number, such as `src/main.rs:12:5`, and open them in your editor (`terminal.editor`) at that line
- Hints also label hex hashes written in uppercase, such as `1AF659B`
- New `hints.alphabet` option: choose which letters hint labels are made from, for example only the home row
- New `terminal.word_delimiters` option: choose which characters end a word when you double-click to select it
- Vi mode: jump to a character on the line with `f`, `F`, `t` and `T`, and repeat the jump with `;` and `,`
- Text that programs ask to blink now blinks; turn it off with `terminal.text_blink = false`
- Italic text is now slanted with variable fonts that keep the italic style in the same file as the regular one
- Fonts with no bold or italic style get one made from the regular style, so bold and italic text still stands out
- Better support for complex scripts: Arabic letters join up, Indic letters combine into syllables, and accents sit where the font puts them
- New `font.ligatures` option: draw the font's ligatures, such as `->` or `!=`, as one symbol (off by default)
- Emoji made of several characters (families, skin tones), flags and Indic syllables take two cells, in programs that ask for it

### Fixes

- Showing a large image (kitty graphics) no longer freezes every jotty window while the image loads
- `jotty config` keeps a symlinked `overrides.toml` (for example one from a dotfiles repo) as a link when it saves, instead of replacing it with a plain file
- Backspace deletes a whole accented or non-Latin character in programs that read a line at a time, such as `cat`, instead of leaving part of it behind
- Inserting a wide emoji in the middle of a line no longer overwrites the character after it

### Performance

- Colored text, links and sixel images show up faster
- Accented letters, CJK, symbols and box-drawing characters show up faster, and so do characters drawn for the first time
- Text with thousands of different characters shows up faster with the CPU renderer, whose glyph cache can now grow to 16 MiB
- Large output, such as `cat` of a big file or many short lines, is up to 20% faster with both renderers
- Scrollback uses less memory, and scrolling is faster

## 2.3.0

### Features

- Add hints (Ctrl+Shift+E): label links, paths, hashes and IP addresses on
    the screen to copy, open or insert them
- Ctrl+click opens audio files and documents, and opens links on release
- Ctrl+drag files named in the output to other applications; Ctrl+right
    click marks several to drag at once
- Dropping files onto a window types their paths, quoted for the shell
- Programs can write the clipboard with OSC 52 (`terminal.osc52`)
- Notify when a long command finishes in an unfocused window
    (`window.command_notify_after`)
- Show a notice when something is copied (`window.copy_notice`)
- Copy or open a command's output in `terminal.editor`, with
    `terminal.output_click` or the `copy_last_output` and
    `open_last_output` actions
- Add `window.startup_mode`, `window.hide_pointer_while_typing`,
    `terminal.cursor_shape` and `terminal.cursor_blink`; blinking cursor
    styles blink

### Changes

- File kinds from the config win over the built-in ones for an extension
    they share

### Performance

- Windows share fontconfig's configuration, saving about 0.7 MiB each

## 2.2.0

### Features

- Ctrl+letter sends the control character on non-Latin keyboard layouts
- `{count}G` goes to that line in vi mode

### Changes

- Hyperlinks longer than 2 KiB are ignored; empty `shell`, `term` and
    `app_id` mean the default; an invalid `url.regex` is a config error

### Fixes

- Fixed held keys repeating one-shot actions (a new window per repeat)
- Fixed a bell per byte flooding the compositor with attention requests
- Fixed input-method deletions corrupting the search query
- Fixed images of the alternate screen staying in memory after leaving it
- Fixed long stalls on output with many distinct underline colors, links
    or clusters once their tables were full
- Fixed the vte parser taking quadratic time on invalid UTF-8
- Fixed notification bodies escaped for daemons that don't read markup

### Performance

- The glyph atlas grows as a screen needs it, instead of being cleared on
    every frame when a screen doesn't fit, and starts smaller

## 2.1.0

### Features

- Display sixel images
- Add `--single-instance` and `window.single_instance`: new windows open in
    the jotty already running, with the directory and environment of the
    command that asked for them
- Ctrl+Shift+N opens the new window in the same process
- Draw an Adwaita-style title bar, with the window title and buttons, on
    compositors without server-side decorations (GNOME)

## 2.0.0

### Features

- Add `jotty config`, a TUI to try settings live; its changes are saved to
    `$XDG_STATE_HOME/jotty/overrides.toml`, on top of the config file
- Add `jotty config export` (as TOML or `--nix`) and `jotty config reset`
- Show desktop notifications for OSC 9 and OSC 777
- Tell the input method about password prompts

### Changes

- Look for links only near the pointer

### Fixes

- Fixed `gg` ignoring counts, and word motions skipping empty lines in vi mode
- Fixed the renderer redrawing forever when the glyph atlas overflows
- Fixed crashes and hangs on malformed or oversized escape sequences and images
- Fixed several cursor, autowrap, insert and reset bugs
- Fixed legacy key encodings that differed from xterm
- Fixed VS15 being ignored in emoji sequences
- Fixed the config not reloading when given as a bare file name (`-c config.toml`)
- Fixed arguments that aren't UTF-8 being rejected

### Performance

- Faster output, especially for plain ASCII, and smaller cells in memory

## 1.2.0

### Features

- Add a home-manager module that installs jotty and writes its config
- Support the kitty keyboard protocol
- Select a command's output with Ctrl+double click
- Fit Nerd Font icons to their cell, or to two cells when a space follows

## 1.0.0

### Features

- Display images with the kitty graphics protocol
- Bind actions to the mouse wheel
- Add `font.size_step` for changing the font size
- Draw box drawing, braille, block elements and Symbols for Legacy Computing
    procedurally, so they join across cells

### Changes

- Prefer fallback fonts from the primary font's family

### Fixes

- Fixed symbols sticking out of their cell or off the baseline

## 0.1.0

### Features

- First release: Wayland native, CPU and GPU renderers, input methods with
    surrounding text, vi mode, scrollback search, hyperlinks, color emoji,
    reflow, fractional scaling, mouse reporting, OSC 133 shell integration
    and config reload
