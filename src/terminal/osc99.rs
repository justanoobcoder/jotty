//! kitty's desktop notification protocol, OSC 99: `OSC 99 ; metadata ;
//! payload ST`, where the metadata is `key=value` pairs separated by `:`.
//! A notification may come in chunks (`d=0` until the last), its title,
//! body, buttons and icon each in as many as it takes. See
//! <https://sw.kovidgoyal.net/kitty/desktop-notifications/>.

use std::sync::Arc;

use super::graphics::base64;
use super::icon::IconData;
use super::{MAX_NOTIFICATION_TEXT, Notification, Sound, Urgency, truncate};

/// Notifications whose chunks are still coming; a new one past this drops
/// the oldest.
const MAX_BUILDING: usize = 8;
/// Icons kept by their `g` key, the least recently used dropped first...
const MAX_ICONS: usize = 32;
/// ...and the bytes they may hold together, most still encoded.
const MAX_CACHED_BYTES: usize = 4 << 20;
/// Bytes of image data kept for one icon (before decoding).
const MAX_ICON_BYTES: usize = 1 << 20;
/// Bytes of title or body collected before they're cut to
/// [`MAX_NOTIFICATION_TEXT`] characters.
const MAX_TEXT_BYTES: usize = MAX_NOTIFICATION_TEXT * 4;
/// Bytes of button labels collected.
const MAX_BUTTONS_BYTES: usize = 4096;
/// Buttons shown; the spec advises against more than two or three.
const MAX_BUTTONS: usize = 8;
/// Characters kept of a button label.
const MAX_BUTTON_CHARS: usize = 64;
/// Characters kept of a name in the metadata (application, icon, sound,
/// type).
const MAX_NAME_CHARS: usize = 256;
/// Icon names kept from repeated `n` keys.
const MAX_ICON_NAMES: usize = 8;
/// Separates button labels: LINE SEPARATOR.
const BUTTON_SEPARATOR: char = '\u{2028}';

/// What jotty supports, as the reply to `p=?` says it. Notifications are
/// only shown while the window isn't focused, so `o=always` isn't claimed.
const CAPABILITIES: &str = "a=focus,report:c=1:o=unfocused,invisible:\
    p=title,body,?,close,alive,icon,buttons:\
    s=system,silent,error,warn,warning,info,question:u=0,1,2:w=1";

/// What a complete OSC 99 sequence asks for.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action {
    Show(Notification),
    /// Close the notification with this identifier.
    Close(String),
    /// Report which notifications are still shown, answering with this
    /// identifier.
    Alive(String),
    /// Report what is supported (`p=?`), answering with this identifier.
    Query(String),
}

/// The state OSC 99 keeps between sequences.
#[derive(Default)]
pub(super) struct Osc99 {
    /// Notifications whose chunks are still coming, oldest first.
    building: Vec<Builder>,
    /// Icons by their `g` key, the least recently used first.
    icons: Vec<(String, Arc<IconData>)>,
}

/// A notification being put together from its chunks.
struct Builder {
    id: Option<String>,
    notification: Notification,
    /// Text as it came, decoded once complete: a chunk may end inside a
    /// character.
    title: Vec<u8>,
    body: Vec<u8>,
    buttons: Vec<u8>,
    icon_data: Vec<u8>,
    /// More icon data came than is kept: the icon is dropped.
    icon_too_large: bool,
    icon_key: Option<String>,
    icon_names: Vec<String>,
}

impl Builder {
    fn new(id: Option<String>) -> Self {
        let notification = Notification {
            id: id.clone(),
            ..Notification::default()
        };
        Builder {
            id,
            notification,
            title: Vec::new(),
            body: Vec::new(),
            buttons: Vec::new(),
            icon_data: Vec::new(),
            icon_too_large: false,
            icon_key: None,
            icon_names: Vec::new(),
        }
    }

