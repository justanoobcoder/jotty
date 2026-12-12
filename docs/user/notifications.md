# Notifications

While jotty's window isn't focused, it shows the desktop notifications
programs ask for. Clicking one brings you back to the window.

```toml
[window]
notifications = true
command_notify_after = 30
bell_urgent = true
```

| Key | Default | Description |
| --- | --- | --- |
| `notifications` | `true` | Show notifications from programs and for long commands. |
| `command_notify_after` | `10` | Notify when a command that ran at least this many seconds finishes. `0` turns it off. |
| `bell_urgent` | `true` | Mark the window urgent when a program rings the bell. |

## From programs and scripts

Programs send notifications with an escape sequence. To be told when a
command finishes:

```sh
make; printf '\e]777;notify;make;finished with status %d\a' $?
```

A message without a title works too (OSC 9, as iTerm2 does). A message that
starts with a number is not shown:

```sh
printf '\e]9;%s\a' 'make finished'
```

jotty also speaks kitty's [notification protocol](https://sw.kovidgoyal.net/kitty/desktop-notifications/)
(OSC 99), which `kitten notify` uses.
With it, a program can give a notification an icon (by name, or as a PNG,
JPEG or GIF image), buttons, an urgency, a sound and a time after which it
closes; update or close a notification it showed; and hear when one is
clicked or closed:

```sh
printf '\e]99;i=build:d=0;make\e\\'
printf '\e]99;i=build:p=body;finished with status %d\e\\' $?
```

Like the others, these notifications only show while the window isn't
focused, even when the program asks for them always (`o=always`); one that
asks for `o=invisible` only shows while the compositor says the window
can't be seen. jotty tells programs so when they ask what it supports.

## Long commands

With [shell integration](shell-integration.md), jotty tells you when a
command that ran for `command_notify_after` seconds or more finishes while
you're in another window. The notification shows the command, how long it
took and whether it failed.

This doesn't work inside zellij or tmux.
