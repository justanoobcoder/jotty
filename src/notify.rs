//! Desktop notifications through `org.freedesktop.Notifications`, with a
//! small D-Bus client of its own: it authenticates to the session bus,
//! calls `Notify`, and reads the signals that say a notification was
//! clicked or closed, so the window can be focused with the activation
//! token that came with the click, and the program told.
//!
//! [`Bus::connect`] blocks, so it runs on a thread of its own. The connected
//! bus is non-blocking and belongs to the event loop: what the socket can't
//! take yet stays in a bounded queue, so a hung bus or daemon can't freeze
//! the window.

use std::collections::VecDeque;
use std::io;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[cfg(test)]
use crate::terminal::IconData;
use crate::terminal::{Icon, Notification, Sound, Urgency};

const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";

/// How long a write to the bus, or the authentication, may take.
const TIMEOUT: Duration = Duration::from_secs(1);
/// Larger messages are a broken bus; the messages jotty receives are tiny.
const MAX_MESSAGE: usize = 1 << 20;
/// Notifications remembered for their clicks. A daemon that never reports
/// closing them would otherwise grow the list forever. Past it the oldest
/// is forgotten: its clicks and close aren't reported, it isn't listed as
/// alive, and jotty no longer closes it at its program's timeout (the
/// daemon still does, as it was told).
const MAX_SHOWN: usize = 32;
/// Bytes of messages waiting for the socket; past it, notifications get
/// dropped.
const MAX_OUTGOING: usize = 1 << 16;
/// Notifications that can be shown at once after a quiet time...
const NOTIFICATION_BURST: f64 = 4.0;
/// ...and how fast that allowance comes back.
const NOTIFICATIONS_PER_SECOND: f64 = 0.5;

const METHOD_CALL: u8 = 1;
const METHOD_RETURN: u8 = 2;
const ERROR: u8 = 3;
const SIGNAL: u8 = 4;
const NO_REPLY_EXPECTED: u8 = 1;

/// Something the window should do after reading the bus. `tag` is the
/// one given to [`Bus::notify`], `id` the program's identifier for the
/// notification.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// A notification was clicked: focus the window it was shown for, with
    /// the activation token the daemon sent, if it sent one.
    Activate { tag: u32, token: Option<String> },
    /// A notification whose program wants to hear of clicks was clicked:
    /// the notification itself (`button: None`) or a button, from 1.
    Clicked {
        tag: u32,
        id: Option<String>,
        button: Option<u32>,
    },
    /// A notification whose program wants to hear of it closed.
    Closed { tag: u32, id: Option<String> },
}

/// What jotty remembers of a notification it asked for.
#[derive(Clone, Debug)]
struct Meta {
    tag: u32,
    id: Option<String>,
    focus: bool,
    report: bool,
    report_close: bool,
    /// When jotty closes it, if the program gave a time.
    expires: Option<Instant>,
}

impl Meta {
    fn new(tag: u32, notification: &Notification, now: Instant) -> Self {
        Meta {
            tag,
            id: notification.id.clone(),
            focus: notification.focus,
            report: notification.report,
            report_close: notification.report_close,
            expires: notification
                .expire_ms
                .filter(|&ms| ms > 0)
                .map(|ms| now + Duration::from_millis(ms.into())),
        }
    }

    fn is(&self, tag: u32, id: &str) -> bool {
        self.tag == tag && self.id.as_deref() == Some(id)
    }
}

/// A notification that replaces one whose id isn't known yet.
struct Update {
    app_id: String,
    summary: String,
    notification: Notification,
}

/// A `Notify` call whose reply (the notification's id) is due.
struct Pending {
    serial: u32,
    meta: Meta,
    /// Closed before its id came: closed as soon as it comes.
    close: bool,
    /// Updated before its id came: replaced as soon as it comes.
    update: Option<Box<Update>>,
}

struct Shown {
    id: u32,
    meta: Meta,
    /// The daemon's unique bus name; only it may report on the notification.
    sender: String,
    token: Option<String>,
    /// jotty asked the daemon to close it. A notification with its
    /// identifier is then a new one: the daemon may report the close after
    /// reusing the id for a replacement.
    closing: bool,
}

/// Limits how many notifications a program can put on the desktop over
/// time, however it splits them across reads of the pty.
#[derive(Debug)]
pub struct RateLimit {
    allowance: f64,
    updated: Instant,
}

impl RateLimit {
    /// A limit that starts with the whole burst allowed.
    #[must_use]
    pub fn new(now: Instant) -> Self {
        RateLimit {
            allowance: NOTIFICATION_BURST,
            updated: now,
        }
    }

    /// Whether one more notification may be shown at `now`.
    pub fn allow(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        self.allowance =
            (self.allowance + elapsed * NOTIFICATIONS_PER_SECOND).min(NOTIFICATION_BURST);
        self.updated = now;
        if self.allowance < 1.0 {
            return false;
        }
        self.allowance -= 1.0;
        true
    }
}

/// A connection to the D-Bus session bus, for desktop notifications and
/// the activation of a clicked one.
pub struct Bus {
    stream: UnixStream,
    serial: u32,
    received: Vec<u8>,
    /// Messages the socket couldn't take yet.
    outgoing: VecDeque<u8>,
    pending: VecDeque<Pending>,
    shown: VecDeque<Shown>,
    /// The serial of the `GetCapabilities` call, until its reply comes.
    capabilities: Option<u32>,
    /// Whether the daemon reads the body as markup, so that `<` and `&`
    /// must be escaped. Assumed until it says otherwise.
    body_markup: bool,
}

impl Bus {
    /// Connects to the session bus and subscribes to the notification
    /// daemon's signals.
    pub fn connect() -> io::Result<Bus> {
        let mut stream = connect_session()?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        authenticate(&mut stream)?;
        let mut bus = Bus {
            stream,
            serial: 0,
            received: Vec::new(),
            outgoing: VecDeque::new(),
            pending: VecDeque::new(),
            shown: VecDeque::new(),
            capabilities: None,
            body_markup: true,
        };
        // The bus requires Hello first; its reply (our unique name) and the
        // NameAcquired signal that follows are ignored.
        bus.call(BUS, BUS_PATH, BUS, "Hello", "", &[], NO_REPLY_EXPECTED)?;
        let rule = format!("type='signal',interface='{NOTIFICATIONS}',path='{NOTIFICATIONS_PATH}'");
        let mut body = Writer::default();
        body.str(&rule);
        bus.call(
            BUS,
            BUS_PATH,
            BUS,
            "AddMatch",
            "s",
            &body.buf,
            NO_REPLY_EXPECTED,
        )?;
        // A daemon without `body-markup` shows the body as it is, so it
        // must not be escaped for it.
        let serial = bus.call(
            NOTIFICATIONS,
            NOTIFICATIONS_PATH,
            NOTIFICATIONS,
            "GetCapabilities",
            "",
            &[],
            0,
        )?;
        bus.capabilities = Some(serial);
        // Everything is written: the timeouts above let these block.
        bus.stream.set_nonblocking(true)?;
        Ok(bus)
    }

