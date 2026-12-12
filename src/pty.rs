//! Pseudo-terminal: spawns the child process and exchanges bytes with it.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

use crate::terminfo::{self, Term};

/// Terminal size in cells and pixels, as reported to the child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowSize {
    pub cols: u16,
    pub rows: u16,
    pub width: u16,
    pub height: u16,
}

impl WindowSize {
    fn to_winsize(self) -> libc::winsize {
        libc::winsize {
            ws_row: self.rows,
            ws_col: self.cols,
            ws_xpixel: self.width,
            ws_ypixel: self.height,
        }
    }
}

/// A pseudo-terminal with the child process running in it.
pub struct Pty {
    master: File,
    child: Child,
    /// Input not yet accepted by the (non-blocking) master.
    pending: VecDeque<u8>,
}

fn check(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

fn set_flag(
    fd: BorrowedFd<'_>,
    get: libc::c_int,
    set: libc::c_int,
    flag: libc::c_int,
) -> io::Result<()> {
    let fd = fd.as_raw_fd();
    // SAFETY: fcntl on a valid, owned descriptor.
    unsafe {
        let flags = check(libc::fcntl(fd, get))?;
        check(libc::fcntl(fd, set, flags | flag))?;
    }
    Ok(())
}

/// Turns on IUTF8 for the terminal of `fd`, so that line editing erases a
/// whole UTF-8 character instead of its last byte.
fn set_iutf8(fd: BorrowedFd<'_>) -> io::Result<()> {
    let fd = fd.as_raw_fd();
    // SAFETY: an all-zero termios is a valid value for tcgetattr to fill.
    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: tcgetattr writes into the termios it is given, and tcsetattr
    // only reads it; `fd` is a valid descriptor.
    unsafe {
        check(libc::tcgetattr(fd, &mut termios))?;
        termios.c_iflag |= libc::IUTF8;
        check(libc::tcsetattr(fd, libc::TCSANOW, &termios))?;
    }
    Ok(())
}

/// How much queued input leaves no room for more terminal replies.
const MAX_QUEUED_RESPONSES: usize = 1 << 20;
/// The most of a program's name that is kept.
const MAX_NAME_CHARS: usize = 30;

impl Pty {
    /// Spawns `program` with `args` on a new pseudo-terminal, in `cwd` (or
    /// jotty's current directory) with `env` (or jotty's environment).
    pub fn spawn(
        program: impl AsRef<OsStr>,
        args: &[OsString],
        term: &Term,
        size: WindowSize,
        cwd: Option<&Path>,
        env: Option<&[(OsString, OsString)]>,
    ) -> io::Result<Pty> {
        use std::os::fd::{AsFd, FromRawFd};
        use std::os::unix::process::CommandExt;
        let (mut master, mut slave) = (0, 0);
        let winsize = size.to_winsize();
        // SAFETY: openpty writes two descriptors into the provided pointers.
        check(unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                &winsize,
            )
        })?;
        // Not atomically close-on-exec, but every program jotty starts is
        // forked on this thread, so none can inherit them in between.
        // SAFETY: openpty succeeded, so both descriptors are valid and ours.
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        set_flag(
            master.as_fd(),
            libc::F_GETFD,
            libc::F_SETFD,
            libc::FD_CLOEXEC,
        )?;
        set_flag(
            slave.as_fd(),
            libc::F_GETFD,
            libc::F_SETFD,
            libc::FD_CLOEXEC,
        )?;
        set_iutf8(slave.as_fd())?;

        let mut command = Command::new(program);
        if let Some(env) = env {
            command.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
        }
        if let Some(dir) = cwd {
            command.current_dir(dir);
        }
        command
            .args(args)
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave))
            .env("TERM", &term.name)
            .env("COLORTERM", "truecolor")
            .env("TERM_PROGRAM", "jotty")
            .env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"))
            .env_remove("LINES")
            .env_remove("COLUMNS")
            // Meant for the window that was started with it, and used up.
            .env_remove("XDG_ACTIVATION_TOKEN")
            .env_remove("DESKTOP_STARTUP_ID");
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(|| {
                // Become a session leader with the pty as controlling terminal.
                check(libc::setsid())?;
                check(libc::ioctl(0, libc::TIOCSCTTY, 0))?;
                // Undo signal dispositions a parent may have changed.
                for signal in [
                    libc::SIGCHLD,
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTERM,
                    libc::SIGPIPE,
                ] {
                    libc::signal(signal, libc::SIG_DFL);
                }
                Ok(())
            });
        }
        if let Some(dir) = &term.terminfo {
            let var = |name: &str| match env {
                Some(env) => env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()),
                None => std::env::var_os(name),
            };
            let user = var("TERMINFO");
            let dirs = var("TERMINFO_DIRS");
            if let Some(dirs) = terminfo::kept_dirs(dir, user.as_deref(), dirs.as_deref()) {
                command.env("TERMINFO_DIRS", dirs);
            }
            command.env("TERMINFO", dir);
        }
        // Before spawning: failing after it would leave the child behind.
        set_flag(
            master.as_fd(),
            libc::F_GETFL,
            libc::F_SETFL,
            libc::O_NONBLOCK,
        )?;
        let child = command.spawn()?;
        Ok(Pty {
            master: File::from(master),
            child,
            pending: VecDeque::new(),
        })
    }

    #[must_use]
    pub fn fd(&self) -> BorrowedFd<'_> {
        use std::os::fd::AsFd;
        self.master.as_fd()
    }

    /// Reads child output. Returns `WouldBlock` when nothing is available.
    /// Once the child has exited, Linux reports `EIO`.
    #[cfg(test)]
    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::io::Read;
        self.master.read(buf)
    }

    /// Queues input for the child and writes as much as possible right away.
    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.pending.extend(data);
        self.flush()
    }

    /// Queues a reply to a query in the program's output, unless too much
    /// is waiting already: a program that floods queries without reading
    /// its input would otherwise grow the queue forever. What the user
    /// types and pastes goes through [`Pty::write`] and is never dropped.
    pub fn write_response(&mut self, data: &[u8]) -> io::Result<()> {
        if self.pending.len() + data.len() > MAX_QUEUED_RESPONSES {
            log::debug!("the program isn't reading; dropping a terminal reply");
            return Ok(());
        }
        self.write(data)
    }

    /// Forgets queued input, when the pty can't take it any more.
    pub fn discard_pending(&mut self) {
        self.pending.clear();
    }

    /// Writes queued input. Leaves the rest queued if the pty is full.
    pub fn flush(&mut self) -> io::Result<()> {
        use std::io::Write;
        while !self.pending.is_empty() {
            let (chunk, _) = self.pending.as_slices();
            match self.master.write(chunk) {
                Ok(n) => {
                    self.pending.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Whether some input is still waiting for the child to read it.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Tells the child the new window size (it gets SIGWINCH).
    pub fn resize(&self, size: WindowSize) -> io::Result<()> {
        let winsize = size.to_winsize();
        // SAFETY: TIOCSWINSZ reads a winsize struct.
        check(unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &winsize) })?;
        Ok(())
    }

    /// The current directory of the program in the foreground (the shell,
    /// or what it runs), for resolving relative paths it printed.
    #[must_use]
    pub fn foreground_cwd(&self) -> Option<PathBuf> {
        // SAFETY: tcgetpgrp only reads the terminal's foreground group.
        let group = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        // The group's leader may be gone while the group lives on.
        let cwd = |pid: u32| std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
        (group > 0)
            .then(|| cwd(group as u32))
            .flatten()
            .or_else(|| cwd(self.child.id()))
    }

    /// What runs in the foreground: the child, usually a shell, or what it
    /// started. `None` if nothing does.
    #[must_use]
    pub fn foreground(&self) -> Option<Foreground> {
        // SAFETY: tcgetpgrp only reads the terminal's foreground group.
        let group = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        let group = u32::try_from(group).ok().filter(|&g| g > 0)?;
        Some(Foreground {
            is_child: group == self.child.id(),
            name: program_name(group),
        })
    }

    /// Whether the program is reading a password: echo is off while the
    /// terminal still edits lines, as `sudo`, `passwd` and `ssh` set it.
    /// Full-screen programs (and multiplexers such as zellij) turn off line
    /// editing as well, so they don't count.
    #[must_use]
    pub fn password_input(&self) -> bool {
        // SAFETY: an all-zero termios is a valid value for tcgetattr to fill.
        let mut termios: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: tcgetattr writes into the termios it is given; on a pty
        // master it reports the settings of the slave side.
        if unsafe { libc::tcgetattr(self.master.as_raw_fd(), &mut termios) } != 0 {
            return false;
        }
        termios.c_lflag & libc::ECHO == 0 && termios.c_lflag & libc::ICANON != 0
    }

    /// The child's exit status, if it has exited; never blocks.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // A child already reaped has no pid of its own any more: it may
        // belong to another process by now.
        if !matches!(self.child.try_wait(), Ok(None)) {
            return;
        }
        // Closing the master sends SIGHUP to the session; make sure it goes away.
        // SAFETY: plain kill(2) on our own child, which hasn't been reaped.
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGHUP);
        }
        // Not waiting for it here: the window must close at once, while
        // other windows go on, so a thread reaps it once it has exited.
        if let Ok(Some(_)) | Err(_) = self.child.try_wait() {
            return;
        }
        let pid = self.child.id() as libc::pid_t;
        let reaper = std::thread::Builder::new()
            .name("reap-child".into())
            .spawn(move || {
                // SAFETY: waitpid on our own child, which nothing else waits
                // for: the `Child` is dropped with the `Pty` and never waited
                // on again.
                unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
            });
        if let Err(e) = reaper {
            log::debug!("cannot reap the child: {e}");
        }
    }
}

