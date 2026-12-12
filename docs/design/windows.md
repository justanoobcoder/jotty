# Windows

## Windows and single instance (`app.rs`, `instance.rs`)

One process can have several windows. `App` holds what they share: the
Wayland globals, the seat's keyboard, pointer, clipboard and text input,
the config, the link patterns and the session bus. Each `TermWindow` holds
its surface, renderer, terminal, pty and the input state that belongs to
it (selection, search, vi mode, preedit). Events that name a surface
(configure, frame callbacks, pointer events, keyboard and text-input
`enter`) go to that surface's window; keys go to the window with keyboard
focus, and input method events to the one the input method entered. Loop
sources (the pty, timers, pastes) carry their window's id and remove
themselves once it is gone. What a window asks of the whole application
(a reload, a new window) is queued and done after the event, so no handler
holds a window while the list changes. A window closes when its child hangs
up or the compositor asks; jotty exits after the last one, with that
window's exit status. Each window loads its own fonts and glyph atlas;
the font files' mappings and fontconfig's configuration are shared.

**Single instance.** With `--single-instance`, `main.rs` calls
`instance::start` before connecting to Wayland. Under a lock file
(`flock`), so that two jottys starting at once take turns, it connects to
`$XDG_RUNTIME_DIR/jotty-<display>-<config>.sock`, where `<config>` is an
FNV-1a hash of the absolute `--config` path (or `default`), with `..`
resolved but symlinks not followed. `..` is resolved as text, so after a
symlinked directory (`~/x/link/../jotty.toml`) it can name another file
than the one opened. If a jotty answers, this one sends a
request: a magic, a version, and length-prefixed byte strings for the directory, the environment and the command, which
needn't be UTF-8, and the application ID and title if `--app-id` and
`--title` gave them. The running jotty reads it from a non-blocking
socket in its event loop, opens a window with that directory and
environment (taking `XDG_ACTIVATION_TOKEN` from it to activate the window),
and replies with a status byte. If no jotty answers (no socket, or one
whose owner died), this one removes the stale file, binds the socket and
serves. When it exits, it removes the socket only if the file is still
the one it created.

The later jotty exits with status 0 once the window is open, or prints the
error and exits with 1 if it can't be (no such program, say). The running
jotty exits when its last window closes, with that window's exit status,
and the next jotty to start becomes the new instance. A jotty of another
version doesn't join, and opens a window of its own.

## Window and scaling (`app.rs`)

The window is an `xdg_toplevel` that asks for server-side decorations. When
the compositor wants client-side ones instead (GNOME has no
`xdg-decoration`), jotty adds an `AdwaitaFrame` from sctk-adwaita: a title bar
(with the window title), borders and shadows drawn into synced subsurfaces placed around the window's surface,
at negative offsets, so the terminal surface and the renderers are
unchanged. The window geometry and minimum size include the frame, and the
configured size minus the frame is the terminal's. Pointer events on the
frame's surfaces (found through their parent surface) go to the frame,
which answers with a move, resize, window menu, minimize, maximize or
close. The frame draws, when dirty, just before the renderer commits the
window. The first configure sets the logical size; the grid size is
`(physical size − 2·padding) / cell size`. With `wp-fractional-scale-v1` and
`wp-viewporter`, the scale is the compositor's preferred fractional scale:
the buffer is `round(logical size × scale)` pixels and the viewport maps it
to the logical size. Otherwise integer scales come from SCTK's
`scale_factor_changed`, and jotty sets the buffer scale. Either way, it
re-rasterizes the font at `size × 96/72 × scale` pixels per em, resizes
the EGL window (or drops the shared-memory buffers of the old size), and
reports the new grid size to the child with `TIOCSWINSZ`.

**Closing.** When the compositor or the frame's button asks to close the
window, `TermWindow::request_close` looks at the pty's foreground process
group (`Pty::foreground`). With `window.confirm_close`, a dialog asks first
when that group isn't the shell's, or when the window runs a command
instead of a shell, unless the program is a multiplexer (known by the name
in its `argv[0]`). The dialog is drawn by the renderer in the middle of the window,
not as a Wayland window, which couldn't choose its place. While it is up,
keys, input method text, clicks and the wheel go no further than it. A
second request doesn't close the window, because the compositor's key
binding may repeat. A child that hangs up closes the window without asking.

When the bell rings while the window is unfocused and `window.bell_urgent`
is set, jotty requests an `xdg-activation` token without an input serial
and activates its own surface with it; compositors show such a request as
urgency rather than moving focus. It asks once until the window is focused
again.

When a link is opened, jotty requests an `xdg-activation` token with the
click's serial and starts the launcher once it arrives, with the token in
`XDG_ACTIVATION_TOKEN` and `DESKTOP_STARTUP_ID`, so that the window it
opens may take the focus. Without `xdg-activation`, the launcher starts
at once, with those variables removed.

Notifications (OSC 9, OSC 777, OSC 99, and a command that ran for at least
`window.command_notify_after` seconds, as shell integration reports it) are
shown only while the window is unfocused and `window.notifications` is set,
at most 4 at once and then one every 2 seconds. They go to the notification
daemon through
`notify.rs`, a small D-Bus client: on the first notification it connects
to the session bus (SASL `EXTERNAL`), says `Hello`, subscribes to the
daemon's signals with `AddMatch`, and adds the socket to the event loop. It
then sends `Notify` with a `default` action and remembers the id the reply
carries, with the window that asked for it. When that notification is
clicked, the daemon sends `ActivationToken` and `ActionInvoked`, and jotty
activates that window's surface with the token, which moves focus because the token came from the click. A
daemon without activation tokens gets the urgency request instead. Signals
are accepted only from the bus name that answered the `Notify` call. If the
bus goes away, jotty connects again on the next notification; while it
connects, up to 4 notifications wait.

OSC 99 notifications add to this. One with `o=invisible` also waits for the
compositor to mark the window `suspended`. `Notify` gets the program's
application name and icon name, its buttons as actions numbered from 1
(and no `default` action when the program wants neither focus nor
reports), and the `urgency`, `sound-name` or `suppress-sound`, `category`
and `image-data` hints. `notify.rs` remembers each one's window and
identifier: a notification with the identifier of one still shown replaces
it (`replaces_id`), and one sent before the first's id came waits for it.
`p=close` calls `CloseNotification`, `p=alive` lists the identifiers still
shown or on their way. Clicks are reported (`OSC 99 ; i=id ; ST`, or with
the button's number) when the program asked with `a=report`, and
`NotificationClosed` as `OSC 99 ; i=id:p=close ; ST` with `c=1`; without
an identifier, `i=0`. A timeout `w` goes to the daemon, and a calloop timer
also closes the notification then.

For transparency, `app.rs` also sets a whole-surface opaque region when the
opacity is 1.0. When `window.blur` is set, it asks
`ext_background_effect_manager_v1` for a blur region once the compositor has
advertised that capability, and for each window opened after that. Both regions are larger than any window and
clipped by the compositor, so resizing never has to update them.
