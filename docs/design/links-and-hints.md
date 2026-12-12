# Links, files and hints (`links.rs`, `hints.rs`)

**URLs** are recognized by their scheme (`https://`, `file://`, `ssh://`,
`git://`, `mailto:`, ...) and may wrap across rows. Trailing punctuation
and unmatched closing brackets are left out, so `(see https://x.org/a).`
opens `https://x.org/a`. `url.regex` patterns are matched against the line
under the pointer; an invalid one is a config error: a reload keeps the
old settings, startup falls back to the defaults, and with `--config` jotty
refuses to start. A link opens when the button is released, unless the
pointer moved.

**Files.** A path is absolute, starts with `~/`, or is relative to the
current directory of the foreground program; names `ls` quotes for spaces
work too, and only files that exist are links. Extensions match
case-insensitively. When an extension is in several kinds, kinds added
under new names win over the built-in ones, and otherwise the first kind
in alphabetical order wins; a built-in kind keeps its place even when
changed. Ctrl+drag takes the whitespace-delimited word under the pointer,
or the single-quoted name around it, dropping a trailing `ls -F` indicator
(`/`, `*`, `@`, `=`, `|`) if needed. Marks keep the path they had when made, even
after a `cd`; if a marked file is gone when dragged, nothing is dragged.
Dropped links are typed like paths, and dropped text is pasted as it is;
files dragged out of a window aren't taken back by it.

**Hints** label, in this order of precedence where targets overlap: links
(as Ctrl+click finds them), `hints.regex` matches, IPv6 and IPv4 addresses
(with a `/24` prefix length or a `:8080` port), SRI hashes (`sha256-…=` of
the right length for md5, sha1, sha256 or sha512), paths starting with
`/`, `~/`, `./` or `../`, Nix base-32 hashes (52 characters), UUIDs, hex
hashes of 7 to 128 characters in one case with both letters and digits
(`1af659b` or `1AF659B`, not `deadbeef` or `1aF659b`), and names of
existing files. So in `/nix/store/<hash>-name` the path wins over the
hash. Paths and names may end in a line number and a column
(`src/main.rs:12:5`, `x.c:12:` without the final colon). The newest output
gets the shortest labels. Whether a target names a file is checked again
when it is opened; one with a line number opens in `terminal.editor` at
its line and column, in the form that editor takes (`editor::open_at`), in
a new window (`hints::split_line`, `TermWindow::open_file_in_editor`).
Copying a link gives its target (the URL of a hyperlink, the absolute path
of a file). Output keeps arriving while the labels are up:
targets move with their text, those whose text changes are dropped, and a
resize takes the labels down.

**Checking names off the event loop.** Hints and a sweep that marks files
may check thousands of names, and a slow network mount would stall every
window. Both run twice. The first run answers each name from
`TermWindow::fs_lookups` and gathers the ones it lacks; a thread looks
those up (`look_up_paths`) and sends the answers back over a channel.
The second run (`Lookup::Final`) has them, and takes a name it still
lacks as missing: one from output that came meanwhile, or one a sweep
reaches only because a name that now resolves took fewer of its 10000
tries. A window runs one lookup thread at most, as one stuck on a dead
mount never returns: a newer request replaces the one waiting and starts
again with the running job's answers. A sweep waiting for answers follows
its text as output scrolls, and is dropped when its text is gone or the
grid changes; hints that come back while search, vi mode or other hints
are up are dropped too. Clicking to mark one file, opening a target from
hints and Ctrl+dragging run the same way (`FsWait`): opening goes on only
while the same target is picked, and a drag only while its button is
held, as its serial is that of the press. Ctrl+hover has its own check,
apart from these, so that moving the pointer doesn't replace a request:
the last path checked (`ResolvedPath`) is checked again after a second,
keeping its old answer meanwhile, and a new one is no link until a
thread answers; then the link is looked for again. One check runs at a
time, and the link is looked for again when it answers, which checks the
path under the pointer then.