    /// Writes queued messages, as far as the socket takes them. An error
    /// means the connection is gone.
    pub fn flush(&mut self) -> io::Result<()> {
        use std::io::Write;
        while !self.outgoing.is_empty() {
            let (chunk, _) = self.outgoing.as_slices();
            match self.stream.write(chunk) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.outgoing.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Whether messages wait for the socket to take them.
    #[must_use]
    pub fn has_outgoing(&self) -> bool {
        !self.outgoing.is_empty()
    }

    /// The socket, for the event loop to watch.
    pub fn socket(&self) -> io::Result<UnixStream> {
        self.stream.try_clone()
    }

    /// Shows a notification with `summary` as its title; `tag` comes back
    /// with its events to tell which window asked for it. One with the
    /// identifier of a notification of that tag still shown replaces it.
    /// It is dropped when the bus isn't keeping up.
    pub fn notify(
        &mut self,
        tag: u32,
        app_id: &str,
        summary: &str,
        notification: &Notification,
    ) -> io::Result<()> {
        if self.outgoing.len() >= MAX_OUTGOING {
            log::warn!("the session bus isn't reading; dropping a notification");
            return Ok(());
        }
        let mut replaces = 0;
        if let Some(id) = &notification.id {
            // Its id isn't known yet: replaced once it is.
            if let Some(pending) = self.pending.iter_mut().find(|p| p.meta.is(tag, id)) {
                pending.close = false;
                pending.update = Some(Box::new(Update {
                    app_id: app_id.to_owned(),
                    summary: summary.to_owned(),
                    notification: notification.clone(),
                }));
                return Ok(());
            }
            if let Some(shown) = self.shown.iter().find(|s| s.meta.is(tag, id) && !s.closing) {
                replaces = shown.id;
            }
        }
        self.send_notify(tag, app_id, summary, notification, replaces)
    }

    fn send_notify(
        &mut self,
        tag: u32,
        app_id: &str,
        summary: &str,
        notification: &Notification,
        replaces: u32,
    ) -> io::Result<()> {
        let body = if self.body_markup {
            escape_markup(&notification.body)
        } else {
            notification.body.clone()
        };
        let message = notify_body(app_id, summary, &body, notification, replaces);
        let serial = self.call(
            NOTIFICATIONS,
            NOTIFICATIONS_PATH,
            NOTIFICATIONS,
            "Notify",
            "susssasa{sv}i",
            &message,
            0,
        )?;
        if self.pending.len() == MAX_SHOWN {
            self.pending.pop_front();
        }
        self.pending.push_back(Pending {
            serial,
            meta: Meta::new(tag, notification, Instant::now()),
            close: false,
            update: None,
        });
        Ok(())
    }

    /// Closes the notification of `tag` with the program's identifier
    /// `id`, if it is still shown.
    pub fn close(&mut self, tag: u32, id: &str) -> io::Result<()> {
        if let Some(pending) = self.pending.iter_mut().find(|p| p.meta.is(tag, id)) {
            pending.close = true;
            pending.update = None;
            pending.meta.expires = None;
        }
        let mut shown = Vec::new();
        for s in &mut self.shown {
            if s.meta.is(tag, id) {
                s.closing = true;
                s.meta.expires = None;
                shown.push(s.id);
            }
        }
        for id in shown {
            self.close_notification(id)?;
        }
        Ok(())
    }

    fn close_notification(&mut self, id: u32) -> io::Result<()> {
        // A program repeating `p=close` until the daemon reports the close
        // can't grow the queue.
        if self.outgoing.len() >= MAX_OUTGOING {
            return Ok(());
        }
        let mut body = Writer::default();
        body.u32(id);
        self.call(
            NOTIFICATIONS,
            NOTIFICATIONS_PATH,
            NOTIFICATIONS,
            "CloseNotification",
            "u",
            &body.buf,
            NO_REPLY_EXPECTED,
        )?;
        Ok(())
    }

    /// The program's identifiers of the notifications of `tag` still shown
    /// (or on their way).
    #[must_use]
    pub fn alive(&self, tag: u32) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        let metas = self.shown.iter().filter(|s| !s.closing).map(|s| &s.meta);
        let pending = self.pending.iter().filter(|p| !p.close).map(|p| &p.meta);
        for meta in metas.chain(pending) {
            if meta.tag == tag
                && let Some(id) = &meta.id
                && !ids.contains(id)
            {
                ids.push(id.clone());
            }
        }
        ids
    }

    /// When the next notification is due to close by its program's timeout.
    #[must_use]
    pub fn next_expiry(&self) -> Option<Instant> {
        let metas = self.shown.iter().map(|s| &s.meta);
        metas
            .chain(self.pending.iter().map(|p| &p.meta))
            .filter_map(|m| m.expires)
            .min()
    }

    /// Closes the notifications whose time ran out by `now`. One whose close
    /// doesn't fit in a full queue isn't tried again; the daemon closes it
    /// at the same time anyway.
    pub fn expire(&mut self, now: Instant) -> io::Result<()> {
        for pending in &mut self.pending {
            if pending.meta.expires.is_some_and(|at| at <= now) {
                pending.meta.expires = None;
                pending.close = true;
                pending.update = None;
            }
        }
        let mut due = Vec::new();
        for shown in &mut self.shown {
            if shown.meta.expires.is_some_and(|at| at <= now) {
                shown.meta.expires = None;
                shown.closing = true;
                due.push(shown.id);
            }
        }
        for id in due {
            self.close_notification(id)?;
        }
        Ok(())
    }

    /// Reads what the bus sent, when the socket is readable. An error means
    /// the connection is gone.
    pub fn read(&mut self) -> io::Result<Vec<Event>> {
        use std::io::Read;
        let mut chunk = [0; 4096];
        match self.stream.read(&mut chunk) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => self.received.extend_from_slice(&chunk[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(e) => return Err(e),
        }
        let mut events = Vec::new();
        while let Some(len) = message_len(&self.received)?
            && len <= self.received.len()
        {
            let message: Vec<u8> = self.received.drain(..len).collect();
            match Message::parse(&message) {
                Ok(message) => self.handle(message, &mut events),
                Err(e) => log::debug!("ignoring a D-Bus message: {e}"),
            }
        }
        Ok(events)
    }

    fn handle(&mut self, message: Message, events: &mut Vec<Event>) {
        match message.kind {
            METHOD_RETURN | ERROR
                if message.reply_serial.is_some() && message.reply_serial == self.capabilities =>
            {
                self.capabilities = None;
                if message.kind == METHOD_RETURN && message.signature == "as" {
                    match message.body().strings() {
                        Ok(capabilities) => {
                            self.body_markup = capabilities.iter().any(|c| c == "body-markup");
                        }
                        Err(e) => log::debug!("ignoring the daemon's capabilities: {e}"),
                    }
                }
            }
            METHOD_RETURN | ERROR => {
                let Some(i) = self
                    .pending
                    .iter()
                    .position(|p| Some(p.serial) == message.reply_serial)
                else {
                    return;
                };
                let Some(Pending {
                    meta,
                    close,
                    update,
                    ..
                }) = self.pending.remove(i)
                else {
                    return;
                };
                let tag = meta.tag;
                let mut body = message.body();
                let mut replaces = 0;
                if message.kind == ERROR {
                    let text = if message.signature.starts_with('s') {
                        body.str().ok()
                    } else {
                        None
                    };
                    log::warn!(
                        "cannot show a notification: {} {}",
                        message.error_name.unwrap_or_default(),
                        text.unwrap_or_default()
                    );
                } else if message.signature == "u"
                    && let Ok(id) = body.u32()
                {
                    let sender = message.sender.unwrap_or_default();
                    // A notification that replaced another keeps its id.
                    self.shown.retain(|s| s.id != id || s.sender != sender);
                    if self.shown.len() == MAX_SHOWN {
                        self.shown.pop_front();
                    }
                    self.shown.push_back(Shown {
                        id,
                        meta,
                        sender,
                        token: None,
                        closing: close,
                    });
                    if close {
                        if let Err(e) = self.close_notification(id) {
                            log::debug!("cannot close a notification: {e}");
                        }
                        return;
                    }
                    replaces = id;
                }
                // An update that came while this one was on its way.
                if let Some(update) = update {
                    let Update {
                        app_id,
                        summary,
                        notification,
                    } = *update;
                    if let Err(e) =
                        self.send_notify(tag, &app_id, &summary, &notification, replaces)
                    {
                        log::debug!("cannot update a notification: {e}");
                    }
                }
            }
            SIGNAL if message.interface.as_deref() == Some(NOTIFICATIONS) => {
                let mut body = message.body();
                let Ok(id) = body.u32() else { return };
                let Some(i) = self
                    .shown
                    .iter()
                    .position(|s| s.id == id && Some(&s.sender) == message.sender.as_ref())
                else {
                    return;
                };
                match (message.member.as_deref(), message.signature.as_str()) {
                    // Sent just before ActionInvoked, by daemons following
                    // version 1.2 of the specification.
                    (Some("ActivationToken"), "us") => self.shown[i].token = body.str().ok(),
                    (Some("ActionInvoked"), "us") => {
                        let Ok(action) = body.str() else { return };
                        let shown = &mut self.shown[i];
                        let token = shown.token.take();
                        let meta = &shown.meta;
                        // Buttons are numbered from 1.
                        let button = match action.as_str() {
                            "default" => None,
                            number => match number.parse::<u32>() {
                                Ok(n) if n > 0 => Some(n),
                                _ => return,
                            },
                        };
                        if button.is_none() && meta.focus {
                            events.push(Event::Activate {
                                tag: meta.tag,
                                token,
                            });
                        }
                        if meta.report {
                            events.push(Event::Clicked {
                                tag: meta.tag,
                                id: meta.id.clone(),
                                button,
                            });
                        }
                    }
                    (Some("NotificationClosed"), _) => {
                        if let Some(shown) = self.shown.remove(i)
                            && shown.meta.report_close
                        {
                            events.push(Event::Closed {
                                tag: shown.meta.tag,
                                id: shown.meta.id,
                            });
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    // One argument per field of the D-Bus method call header.
    #[allow(clippy::too_many_arguments)]
    fn call(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        signature: &str,
        body: &[u8],
        flags: u8,
    ) -> io::Result<u32> {
        self.serial = self.serial.checked_add(1).unwrap_or(1);
        let message = method_call(
            self.serial,
            flags,
            destination,
            path,
            interface,
            member,
            signature,
            body,
        );
        self.outgoing.extend(message);
        self.flush()?;
        Ok(self.serial)
    }
}

/// A place a D-Bus server listens on.
#[derive(Debug, PartialEq, Eq)]
enum Address {
    Path(PathBuf),
    Abstract(Vec<u8>),
}

fn connect_session() -> io::Result<UnixStream> {
    use std::os::linux::net::SocketAddrExt;
    let mut addresses = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .map(|value| parse_addresses(&value))
        .unwrap_or_default();
    // Also when the variable only names transports jotty can't use.
    if addresses.is_empty()
        && let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
    {
        addresses.push(Address::Path(PathBuf::from(dir).join("bus")));
    }
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, "no session bus address");
    for address in addresses {
        let connected = match &address {
            Address::Path(path) => UnixStream::connect(path),
            Address::Abstract(name) => {
                SocketAddr::from_abstract_name(name).and_then(|a| UnixStream::connect_addr(&a))
            }
        };
        match connected {
            Ok(stream) => return Ok(stream),
            Err(e) => last_error = e,
        }
    }
    Err(last_error)
}

/// The Unix socket addresses in a D-Bus address list, such as
/// `unix:path=/run/user/1000/bus;unix:abstract=/tmp/dbus-x`.
fn parse_addresses(list: &str) -> Vec<Address> {
    list.split(';')
        .filter_map(|entry| {
            let pairs = entry.strip_prefix("unix:")?;
            pairs.split(',').find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                let value = crate::percent::decode(value).ok()?;
                match key {
                    "path" => Some(Address::Path(PathBuf::from(String::from_utf8(value).ok()?))),
                    "abstract" => Some(Address::Abstract(value)),
                    _ => None,
                }
            })
        })
        .collect()
}

/// SASL EXTERNAL: the bus checks our uid on the socket.
fn authenticate(stream: &mut UnixStream) -> io::Result<()> {
    use std::io::{Read, Write};
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let hex: String = uid
        .to_string()
        .bytes()
        .map(|b| format!("{b:02x}"))
        .collect();
    stream.write_all(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())?;
    // Read byte by byte, so nothing after the line is consumed.
    let mut line = Vec::new();
    while !line.ends_with(b"\r\n") {
        let mut byte = [0];
        if stream.read(&mut byte)? == 0 || line.len() > 512 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        line.push(byte[0]);
    }
    if !line.starts_with(b"OK ") {
        let reply = String::from_utf8_lossy(&line);
        return Err(io::Error::other(format!(
            "the bus refused authentication: {}",
            reply.trim_end()
        )));
    }
    stream.write_all(b"BEGIN\r\n")
}

/// The body markup of the specification is a subset of HTML; a daemon that
/// supports it would otherwise read `<` and `&` as markup.
fn escape_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

/// The arguments of `Notify` (signature `susssasa{sv}i`), with the body
/// already escaped as the daemon needs it.
fn notify_body(
    app_id: &str,
    summary: &str,
    body: &str,
    notification: &Notification,
    replaces: u32,
) -> Vec<u8> {
    let mut w = Writer::default();
    w.str(notification.app_name.as_deref().unwrap_or(app_id));
    w.u32(replaces);
    w.str(notification.icon_name.as_deref().unwrap_or(app_id));
    w.str(summary);
    w.str(body);
    // Action keys and labels; "default" is clicking the notification, and
    // buttons are numbered from 1.
    w.array(4, |w| {
        if notification.focus || notification.report {
            w.str("default");
            w.str("Show");
        }
        for (i, label) in notification.buttons.iter().enumerate() {
            w.str(&(i + 1).to_string());
            w.str(label);
        }
    });
    w.array(8, |w| {
        let hint = |w: &mut Writer, key: &str, signature: &str| {
            w.pad(8);
            w.str(key);
            w.signature(signature);
        };
        hint(w, "desktop-entry", "s");
        w.str(app_id);
        if let Some(urgency) = notification.urgency {
            hint(w, "urgency", "y");
            w.buf.push(match urgency {
                Urgency::Low => 0,
                Urgency::Normal => 1,
                Urgency::Critical => 2,
            });
        }
        match &notification.sound {
            Sound::System => {}
            Sound::Silent => {
                hint(w, "suppress-sound", "b");
                w.u32(1);
            }
            Sound::Named(name) => {
                hint(w, "sound-name", "s");
                w.str(name);
            }
        }
        if let Some(category) = &notification.category {
            hint(w, "category", "s");
            w.str(category);
        }
        // Decoded now, once the notification got past every check.
        if let Some(icon) = notification.icon.as_ref().and_then(|icon| icon.get()) {
            hint(w, "image-data", "(iiibiiay)");
            image_data(w, &icon);
        }
    });
    // The daemon's default timeout, none (0), or the program's. jotty also
    // closes it itself then (see `Bus::expire`).
    let timeout = match notification.expire_ms {
        None => -1,
        Some(ms) => i32::try_from(ms).unwrap_or(i32::MAX),
    };
    w.i32(timeout);
    w.buf
}

/// The `image-data` hint: width, height, row stride, alpha, bits per
/// sample, channels and the pixels.
fn image_data(w: &mut Writer, icon: &Icon) {
    w.pad(8);
    // Icons are at most `MAX_SHOWN_SIDE` pixels wide and high.
    let side = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
    w.i32(side(icon.width));
    w.i32(side(icon.height));
    w.i32(side(icon.width.saturating_mul(4)));
    w.u32(1); // has_alpha
    w.i32(8);
    w.i32(4);
    w.u32(icon.rgba.len() as u32);
    w.buf.extend_from_slice(&icon.rgba);
}

// One argument per field of the D-Bus method call header.
#[allow(clippy::too_many_arguments)]
fn method_call(
    serial: u32,
    flags: u8,
    destination: &str,
    path: &str,
    interface: &str,
    member: &str,
    signature: &str,
    body: &[u8],
) -> Vec<u8> {
    let mut w = Writer::default();
    w.buf.extend_from_slice(&[b'l', METHOD_CALL, flags, 1]);
    w.u32(body.len() as u32);
    w.u32(serial);
    w.array(8, |w| {
        let field = |w: &mut Writer, code: u8, kind: &str, value: &str| {
            w.pad(8);
            w.buf.push(code);
            w.signature(kind);
            if kind == "g" {
                w.signature(value);
            } else {
                w.str(value);
            }
        };
        field(w, 1, "o", path);
        field(w, 2, "s", interface);
        field(w, 3, "s", member);
        field(w, 6, "s", destination);
        if !signature.is_empty() {
            field(w, 8, "g", signature);
        }
    });
    w.pad(8);
    w.buf.extend_from_slice(body);
    w.buf
}

/// Marshals values in little-endian D-Bus wire format. Alignment is
/// relative to the start of the buffer, which is fine for a body too: it
/// starts at a multiple of 8 in its message.
#[derive(Default)]
struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn pad(&mut self, align: usize) {
        let len = self.buf.len().next_multiple_of(align);
        self.buf.resize(len, 0);
    }

    fn u32(&mut self, value: u32) {
        self.pad(4);
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    fn i32(&mut self, value: i32) {
        self.pad(4);
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// A string or an object path. D-Bus strings can't hold NUL, which a
    /// program's text may: it is left out, or the bus would refuse the
    /// message.
    fn str(&mut self, value: &str) {
        let bytes = value.bytes().filter(|&b| b != 0);
        self.u32(bytes.clone().count() as u32);
        self.buf.extend(bytes);
        self.buf.push(0);
    }

    fn signature(&mut self, value: &str) {
        self.buf.push(value.len() as u8);
        self.buf.extend_from_slice(value.as_bytes());
        self.buf.push(0);
    }

    /// An array whose elements `elements` writes; its length counts the
    /// bytes after the padding to the first element.
    fn array(&mut self, element_align: usize, elements: impl FnOnce(&mut Writer)) {
        self.u32(0);
        let at = self.buf.len() - 4;
        self.pad(element_align);
        let start = self.buf.len();
        elements(self);
        let len = (self.buf.len() - start) as u32;
        self.buf[at..at + 4].copy_from_slice(&len.to_le_bytes());
    }
}

/// The length of the message at the start of `buf`, once its fixed header
/// has arrived.
fn message_len(buf: &[u8]) -> io::Result<Option<usize>> {
    if buf.len() < 16 {
        return Ok(None);
    }
    let big = match buf[0] {
        b'l' => false,
        b'B' => true,
        _ => return Err(io::Error::other("bad D-Bus message")),
    };
    let mut r = Reader { buf, pos: 4, big };
    let body = r.u32().unwrap_or(0) as usize;
    r.pos = 12;
    let fields = r.u32().unwrap_or(0) as usize;
    let len = (16 + fields).next_multiple_of(8) + body;
    if len > MAX_MESSAGE {
        return Err(io::Error::other("D-Bus message too large"));
    }
    Ok(Some(len))
}

/// The parts of a received message jotty looks at.
struct Message<'buf> {
    buf: &'buf [u8],
    big: bool,
    kind: u8,
    body_start: usize,
    reply_serial: Option<u32>,
    sender: Option<String>,
    interface: Option<String>,
    member: Option<String>,
    error_name: Option<String>,
    signature: String,
}

impl<'buf> Message<'buf> {
    /// Parses one whole message. Fails when it has header fields of a type
    /// no message to jotty uses, or is cut short.
    fn parse(buf: &'buf [u8]) -> Result<Message<'buf>, &'static str> {
        let big = buf.first().ok_or(TRUNCATED)? == &b'B';
        let mut r = Reader { buf, pos: 1, big };
        let kind = r.u8()?;
        r.pos = 12;
        let end = 16 + r.u32()? as usize;
        let mut m = Message {
            buf,
            big,
            kind,
            body_start: end.next_multiple_of(8),
            reply_serial: None,
            sender: None,
            interface: None,
            member: None,
            error_name: None,
            signature: String::new(),
        };
        while r.pos < end {
            r.align(8)?;
            let code = r.u8()?;
            match (code, r.signature()?.as_str()) {
                (5, "u") => m.reply_serial = Some(r.u32()?),
                (2, "s") => m.interface = Some(r.str()?),
                (3, "s") => m.member = Some(r.str()?),
                (4, "s") => m.error_name = Some(r.str()?),
                (7, "s") => m.sender = Some(r.str()?),
                (8, "g") => m.signature = r.signature()?,
                (_, "s" | "o") => _ = r.str()?,
                (_, "u") => _ = r.u32()?,
                (_, "g") => _ = r.signature()?,
                _ => return Err("a header field has an unexpected type"),
            }
        }
        if m.body_start <= buf.len() {
            Ok(m)
        } else {
            Err(TRUNCATED)
        }
    }

    fn body(&self) -> Reader<'buf> {
        Reader {
            buf: self.buf,
            pos: self.body_start,
            big: self.big,
        }
    }
}

struct Reader<'buf> {
    buf: &'buf [u8],
    pos: usize,
    big: bool,
}

// Why a message could not be read.
const TRUNCATED: &str = "the message is cut short";
const NOT_UTF8: &str = "a string is not UTF-8";

impl Reader<'_> {
    fn align(&mut self, align: usize) -> Result<(), &'static str> {
        self.pos = self.pos.next_multiple_of(align);
        if self.pos <= self.buf.len() {
            Ok(())
        } else {
            Err(TRUNCATED)
        }
    }

    fn bytes(&mut self, n: usize) -> Result<&[u8], &'static str> {
        let end = self.pos.checked_add(n).ok_or(TRUNCATED)?;
        let bytes = self.buf.get(self.pos..end).ok_or(TRUNCATED)?;
        self.pos = end;
        Ok(bytes)
    }