    /// Takes a metadata key that applies to the whole notification. Values
    /// jotty doesn't know are ignored, leaving the key as it was.
    fn apply(&mut self, key: u8, value: &[u8]) {
        let n = &mut self.notification;
        match key {
            b'a' => {
                for action in value.split(|&b| b == b',') {
                    let (on, name) = match action.strip_prefix(b"-") {
                        Some(name) => (false, name),
                        None => (true, action),
                    };
                    match name {
                        b"focus" => n.focus = on,
                        b"report" => n.report = on,
                        _ => {}
                    }
                }
            }
            b'c' => n.report_close = value != b"0",
            b'f' => n.app_name = name(value),
            b'g' => self.icon_key = identifier(value),
            b'n' => {
                if let Some(name) = name(value)
                    && self.icon_names.len() < MAX_ICON_NAMES
                    && !self.icon_names.contains(&name)
                {
                    self.icon_names.push(name);
                }
            }
            b'o' => match value {
                b"always" | b"unfocused" => n.only_invisible = false,
                b"invisible" => n.only_invisible = true,
                _ => {}
            },
            b's' => {
                if let Some(sound) = name(value) {
                    n.sound = match sound.as_str() {
                        "system" => Sound::System,
                        "silent" => Sound::Silent,
                        other => Sound::Named(standard_sound(other).unwrap_or(other).to_owned()),
                    };
                }
            }
            // The daemon takes a single category: the first type.
            b't' if n.category.is_none() => n.category = name(value),
            b'u' => match value {
                b"0" => n.urgency = Some(Urgency::Low),
                b"1" => n.urgency = Some(Urgency::Normal),
                b"2" => n.urgency = Some(Urgency::Critical),
                _ => {}
            },
            b'w' => {
                let parsed: Option<i64> =
                    std::str::from_utf8(value).ok().and_then(|v| v.parse().ok());
                match parsed {
                    Some(-1) => n.expire_ms = None,
                    Some(ms) if ms >= 0 => {
                        n.expire_ms = Some(u32::try_from(ms).unwrap_or(u32::MAX))
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Adds a chunk of payload of the given type (`p`).
    fn append(&mut self, kind: &[u8], data: &[u8]) {
        let text = |into: &mut Vec<u8>, max: usize| {
            if into.len() < max {
                into.extend_from_slice(data);
            }
        };
        match kind {
            b"title" => text(&mut self.title, MAX_TEXT_BYTES),
            b"body" => text(&mut self.body, MAX_TEXT_BYTES),
            b"buttons" => text(&mut self.buttons, MAX_BUTTONS_BYTES),
            b"icon" => {
                if self.icon_data.len() + data.len() > MAX_ICON_BYTES {
                    self.icon_too_large = true;
                    self.icon_data = Vec::new();
                } else if !self.icon_too_large {
                    self.icon_data.extend_from_slice(data);
                }
            }
            _ => {}
        }
    }
}

impl Osc99 {
    /// Handles one sequence: its metadata and its payload (the text after
    /// the second `;`). Returns what to do once a notification is
    /// complete, or for a request.
    pub(super) fn handle(&mut self, metadata: &[u8], payload: &[u8]) -> Option<Action> {
        let pairs: Vec<(u8, &[u8])> = metadata
            .split(|&b| b == b':')
            .filter_map(|pair| match pair {
                [key, b'=', value @ ..] if key.is_ascii_alphabetic() => Some((*key, value)),
                _ => None,
            })
            .collect();
        // The keys that apply to this chunk only.
        let (mut id, mut kind, mut done, mut base64_payload) =
            (None, b"title".as_slice(), true, false);
        for &(key, value) in &pairs {
            match key {
                b'i' => id = identifier(value),
                b'p' => kind = value,
                b'd' => done = value != b"0",
                b'e' => base64_payload = value == b"1",
                _ => {}
            }
        }
        let reply_id = || id.clone().unwrap_or_else(|| "0".to_owned());
        match kind {
            // Closing a notification without an identifier does nothing.
            b"close" => return id.map(Action::Close),
            b"alive" => return Some(Action::Alive(reply_id())),
            b"?" => return Some(Action::Query(reply_id())),
            b"title" | b"body" | b"buttons" | b"icon" => {}
            _ => return None,
        }
        let data = if base64_payload {
            // Each chunk is encoded on its own, padding and all.
            match base64(payload) {
                Ok(data) => data,
                Err(e) => {
                    log::debug!("ignoring an OSC 99 chunk: {e}");
                    return None;
                }
            }
        } else {
            payload.to_vec()
        };
        let i = match self.building.iter().position(|b| b.id == id) {
            Some(i) => i,
            None => {
                if self.building.len() == MAX_BUILDING {
                    self.building.remove(0);
                }
                self.building.push(Builder::new(id));
                self.building.len() - 1
            }
        };
        let builder = &mut self.building[i];
        for &(key, value) in &pairs {
            builder.apply(key, value);
        }
        builder.append(kind, &data);
        if !done {
            return None;
        }
        let builder = self.building.remove(i);
        self.finish(builder).map(Action::Show)
    }

    /// The reply to `p=?`.
    pub(super) fn capabilities(id: &str) -> String {
        format!("i={id}:p=?;{CAPABILITIES}")
    }

    /// Turns a complete builder into its notification: `None` when it has
    /// neither title nor body, though its icon is still kept.
    fn finish(&mut self, builder: Builder) -> Option<Notification> {
        let Builder {
            mut notification,
            title,
            body,
            buttons,
            icon_data,
            icon_too_large,
            icon_key,
            icon_names,
            ..
        } = builder;
        // Decoded only when shown (see `IconData`).
        notification.icon = if !icon_data.is_empty() {
            let icon = Arc::new(IconData::new(icon_data));
            if let Some(key) = icon_key {
                self.cache_icon(key, Arc::clone(&icon));
            }
            Some(icon)
        } else if icon_too_large {
            log::debug!("ignoring a notification icon larger than {MAX_ICON_BYTES} bytes");
            None
        } else {
            icon_key.and_then(|key| self.cached_icon(&key))
        };
        // Universal names first, so that `error` works everywhere; with no
        // name, the application's name may be an icon's.
        notification.icon_name = icon_names
            .first()
            .map(|name| standard_icon(name).unwrap_or(name).to_owned())
            .or_else(|| notification.app_name.clone());
        notification.buttons = String::from_utf8_lossy(&buttons)
            .split(BUTTON_SEPARATOR)
            .map(|label| truncate(clean(label), MAX_BUTTON_CHARS))
            .filter(|label| !label.trim().is_empty())
            .take(MAX_BUTTONS)
            .collect();
        let text = |bytes: &[u8]| {
            truncate(
                clean(&String::from_utf8_lossy(bytes)),
                MAX_NOTIFICATION_TEXT,
            )
        };
        let (title, body) = (text(&title), text(&body));
        // Without a title, the body takes its place.
        let (title, body) = if title.is_empty() {
            (body, String::new())
        } else {
            (title, body)
        };
        if title.is_empty() {
            return None;
        }
        notification.title = Some(title);
        notification.body = body;
        Some(notification)
    }

    fn cache_icon(&mut self, key: String, icon: Arc<IconData>) {
        self.icons.retain(|(k, _)| *k != key);
        self.icons.push((key, icon));
        // Sizes shrink as icons get decoded, so they're counted afresh.
        let mut total: usize = self.icons.iter().map(|(_, icon)| icon.size()).sum();
        while self.icons.len() > MAX_ICONS || total > MAX_CACHED_BYTES && self.icons.len() > 1 {
            total -= self.icons.remove(0).1.size();
        }
    }

    /// Drops the notifications still coming in chunks, keeping the icons.
    pub(super) fn forget_unfinished(&mut self) {
        self.building.clear();
    }

    fn cached_icon(&mut self, key: &str) -> Option<Arc<IconData>> {
        let i = self.icons.iter().position(|(k, _)| k == key)?;
        let entry = self.icons.remove(i);
        let icon = Arc::clone(&entry.1);
        self.icons.push(entry);
        Some(icon)
    }
}

/// An identifier as the spec allows it, `[a-zA-Z0-9_\-+.]`; other
/// characters are dropped, so it is safe to send back.
fn identifier(value: &[u8]) -> Option<String> {
    let id: String = value
        .iter()
        .filter(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'.'))
        .take(MAX_NAME_CHARS)
        .map(|&b| char::from(b))
        .collect();
    (!id.is_empty()).then_some(id)
}

/// A base64 name in the metadata (`f`, `n`, `s`, `t`).
fn name(value: &[u8]) -> Option<String> {
    let decoded = base64(value).ok()?;
    let name = truncate(clean(&String::from_utf8_lossy(&decoded)), MAX_NAME_CHARS);
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Text without control characters, which the spec forbids and which
/// would make a mess of the notification.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The freedesktop icon for one of the names every terminal must know.
fn standard_icon(name: &str) -> Option<&'static str> {
    Some(match name {
        "error" => "dialog-error",
        "warn" | "warning" => "dialog-warning",
        "info" => "dialog-information",
        "question" => "dialog-question",
        "help" => "help-browser",
        "file-manager" => "system-file-manager",
        "system-monitor" => "utilities-system-monitor",
        "text-editor" => "accessories-text-editor",
        _ => return None,
    })
}

/// The freedesktop sound for one of the standard sound names.
fn standard_sound(name: &str) -> Option<&'static str> {
    Some(match name {
        "error" => "dialog-error",
        "warn" | "warning" => "dialog-warning",
        "info" => "dialog-information",
        "question" => "dialog-question",
        _ => return None,
    })
}