/// The program in the foreground of a pty; see [`Pty::foreground`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Foreground {
    /// It is the pty's own child, not something that child started.
    pub is_child: bool,
    /// Its name, if it can be told.
    pub name: Option<String>,
}

/// The name process `pid` was started by. Its `comm` isn't used: that of a
/// program wrapped by Nix is `.name-wrapped`.
fn program_name(pid: u32) -> Option<String> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let program = cmdline.split(|&b| b == 0).next()?;
    let name = String::from_utf8_lossy(program.rsplit(|&b| b == b'/').next()?);
    // A login shell's starts with `-`.
    let name: String = name
        .trim_start_matches('-')
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_CHARS)
        .collect();
    (!name.is_empty()).then_some(name)
}

/// The program to run when none is given: `$SHELL`, then `/bin/sh`.
#[must_use]
pub fn default_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/sh".into())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    const SIZE: WindowSize = WindowSize {
        cols: 80,
        rows: 24,
        width: 800,
        height: 480,
    };

    /// Reads everything until the child closes the pty.
    fn read_to_end(pty: &mut Pty) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut out = Vec::new();
        let mut buf = [0; 4096];
        while Instant::now() < deadline {
            match pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(_) => break, // EIO: the child hung up.
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn xterm() -> Term {
        Term {
            name: "xterm-256color".into(),
            terminfo: None,
        }
    }

    fn sh(script: &str) -> Pty {
        sh_with(script, &xterm())
    }

    fn sh_with(script: &str, term: &Term) -> Pty {
        Pty::spawn(
            "/bin/sh",
            &["-c".into(), script.into()],
            term,
            SIZE,
            None,
            None,
        )
        .unwrap()
    }

    #[test]
    fn replies_are_dropped_when_the_program_doesnt_read() {
        let mut pty = sh("sleep 5");
        let reply = [b'x'; 4096];
        for _ in 0..1000 {
            pty.write_response(&reply).unwrap();
        }
        assert!(pty.pending.len() <= MAX_QUEUED_RESPONSES);
        // What the user types still queues up, past the limit. It is more
        // than the kernel's buffer can take, however much of that is free.
        pty.write(&vec![b'x'; 2 * MAX_QUEUED_RESPONSES]).unwrap();
        assert!(pty.pending.len() > MAX_QUEUED_RESPONSES);
    }

    #[test]
    fn exports_terminfo_location() {
        let term = Term {
            name: "jotty".into(),
            terminfo: Some("/some/terminfo".into()),
        };
        let mut pty = sh_with("echo \"$TERM:$TERMINFO\"", &term);
        assert!(read_to_end(&mut pty).contains("jotty:/some/terminfo"));
    }

    #[test]
    fn runs_child_with_environment() {
        let mut pty = sh("echo \"$TERM $COLORTERM\"");
        assert!(read_to_end(&mut pty).contains("xterm-256color truecolor"));
    }

    #[test]
    fn runs_in_the_given_directory_with_the_given_environment() {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let env = [
            ("FOO".into(), "bar".into()),
            ("XDG_ACTIVATION_TOKEN".into(), "used".into()),
            ("PATH".into(), "/bin:/usr/bin".into()),
        ];
        let script = "echo \"[$FOO|$XDG_ACTIVATION_TOKEN|$HOME|$(pwd)]\"";
        let args = ["-c".into(), script.into()];
        let mut pty = Pty::spawn("/bin/sh", &args, &xterm(), SIZE, Some(&dir), Some(&env)).unwrap();
        let out = read_to_end(&mut pty);
        assert!(out.contains(&format!("[bar|||{}]", dir.display())), "{out}");
    }

    #[test]
    fn child_sees_window_size() {
        let mut pty = sh("stty size");
        assert!(read_to_end(&mut pty).contains("24 80"));
    }

    #[test]
    fn resize_is_visible_to_child() {
        let mut pty = sh("read _; stty size");
        pty.resize(WindowSize {
            cols: 100,
            rows: 30,
            ..SIZE
        })
        .unwrap();
        pty.write(b"\n").unwrap();
        assert!(read_to_end(&mut pty).contains("30 100"));
    }

    /// Waits until the child prints `marker`, so its tty settings are in place.
    fn wait_for(pty: &mut Pty, marker: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while !String::from_utf8_lossy(&out).contains(marker) {
            assert!(Instant::now() < deadline, "no {marker:?} from the child");
            match pty.read(&mut buf) {
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("{e}"),
            }
        }
    }

    #[test]
    fn password_input_is_echo_off_with_line_editing() {
        let mut pty = sh("echo ready; read _");
        wait_for(&mut pty, "ready");
        assert!(!pty.password_input());

        let mut pty = sh("stty -echo; echo ready; read _");
        wait_for(&mut pty, "ready");
        assert!(pty.password_input());

        // Raw mode, as full-screen programs and multiplexers use.
        let mut pty = sh("stty raw -echo; echo ready; read _");
        wait_for(&mut pty, "ready");
        assert!(!pty.password_input());
    }

    #[test]
    fn foreground_is_the_child_or_what_it_started() {
        let mut pty = sh("echo ready; read _");
        wait_for(&mut pty, "ready");
        let foreground = pty.foreground().unwrap();
        assert!(foreground.is_child);
        assert_eq!(foreground.name.as_deref(), Some("sh"));

        // With job control, a command gets a process group of its own.
        let mut pty = sh("set -m; sh -c 'echo ready; exec sleep 10'; :");
        wait_for(&mut pty, "ready");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let foreground = pty.foreground().unwrap();
            assert!(!foreground.is_child);
            if foreground.name.as_deref() == Some("sleep") {
                break;
            }
            assert!(Instant::now() < deadline, "{foreground:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn foreground_cwd_is_the_directory_of_the_foreground_program() {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let args = ["-c".into(), "echo ready; read _".into()];
        let mut pty = Pty::spawn("/bin/sh", &args, &xterm(), SIZE, Some(&dir), None).unwrap();
        wait_for(&mut pty, "ready");
        assert_eq!(pty.foreground_cwd(), Some(dir));
    }

    #[test]
    fn dropping_the_pty_hangs_up_and_reaps_the_child() {
        let mut pty = sh("echo ready; exec sleep 30");
        wait_for(&mut pty, "ready");
        let pid = pty.child.id() as libc::pid_t;
        drop(pty);
        // The child dies of SIGHUP and the reaper thread collects it, after
        // which the pid no longer exists. A zombie would still answer.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            // SAFETY: signal 0 only checks that the process exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                break;
            }
            assert!(Instant::now() < deadline, "the child is still there");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn input_reaches_child() {
        let mut pty = sh("read line; echo \"got:$line\"");
        pty.write(b"hello\n").unwrap();
        assert!(!pty.has_pending());
        assert!(read_to_end(&mut pty).contains("got:hello"));
    }

    #[test]
    fn erase_removes_a_whole_multibyte_character() {
        let mut pty = sh("read line; echo \"got:$line\"");
        pty.write("aé\x7fb\n".as_bytes()).unwrap();
        let out = read_to_end(&mut pty);
        assert!(out.contains("got:ab"), "{out:?}");
    }

    #[test]
    fn child_has_controlling_terminal() {
        let mut pty = sh("tty");
        assert!(read_to_end(&mut pty).contains("/dev/pts/"));
    }

    #[test]
    fn reports_exit_status() {
        let mut pty = sh("exit 3");
        read_to_end(&mut pty);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = pty.try_wait().unwrap() {
                assert_eq!(status.code(), Some(3));
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn spawn_failure_is_an_error() {
        assert!(Pty::spawn("/nonexistent/program", &[], &xterm(), SIZE, None, None).is_err());
    }
}