    fn u8(&mut self) -> Result<u8, &'static str> {
        Ok(self.bytes(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, &'static str> {
        self.align(4)?;
        let big = self.big;
        let bytes: [u8; 4] = self.bytes(4)?.try_into().expect("bytes(4) is 4 bytes");
        Ok(if big {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    fn str(&mut self) -> Result<String, &'static str> {
        let len = self.u32()? as usize;
        let text = String::from_utf8(self.bytes(len)?.to_vec()).map_err(|_| NOT_UTF8)?;
        self.u8()?;
        Ok(text)
    }

    fn signature(&mut self) -> Result<String, &'static str> {
        let len = self.u8()? as usize;
        let text = String::from_utf8(self.bytes(len)?.to_vec()).map_err(|_| NOT_UTF8)?;
        self.u8()?;
        Ok(text)
    }

    /// An array of strings (`as`).
    fn strings(&mut self) -> Result<Vec<String>, &'static str> {
        let len = self.u32()? as usize;
        let end = self.pos.checked_add(len).ok_or(TRUNCATED)?;
        let mut strings = Vec::new();
        while self.pos < end {
            strings.push(self.str()?);
        }
        Ok(strings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A message the daemon could send, built with the same writer.
    fn incoming(kind: u8, fields: &[(u8, &str, &str)], signature: &str, body: &[u8]) -> Vec<u8> {
        let mut w = Writer::default();
        w.buf.extend_from_slice(&[b'l', kind, 0, 1]);
        w.u32(body.len() as u32);
        w.u32(77);
        w.array(8, |w| {
            for &(code, kind, value) in fields {
                w.pad(8);
                w.buf.push(code);
                w.signature(kind);
                match kind {
                    "u" => w.u32(value.parse().unwrap()),
                    "g" => w.signature(value),
                    _ => w.str(value),
                }
            }
            if !signature.is_empty() {
                w.pad(8);
                w.buf.push(8);
                w.signature("g");
                w.signature(signature);
            }
        });
        w.pad(8);
        w.buf.extend_from_slice(body);
        w.buf
    }

    fn signal(member: &str, sender: &str, id: u32, text: &str) -> Vec<u8> {
        let mut body = Writer::default();
        body.u32(id);
        body.str(text);
        incoming(
            SIGNAL,
            &[
                (1, "o", NOTIFICATIONS_PATH),
                (2, "s", NOTIFICATIONS),
                (3, "s", member),
                (7, "s", sender),
            ],
            "us",
            &body.buf,
        )
    }

    fn reply(serial: u32, sender: &str, id: u32) -> Vec<u8> {
        let mut body = Writer::default();
        body.u32(id);
        incoming(
            METHOD_RETURN,
            &[(5, "u", &serial.to_string()), (7, "s", sender)],
            "u",
            &body.buf,
        )
    }

    fn pending(serial: u32, tag: u32, notification: &Notification) -> Pending {
        Pending {
            serial,
            meta: Meta::new(tag, notification, Instant::now()),
            close: false,
            update: None,
        }
    }

    /// Runs messages through `handle`, as `read` does.
    fn feed(state: &mut (VecDeque<Pending>, VecDeque<Shown>), messages: &[Vec<u8>]) -> Vec<Event> {
        let (a, _) = UnixStream::pair().unwrap();
        let mut bus = Bus {
            stream: a,
            serial: 0,
            received: Vec::new(),
            outgoing: VecDeque::new(),
            pending: std::mem::take(&mut state.0),
            shown: std::mem::take(&mut state.1),
            capabilities: None,
            body_markup: true,
        };
        let mut events = Vec::new();
        for m in messages {
            assert_eq!(message_len(m).unwrap(), Some(m.len()));
            bus.handle(Message::parse(m).unwrap(), &mut events);
        }
        *state = (bus.pending, bus.shown);
        events
    }

    /// A bus whose daemon side is the returned socket.
    fn test_bus() -> (Bus, UnixStream) {
        let (a, peer) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        peer.set_nonblocking(true).unwrap();
        let bus = Bus {
            stream: a,
            serial: 0,
            received: Vec::new(),
            outgoing: VecDeque::new(),
            pending: VecDeque::new(),
            shown: VecDeque::new(),
            capabilities: None,
            body_markup: false,
        };
        (bus, peer)
    }

    /// The calls the bus sent, as (serial, member, body).
    fn sent(peer: &mut UnixStream) -> Vec<(u32, String, Vec<u8>)> {
        use std::io::Read;
        let mut received = Vec::new();
        let _ = peer.read_to_end(&mut received);
        let mut calls = Vec::new();
        while let Some(len) = message_len(&received).unwrap() {
            let message: Vec<u8> = received.drain(..len).collect();
            let serial = u32::from_le_bytes(message[8..12].try_into().unwrap());
            let parsed = Message::parse(&message).unwrap();
            let body = message[parsed.body_start..].to_vec();
            calls.push((serial, parsed.member.unwrap(), body));
        }
        calls
    }

    /// The `replaces_id` of a `Notify` body.
    fn replaces(body: &[u8]) -> u32 {
        let mut r = Reader {
            buf: body,
            pos: 0,
            big: false,
        };
        r.str().unwrap();
        r.u32().unwrap()
    }

    fn handle(bus: &mut Bus, message: &[u8]) -> Vec<Event> {
        let mut events = Vec::new();
        bus.handle(Message::parse(message).unwrap(), &mut events);
        events
    }

    fn with_id(id: &str) -> Notification {
        Notification {
            id: Some(id.into()),
            ..Notification::new(Some("t".into()), "b".into())
        }
    }

    #[test]
    fn a_notification_with_the_same_id_replaces_the_shown_one() {
        let (mut bus, mut peer) = test_bus();
        bus.notify(1, "jotty", "t", &with_id("a")).unwrap();
        let (serial, member, body) = sent(&mut peer).remove(0);
        assert_eq!((member.as_str(), replaces(&body)), ("Notify", 0));
        handle(&mut bus, &reply(serial, ":1.9", 42));
        assert_eq!(bus.alive(1), ["a"]);
        assert!(bus.alive(2).is_empty());

        bus.notify(1, "jotty", "t", &with_id("a")).unwrap();
        let (serial, _, body) = sent(&mut peer).remove(0);
        assert_eq!(replaces(&body), 42);
        // The daemon keeps the id: still one notification.
        handle(&mut bus, &reply(serial, ":1.9", 42));
        assert_eq!(bus.shown.len(), 1);
        // Another window's notification with that id is its own.
        bus.notify(2, "jotty", "t", &with_id("a")).unwrap();
        assert_eq!(replaces(&sent(&mut peer)[0].2), 0);
    }

    #[test]
    fn an_update_before_the_reply_replaces_once_the_id_comes() {
        let (mut bus, mut peer) = test_bus();
        bus.notify(1, "jotty", "t", &with_id("a")).unwrap();
        let serial = sent(&mut peer)[0].0;
        bus.notify(1, "jotty", "t", &with_id("a")).unwrap();
        assert!(sent(&mut peer).is_empty());
        handle(&mut bus, &reply(serial, ":1.9", 42));
        let calls = sent(&mut peer);
        assert_eq!(calls.len(), 1);
        assert_eq!((calls[0].1.as_str(), replaces(&calls[0].2)), ("Notify", 42));
    }

    #[test]
    fn closing_by_id() {
        let (mut bus, mut peer) = test_bus();
        bus.notify(1, "jotty", "t", &with_id("a")).unwrap();
        bus.notify(1, "jotty", "t", &with_id("b")).unwrap();
        let calls = sent(&mut peer);
        handle(&mut bus, &reply(calls[0].0, ":1.9", 42));
        // "a" is shown, "b" still on its way.
        bus.close(1, "a").unwrap();
        bus.close(1, "b").unwrap();
        bus.close(2, "a").unwrap();
        let calls_after = sent(&mut peer);
        assert_eq!(calls_after.len(), 1);
        assert_eq!(calls_after[0].1, "CloseNotification");
        assert_eq!(&calls_after[0].2, &42u32.to_le_bytes());
        handle(&mut bus, &reply(calls[1].0, ":1.9", 43));
        let closed = sent(&mut peer);
        assert_eq!(closed[0].1, "CloseNotification");
        assert_eq!(&closed[0].2, &43u32.to_le_bytes());
    }

    #[test]
    fn a_notification_shown_again_after_closing_is_a_new_one() {
        let (mut bus, mut peer) = test_bus();
        let notification = Notification {
            report_close: true,
            ..with_id("a")
        };
        bus.notify(1, "jotty", "t", &notification).unwrap();
        handle(&mut bus, &reply(sent(&mut peer)[0].0, ":1.9", 42));
        bus.close(1, "a").unwrap();
        assert!(bus.alive(1).is_empty());
        bus.notify(1, "jotty", "t", &notification).unwrap();
        let calls = sent(&mut peer);
        let (serial, _, body) = calls.last().unwrap();
        assert_eq!(replaces(body), 0);
        handle(&mut bus, &reply(*serial, ":1.9", 43));
        // The close of the old one is reported, and the new one stays.
        let mut body = Writer::default();
        body.u32(42);
        body.u32(3);
        let closed = incoming(
            SIGNAL,
            &[
                (2, "s", NOTIFICATIONS),
                (3, "s", "NotificationClosed"),
                (7, "s", ":1.9"),
            ],
            "uu",
            &body.buf,
        );
        let events = handle(&mut bus, &closed);
        assert_eq!(
            events,
            [Event::Closed {
                tag: 1,
                id: Some("a".into())
            }]
        );
        assert_eq!(bus.alive(1), ["a"]);
    }

    #[test]
    fn clicks_and_closes_are_reported_when_asked() {
        let mut state = (
            VecDeque::from([
                pending(
                    5,
                    7,
                    &Notification {
                        focus: false,
                        report: true,
                        report_close: true,
                        ..with_id("x")
                    },
                ),
                pending(6, 7, &Notification::default()),
            ]),
            VecDeque::new(),
        );
        let closed = |id: u32| {
            let mut body = Writer::default();
            body.u32(id);
            body.u32(2);
            incoming(
                SIGNAL,
                &[
                    (2, "s", NOTIFICATIONS),
                    (3, "s", "NotificationClosed"),
                    (7, "s", ":1.9"),
                ],
                "uu",
                &body.buf,
            )
        };
        let events = feed(
            &mut state,
            &[
                reply(5, ":1.9", 42),
                reply(6, ":1.9", 43),
                signal("ActionInvoked", ":1.9", 42, "default"),
                signal("ActionInvoked", ":1.9", 42, "2"),
                signal("ActionInvoked", ":1.9", 42, "0"),
                signal("ActionInvoked", ":1.9", 43, "1"),
                closed(42),
                closed(43),
            ],
        );
        let clicked = |button| Event::Clicked {
            tag: 7,
            id: Some("x".into()),
            button,
        };
        assert_eq!(
            events,
            [
                clicked(None),
                clicked(Some(2)),
                Event::Closed {
                    tag: 7,
                    id: Some("x".into())
                }
            ]
        );
    }

    #[test]
    fn notifications_close_when_their_time_runs_out() {
        let (mut bus, mut peer) = test_bus();
        let notification = Notification {
            expire_ms: Some(1000),
            ..with_id("a")
        };
        let start = Instant::now();
        bus.notify(1, "jotty", "t", &notification).unwrap();
        bus.notify(1, "jotty", "t", &with_id("forever")).unwrap();
        let calls = sent(&mut peer);
        handle(&mut bus, &reply(calls[0].0, ":1.9", 42));
        handle(&mut bus, &reply(calls[1].0, ":1.9", 43));
        let due = bus.next_expiry().unwrap();
        assert!(due >= start + Duration::from_millis(1000));
        bus.expire(due - Duration::from_millis(1)).unwrap();
        assert!(sent(&mut peer).is_empty());
        bus.expire(due).unwrap();
        let calls = sent(&mut peer);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "CloseNotification");
        assert_eq!(&calls[0].2, &42u32.to_le_bytes());
        assert_eq!(bus.next_expiry(), None);
    }

    #[test]
    fn a_notification_closed_before_its_reply_is_not_replaced() {
        let (mut bus, mut peer) = test_bus();
        bus.notify(1, "jotty", "t", &with_id("a")).unwrap();
        let calls = sent(&mut peer);
        bus.close(1, "a").unwrap();
        handle(&mut bus, &reply(calls[0].0, ":1.9", 42));
        assert_eq!(sent(&mut peer).len(), 1);
        bus.notify(1, "jotty", "t", &with_id("a")).unwrap();
        let calls = sent(&mut peer);
        assert_eq!(replaces(&calls[0].2), 0);
    }

    #[test]
    fn a_pending_notification_closed_by_its_program_is_not_alive() {
        let (mut bus, _peer) = test_bus();
        bus.notify(1, "jotty", "t", &with_id("a")).unwrap();
        assert_eq!(bus.alive(1), ["a"]);
        bus.close(1, "a").unwrap();
        assert!(bus.alive(1).is_empty());
    }

    #[test]
    fn a_closed_notification_neither_expires_nor_arms_a_timer() {
        let (mut bus, mut peer) = test_bus();
        let notification = Notification {
            expire_ms: Some(1000),
            ..with_id("a")
        };
        bus.notify(1, "jotty", "t", &notification).unwrap();
        let calls = sent(&mut peer);
        handle(&mut bus, &reply(calls[0].0, ":1.9", 42));
        bus.close(1, "a").unwrap();
        assert_eq!(sent(&mut peer).len(), 1);
        assert_eq!(bus.next_expiry(), None);
        bus.expire(Instant::now() + Duration::from_secs(5)).unwrap();
        assert!(sent(&mut peer).is_empty());
    }

    #[test]
    fn osc_99_details_become_actions_and_hints() {
        let notification = Notification {
            focus: false,
            report: false,
            urgency: Some(Urgency::Critical),
            expire_ms: Some(0),
            app_name: Some("app".into()),
            icon_name: Some("dialog-error".into()),
            icon: Some(std::sync::Arc::new(IconData::from_icon(Icon {
                width: 1,
                height: 2,
                rgba: vec![1, 2, 3, 4, 5, 6, 7, 8],
            }))),
            sound: Sound::Silent,
            category: Some("im".into()),
            buttons: vec!["Yes".into(), "No".into()],
            ..Notification::new(Some("T".into()), "B".into())
        };
        let body = notify_body("jotty", "T", "B", &notification, 9);
        let mut r = Reader {
            buf: &body,
            pos: 0,
            big: false,
        };
        assert_eq!(r.str().as_deref(), Ok("app"));
        assert_eq!(r.u32(), Ok(9));
        assert_eq!(r.str().as_deref(), Ok("dialog-error"));
        assert_eq!(r.str().as_deref(), Ok("T"));
        assert_eq!(r.str().as_deref(), Ok("B"));
        // No "default" action: clicking does nothing.
        assert_eq!(r.strings().unwrap(), ["1", "Yes", "2", "No"]);
        let len = r.u32().unwrap() as usize;
        r.align(8).unwrap();
        let end = r.pos + len;
        let mut hints = Vec::new();
        while r.pos < end {
            r.align(8).unwrap();
            let key = r.str().unwrap();
            let signature = r.signature().unwrap();
            match signature.as_str() {
                "s" => hints.push(format!("{key}={}", r.str().unwrap())),
                "y" => hints.push(format!("{key}={}", r.u8().unwrap())),
                "b" => hints.push(format!("{key}={}", r.u32().unwrap())),
                "(iiibiiay)" => {
                    r.align(8).unwrap();
                    let fields: Vec<u32> = (0..7).map(|_| r.u32().unwrap()).collect();
                    assert_eq!(fields, [1, 2, 4, 1, 8, 4, 8]);
                    assert_eq!(r.bytes(8).unwrap(), [1, 2, 3, 4, 5, 6, 7, 8]);
                    hints.push(key);
                }
                other => panic!("unexpected hint signature {other}"),
            }
        }
        assert_eq!(r.pos, end);
        assert_eq!(
            hints,
            [
                "desktop-entry=jotty",
                "urgency=2",
                "suppress-sound=1",
                "category=im",
                "image-data"
            ]
        );
        assert_eq!(r.u32(), Ok(0)); // never expires
        assert_eq!(r.pos, body.len());
    }

    #[test]
    fn a_bus_that_doesnt_read_neither_blocks_nor_grows_the_queue() {
        let (a, _peer) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        let mut bus = Bus {
            stream: a,
            serial: 0,
            received: Vec::new(),
            outgoing: VecDeque::new(),
            pending: VecDeque::new(),
            shown: VecDeque::new(),
            capabilities: None,
            body_markup: true,
        };
        let notification = Notification::new(None, "x".repeat(1024));
        for _ in 0..2000 {
            bus.notify(0, "jotty", "title", &notification).unwrap();
        }
        assert!(bus.has_outgoing());
        assert!(bus.outgoing.len() < MAX_OUTGOING + 2048);
    }

    #[test]
    fn the_body_is_escaped_only_for_daemons_that_read_markup() {
        let capabilities = |list: &[&str]| {
            let mut body = Writer::default();
            body.array(4, |w| {
                for item in list {
                    w.str(item);
                }
            });
            incoming(METHOD_RETURN, &[(5, "u", "9")], "as", &body.buf)
        };
        let (a, mut peer) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        peer.set_nonblocking(true).unwrap();
        let mut bus = Bus {
            stream: a,
            serial: 0,
            received: Vec::new(),
            outgoing: VecDeque::new(),
            pending: VecDeque::new(),
            shown: VecDeque::new(),
            capabilities: Some(9),
            body_markup: true,
        };
        // What the daemon would receive for a body with a `<` in it.
        let mut sent = |bus: &mut Bus| {
            use std::io::Read;
            let notification = Notification::new(None, "a < b".into());
            bus.notify(0, "jotty", "t", &notification).unwrap();
            let mut received = Vec::new();
            let _ = peer.read_to_end(&mut received);
            String::from_utf8_lossy(&received).into_owned()
        };
        assert!(sent(&mut bus).contains("a &lt; b"));
        let mut events = Vec::new();
        let reply = capabilities(&["actions", "body"]);
        bus.handle(Message::parse(&reply).unwrap(), &mut events);
        assert!(!bus.body_markup);
        assert!(sent(&mut bus).contains("a < b"));
        // The reply is taken once; a later one with that serial is a
        // notification's reply.
        assert_eq!(bus.capabilities, None);
    }

    #[test]
    fn the_rate_limit_holds_across_time() {
        let start = Instant::now();
        let mut limit = RateLimit::new(start);
        let allowed = (0..100).filter(|_| limit.allow(start)).count();
        assert_eq!(allowed, NOTIFICATION_BURST as usize);
        assert!(!limit.allow(start + Duration::from_millis(100)));
        assert!(limit.allow(start + Duration::from_secs(3)));
        // Idle time doesn't save up more than a burst.
        let later = start + Duration::from_secs(3600);
        let allowed = (0..100).filter(|_| limit.allow(later)).count();
        assert_eq!(allowed, NOTIFICATION_BURST as usize);
    }

    #[test]
    fn strings_leave_nul_out() {
        let mut w = Writer::default();
        w.str("a\0b");
        assert_eq!(w.buf, b"\x02\0\0\0ab\0");
    }

    #[test]
    fn notify_message_layout() {
        let body = notify_body("jotty", "Title", "Body", &Notification::default(), 0);
        let m = method_call(
            3,
            0,
            NOTIFICATIONS,
            NOTIFICATIONS_PATH,
            NOTIFICATIONS,
            "Notify",
            "susssasa{sv}i",
            &body,
        );
        assert_eq!(message_len(&m).unwrap(), Some(m.len()));
        let parsed = Message::parse(&m).unwrap();
        assert_eq!(parsed.kind, METHOD_CALL);
        assert_eq!(parsed.interface.as_deref(), Some(NOTIFICATIONS));
        assert_eq!(parsed.member.as_deref(), Some("Notify"));
        assert_eq!(parsed.signature, "susssasa{sv}i");
        assert_eq!(parsed.body_start % 8, 0);
        // The fixed header: little-endian, method call, protocol 1, the
        // body length and the serial.
        assert_eq!(&m[..4], b"l\x01\x00\x01");
        assert_eq!(
            u32::from_le_bytes(m[4..8].try_into().unwrap()) as usize,
            body.len()
        );
        assert_eq!(u32::from_le_bytes(m[8..12].try_into().unwrap()), 3);

        let mut r = parsed.body();
        assert_eq!(r.str().as_deref(), Ok("jotty"));
        assert_eq!(r.u32(), Ok(0));
        assert_eq!(r.str().as_deref(), Ok("jotty"));
        assert_eq!(r.str().as_deref(), Ok("Title"));
        assert_eq!(r.str().as_deref(), Ok("Body"));
        // as: its byte length, then the strings.
        assert_eq!(r.u32(), Ok(4 + 8 + 4 + 5));
        assert_eq!(r.str().as_deref(), Ok("default"));
        assert_eq!(r.str().as_deref(), Ok("Show"));
        // a{sv}: the length excludes the padding to the dict entry.
        let len = r.u32().unwrap() as usize;
        r.align(8).unwrap();
        let start = r.pos;
        assert_eq!(r.str().as_deref(), Ok("desktop-entry"));
        assert_eq!(r.signature().as_deref(), Ok("s"));
        assert_eq!(r.str().as_deref(), Ok("jotty"));
        assert_eq!(r.pos - start, len);
        assert_eq!(r.u32(), Ok(u32::MAX)); // -1
        assert_eq!(r.pos, r.buf.len());
    }

    #[test]
    fn click_activates_with_token() {
        let mut state = (
            VecDeque::from([pending(5, 7, &Notification::default())]),
            VecDeque::new(),
        );
        let events = feed(
            &mut state,
            &[
                reply(5, ":1.9", 42),
                signal("ActivationToken", ":1.9", 42, "tok"),
                signal("ActionInvoked", ":1.9", 42, "default"),
            ],
        );
        let activate = |token: Option<&str>| Event::Activate {
            tag: 7,
            token: token.map(String::from),
        };
        assert_eq!(events, [activate(Some("tok"))]);
        assert!(state.0.is_empty());

        let events = feed(
            &mut state,
            &[signal("ActionInvoked", ":1.9", 42, "default")],
        );
        assert_eq!(events, [activate(None)]);

        let mut body = Writer::default();
        body.u32(42);
        body.u32(2);
        let closed = incoming(
            SIGNAL,
            &[
                (2, "s", NOTIFICATIONS),
                (3, "s", "NotificationClosed"),
                (7, "s", ":1.9"),
            ],
            "uu",
            &body.buf,
        );
        assert!(feed(&mut state, &[closed]).is_empty());
        assert!(state.1.is_empty());
    }

    #[test]
    fn ignores_other_notifications_and_senders() {
        let mut state = (
            VecDeque::from([pending(5, 7, &Notification::default())]),
            VecDeque::new(),
        );
        let events = feed(
            &mut state,
            &[
                reply(6, ":1.9", 41),
                reply(5, ":1.9", 42),
                signal("ActionInvoked", ":1.9", 41, "default"),
                signal("ActionInvoked", ":1.66", 42, "default"),
                signal("ActionInvoked", ":1.9", 42, "other"),
            ],
        );
        assert!(events.is_empty());
        assert_eq!(state.1.len(), 1);
    }

    #[test]
    fn big_endian_messages() {
        // A method return with reply serial 5 and body u32 42, in big endian.
        let mut m = vec![b'B', METHOD_RETURN, 0, 1];
        m.extend(4u32.to_be_bytes()); // body length
        m.extend(9u32.to_be_bytes()); // serial
        m.extend(15u32.to_be_bytes()); // header fields length
        m.extend([5, 1, b'u', 0]);
        m.extend(5u32.to_be_bytes());
        m.extend([8, 1, b'g', 0, 1, b'u', 0]);
        m.push(0); // padding to 8
        m.extend(42u32.to_be_bytes());
        assert_eq!(message_len(&m).unwrap(), Some(m.len()));
        let parsed = Message::parse(&m).unwrap();
        assert_eq!(parsed.reply_serial, Some(5));
        assert_eq!(parsed.signature, "u");
        assert_eq!(parsed.body().u32(), Ok(42));
    }

    #[test]
    fn partial_and_bad_headers() {
        assert_eq!(message_len(b"l\x02\x00\x01").unwrap(), None);
        assert!(message_len(&[b'x'; 16]).is_err());
        let mut huge = vec![b'l', 4, 0, 1];
        huge.extend(u32::MAX.to_le_bytes());
        huge.extend([0; 8]);
        assert!(message_len(&huge).is_err());
    }

    #[test]
    fn addresses() {
        assert_eq!(
            parse_addresses("unix:path=/run/user/1000/bus"),
            [Address::Path("/run/user/1000/bus".into())]
        );
        assert_eq!(
            parse_addresses(
                "tcp:host=localhost,port=1;unix:guid=ab,abstract=/tmp/dbus-%41b;unix:path=/a%2cb"
            ),
            [
                Address::Abstract(b"/tmp/dbus-Ab".to_vec()),
                Address::Path("/a,b".into())
            ]
        );
        assert!(parse_addresses("unix:path=%4").is_empty());
    }

    #[test]
    fn markup_is_escaped() {
        assert_eq!(
            escape_markup("a < b && c > d"),
            "a &lt; b &amp;&amp; c &gt; d"
        );
    }
}
