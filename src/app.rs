//! The Wayland application: window, input, clipboard, input method and the
//! event loop tying them to the terminal and the renderer.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use smithay_client_toolkit::background_effect::{BackgroundEffectHandler, BackgroundEffectState};
use smithay_client_toolkit::compositor::{
    CompositorHandler, CompositorState, FrameCallbackData, Region, SurfaceData,
};
use smithay_client_toolkit::reexports::protocols::ext::background_effect::v1::client::ext_background_effect_manager_v1::Capability as EffectCapability;
use smithay_client_toolkit::reexports::protocols::ext::background_effect::v1::client::ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1;
use smithay_client_toolkit::data_device_manager::data_device::{DataDevice, DataDeviceHandler};
use smithay_client_toolkit::data_device_manager::data_offer::{DataOfferHandler, DragOffer};
use smithay_client_toolkit::data_device_manager::data_source::{
    CopyPasteSource, DataSourceHandler, DragSource,
};
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, ReadPipe, WritePipe};
use smithay_client_toolkit::activation::{ActivationHandler, ActivationState, RequestData};
use smithay_client_toolkit::primary_selection::PrimarySelectionManagerState;
use smithay_client_toolkit::primary_selection::device::{
    PrimarySelectionDevice, PrimarySelectionDeviceHandler,
};
use smithay_client_toolkit::primary_selection::selection::{
    PrimarySelectionSource, PrimarySelectionSourceHandler,
};
use smithay_client_toolkit::reexports::protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1;
use smithay_client_toolkit::reexports::protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::{
    self, WpFractionalScaleV1,
};
use smithay_client_toolkit::reexports::protocols::wp::primary_selection::zv1::client::zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1;
use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::wp_viewport::WpViewport;
use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use smithay_client_toolkit::reexports::protocols::wp::primary_selection::zv1::client::zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1;
use smithay_client_toolkit::dispatch2::Dispatch2;
use smithay_client_toolkit::globals::ProvidesBoundGlobal;
use smithay_client_toolkit::reexports::protocols::xdg::activation::v1::client::xdg_activation_token_v1::{
    self, XdgActivationTokenV1,
};
use smithay_client_toolkit::reexports::protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop::channel;
use smithay_client_toolkit::reexports::calloop::ping;
use smithay_client_toolkit::reexports::calloop::generic::{Generic, NoIoDrop};
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::{
    EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken,
};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::csd_frame::WindowState;
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{
    Keymap,
    KeyEvent, KeyboardData, KeyboardHandler, Keysym, Modifiers, RawModifiers,
};
use smithay_client_toolkit::seat::pointer::{
    CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::reexports::csd_frame::{
    DecorationsFrame, FrameAction, FrameClick, ResizeEdge,
};
use smithay_client_toolkit::reexports::protocols::xdg::shell::client::xdg_toplevel::ResizeEdge as XdgResizeEdge;
use smithay_client_toolkit::seat::pointer::PointerData;
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::xdg::window::{
    DecorationMode, Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::subcompositor::SubcompositorState;
use sctk_adwaita::theme::ColorTheme;
use sctk_adwaita::{AdwaitaFrame, FrameConfig};
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use wayland_client::globals;
use xkbcommon::xkb;
use wayland_client::protocol::wl_data_device::WlDataDevice;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::wl_data_source::WlDataSource;
use wayland_client::protocol::wl_output;
use wayland_client::{Connection, Proxy, QueueHandle};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3;
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::{
    self, ChangeCause, ContentHint, ContentPurpose, ZwpTextInputV3,
};

use crate::config::{Config, OutputClick, RendererKind, StartupMode};
use crate::drop;
use crate::editor::{self, Position, TempFile};
use crate::file_marks::{FileMark, FileMarks, MarkRows};
use crate::font::{self, Fonts};
use crate::glide::Glide;
use crate::hints::{self, Hints, Patterns};
use crate::ime::{Content, ImeState, Surrounding};
use crate::input::{
    self, DetailedKind, DetailedMouseEvent, Key, KeyAction, KeyModes, MouseAction, MouseButton,
    MouseEvent,
};
use crate::instance::{self, Client, DecodeError, Received, Reply, Server};
use crate::keybinds::{Action, Wheel};
use crate::links::{self, Detector, Link};
use crate::notify::{self, Bus, RateLimit};
use crate::pty::{Foreground, Pty, WindowSize};
use crate::pty_reader::PtyReader;
use crate::renderer::{self, Frame, Renderer, Theme, gl, software};
use crate::search::{self, Direction, Matches};
use crate::selection::{self, Point, Selection, Unit};
use crate::terminal::graphics::{Decode, Decoded};
use crate::terminal::scroll_region::{self, Follow, FollowSteps, RegionMove};
use crate::terminal::{
    ClipboardWrite, CursorStyle, Fed, FinishedCommand, Flags, MAX_TITLE_CHARS, MouseEncoding,
    MouseMode, Notification, NotifyRequest, Screen, Terminal, truncate,
};
use crate::vi::{self, ViMode};
use crate::watch;
use smithay_client_toolkit::seat::pointer::AxisScroll;
use std::process::{Command, Stdio};
use wayland_client::protocol::wl_keyboard::WlKeyboard;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_pointer::{AxisRelativeDirection, AxisSource, WlPointer};
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm;
use wayland_client::protocol::wl_surface::WlSurface;

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
/// What to do with the target a hint picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HintAction {
    Copy,
    Open,
    /// Type it at the cursor, as a paste.
    Insert,
    /// Open it, or copy it when it can't be opened.
    Default,
}

/// What the highlighted matches in view depend on: when none of it changed,
/// the matches are the same.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchViewKey {
    query: String,
    found: Option<(Point, Point)>,
    display_offset: usize,
    size: (usize, usize),
    changes: Option<u64>,
}

/// A scrollback search: the query and the current match.
struct Search {
    query: String,
    found: Option<(Point, Point)>,
    /// A query that matched nothing, while the screen hasn't changed: any
    /// query that extends it matches nothing either, without a search.
    failed: Option<String>,
    /// Which way typing searches: up the scrollback (`?`, the `search`
    /// binding) or down (`/` in vi mode).
    direction: Direction,
    /// Where the search starts: the bottom, or the vi cursor.
    origin: Point,
}

impl Search {
    /// Follows the text over the `steps` output took it. A match that a
    /// region cut, moved only a part of or out of its rectangle is dropped.
    fn follow_output(&mut self, steps: FollowSteps<'_>, screen: &Screen) {
        for step in steps.clone() {
            match step {
                Follow::Scroll(lines) => self.origin.line -= lines,
                Follow::Move(mv) => self.origin = selection::land(self.origin, mv),
            }
        }
        if let Some(found) = self.found {
            self.found =
                selection::follow_span(screen, found, &selection::LiveRows::default(), steps);
        }
    }

    /// The text of the search bar.
    fn bar(&self) -> String {
        let status = if self.found.is_none() && !self.query.is_empty() {
            " (not found)"
        } else {
            ""
        };
        format!("search{status}: {}", self.query)
    }

    /// Moves to the next match in `direction` from the current one (or from
    /// where the search started), wrapping around at the ends.
    /// `inclusive` keeps the current match if it still matches: the query
    /// changed. Returns the new match, `Some(None)` when the query matches
    /// nothing any more, or `None` when nothing changed.
    fn step(
        &mut self,
        screen: &Screen,
        direction: Direction,
        inclusive: bool,
    ) -> Option<Option<(Point, Point)>> {
        if inclusive
            && self.found.is_none()
            && self
                .failed
                .as_ref()
                .is_some_and(|failed| self.query.starts_with(failed.as_str()))
        {
            // Typing on after a miss: every keystroke would scan the whole
            // history again for nothing.
            return None;
        }
        let (from, keep) = match self.found {
            Some(found) => (found.0, inclusive),
            None => (self.origin, false),
        };
        match search::find_wrapping(screen, &self.query, from, direction, keep) {
            Some(found) => {
                self.found = Some(found);
                self.failed = None;
                Some(Some(found))
            }
            // Moving past the last match keeps it; a changed query that
            // matches nothing clears it.
            None if inclusive => {
                self.found = None;
                self.failed = (!self.query.is_empty()).then(|| self.query.clone());
                Some(None)
            }
            None => None,
        }
    }
}

/// A path from the text that was checked for a hovered link.
struct ResolvedPath {
    /// The path as written.
    text: String,
    /// The working directory it was relative to, if it was relative.
    dir: Option<PathBuf>,
    /// The file it names, if there is one.
    file: Option<String>,
    /// When it was checked: files come and go, so the answer is only kept
    /// for `RESOLVED_PATH_TTL`.
    checked: Instant,
}

/// How long a hovered path's existence check is trusted.
const RESOLVED_PATH_TTL: Duration = Duration::from_secs(1);

/// Clicks on the same cell within this many milliseconds of each other make
/// a double or triple click.
const DOUBLE_CLICK_MS: u32 = 400;
/// Longest a program can hold drawing with synchronized output (mode 2026),
/// in case it never ends the update.
const SYNC_TIMEOUT: Duration = Duration::from_millis(150);
/// How long a blinking cursor stays on, then off.
const BLINK: Duration = Duration::from_millis(500);
/// How long a notice (such as "Copied 3 lines") stays up.
const NOTICE: Duration = Duration::from_millis(1500);
/// How long the child gets to exit after hanging up, for its exit status.
const CHILD_EXIT_WAIT: Duration = Duration::from_millis(100);
/// The most clipboard data pasted; a client that keeps sending gets dropped.
const MAX_PASTE: usize = 64 << 20;
/// How long a paste may go without data before it is given up on: a
/// client that offers data and never sends it would otherwise keep its
/// pipe open for as long as the window.
const PASTE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a client asking for the selection may take nothing.
const SELECTION_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// How many selection writes may wait for their readers at once.
const MAX_SELECTION_WRITERS: usize = 16;
/// How long to wait after a frame failed to draw, and how many failures in a
/// row close the window.
const DRAW_RETRY: Duration = Duration::from_millis(200);
const MAX_DRAW_FAILURES: u32 = 50;
/// How long a jotty handing over its window may take to send its request.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait before accepting other jottys again after an error
/// (such as running out of file descriptors).
const ACCEPT_RETRY: Duration = Duration::from_secs(1);
const PASTE_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

/// The configured cursor style.
fn cursor_style(config: &Config) -> CursorStyle {
    CursorStyle {
        shape: config.terminal.cursor_shape,
        blink: config.terminal.cursor_blink,
    }
}

/// A duration as a notification shows it: `12s`, `4m 05s`, `1h 03m`.
fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    match (h, m) {
        (0, 0) => format!("{s}s"),
        (0, _) => format!("{m}m {s:02}s"),
        _ => format!("{h}h {m:02}m"),
    }
}

/// The preferred text type among those a paste offer has.
fn paste_mime(offered: &[String]) -> Option<String> {
    PASTE_MIMES
        .iter()
        .find(|m| offered.iter().any(|o| o == *m))
        .map(|m| m.to_string())
}

/// Parts of a scroll step not used yet, per direction: a touchpad's diagonal
/// movement must not add up to a step in either.
#[derive(Default)]
struct Accumulated {
    vertical: f64,
    horizontal: f64,
    /// Touchpad pixels not yet given to the view, less than one.
    pixels: f64,
}

/// What reporting in the detailed encoding (`?5523`) keeps between events.
#[derive(Default)]
struct DetailedMouse {
    serial: u32,
    /// The compositor's time of the last pointer event.
    time: u32,
    /// Whether the program was told the pointer entered, and not yet that
    /// it left.
    inside: bool,
    /// The cell and the pixel of the last event.
    at: ((usize, usize), (i64, i64)),
    /// The time, button, pixel and count of the last press.
    last_press: Option<(u32, MouseButton, (i64, i64), u32)>,
    /// The count of the last press of each button, for its release.
    counts: [u32; 3],
    /// Pixels scrolled and not yet reported, less than one.
    pixels: (f64, f64),
    /// A touchpad scroll gesture is under way.
    scrolling: bool,
    /// The source the compositor gave the gesture.
    source: Option<u8>,
}

impl DetailedMouse {
    /// The press count kept for `button`; 1 for a button that has none.
    fn count(&self, button: MouseButton) -> u32 {
        button.index().map_or(1, |i| self.counts[i])
    }

    fn set_count(&mut self, button: MouseButton, count: u32) {
        if let Some(i) = button.index() {
            self.counts[i] = count;
        }
    }
}

#[derive(Clone, Copy)]
enum Axis {
    Vertical,
    Horizontal,
}

/// How long to wait after failing to reach the session bus before trying
/// again, as connecting takes a thread and may take seconds.
const BUS_RETRY: Duration = Duration::from_secs(30);
/// Notifications kept while the session bus connects.
const MAX_QUEUED_NOTIFICATIONS: usize = 4;

/// Getting notifications to the session bus, around the bus itself.
struct Notifier {
    limit: RateLimit,
    /// A thread is connecting to the session bus.
    connecting: bool,
    /// No connecting before this, after a failure.
    retry_at: Option<Instant>,
    /// The window, title and notification of those waiting for the
    /// connection.
    queued: Vec<(WindowId, String, Notification)>,
    /// A loop source is waiting for the bus to take queued messages.
    write_queued: bool,
    /// The timer that closes notifications whose program gave them a
    /// time, and when it fires.
    expiry: Option<(RegistrationToken, Instant)>,
}

impl Notifier {
    fn new() -> Self {
        Notifier {
            limit: RateLimit::new(Instant::now()),
            connecting: false,
            retry_at: None,
            queued: Vec::new(),
            write_queued: false,
            expiry: None,
        }
    }
}

/// Identifies a window, for loop sources and notifications that refer back
/// to it after it may have closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowId(u32);

/// What a new window runs, and where.
#[derive(Debug, Default)]
pub struct Spawn {
    /// Program and arguments to run instead of the shell.
    pub command: Option<Vec<OsString>>,
    /// The child's directory, instead of jotty's.
    pub cwd: Option<PathBuf>,
    /// The child's environment, instead of jotty's.
    pub env: Option<Vec<(OsString, OsString)>>,
    /// An xdg-activation token from whoever asked for the window, to give
    /// it focus.
    pub activation_token: Option<String>,
    /// The window's application ID instead of the config's.
    pub app_id: Option<String>,
    /// The window's title, whatever the program sets.
    pub title: Option<String>,
    /// A file the command reads, removed when the window closes.
    pub temp_file: Option<TempFile>,
}

/// Whether a blink that started its on phase at `epoch` is off now.
fn blinked_off(epoch: Instant) -> bool {
    (epoch.elapsed().as_millis() / BLINK.as_millis()) % 2 == 1
}

/// Time until a blink that started its on phase at `epoch` next turns on
/// or off.
fn until_phase(epoch: Instant) -> Duration {
    let into_phase = epoch.elapsed().as_nanos() % BLINK.as_nanos();
    BLINK - Duration::from_nanos(into_phase as u64)
}

/// What output may move, recorded before it comes so that the selection,
/// marks and the vi cursor can follow their text.
struct BeforeOutput {
    scrolled: u64,
    alt: bool,
    selected: Option<selection::LiveRows>,
    marked: MarkRows,
}

/// Something a window asks of the whole application, done after the event
/// that asked for it.
enum Request {
    ReloadConfig,
    NewWindow(Spawn),
}

/// The application: what all windows share, and the windows.
pub struct App {
    shared: Shared,
    windows: Vec<TermWindow>,
    /// The exit code of the last window's child, which becomes jotty's.
    exit_code: u8,
}

/// The Wayland globals, the seat's devices and the state that goes with
/// them, the config, and the session bus: what all windows share.
struct Shared {
    qh: QueueHandle<App>,
    loop_handle: LoopHandle<'static, App>,
    conn: Connection,
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    /// Shared with the decorations frames.
    compositor: Arc<CompositorState>,
    xdg_shell: XdgShell,
    /// For the decorations frame drawn when the compositor wants
    /// client-side decorations; without it, the window goes undecorated.
    subcompositor: Option<Arc<SubcompositorState>>,
    /// The frames' light or dark theme, asked of the desktop once (it
    /// takes a `dbus-send`).
    frame_theme: OnceCell<ColorTheme>,
    shm: Shm,
    /// Both are needed for fractional scaling.
    viewporter: Option<WpViewporter>,
    fractional_manager: Option<WpFractionalScaleManagerV1>,
    data_device_manager: Option<DataDeviceManagerState>,
    primary_selection_manager: Option<PrimarySelectionManagerState>,
    /// xdg-activation, to mark the window urgent when the bell rings.
    activation: Option<ActivationState>,
    /// The session bus, for desktop notifications; connected on the first
    /// one, with the loop source that reads it.
    bus: Option<(Bus, RegistrationToken)>,
    notifier: Notifier,
    /// The loop source accepting other jottys, when serving them.
    server_source: Option<RegistrationToken>,
    text_input_manager: Option<ZwpTextInputManagerV3>,
    background_effect: BackgroundEffectState,

    config: Rc<Config>,
    /// The `--config` file, reloaded when it changes.
    config_path: Option<PathBuf>,
    /// A reload is scheduled (changes come in bursts while a file is saved).
    reload_pending: bool,
    links: Detector,
    /// What hints label besides links.
    hint_patterns: Patterns,
    /// What windows asked for, done once the current event is handled.
    requests: Vec<Request>,
    next_window: u32,

    keyboard: Option<WlKeyboard>,
    /// The window with keyboard focus.
    keyboard_focus: Option<WindowId>,
    modifiers: Modifiers,
    /// Our own copy of the keyboard's keymap, to find what a key produces
    /// without modifiers (for key bindings), and the active layout.
    keymap: Option<xkb::Keymap>,
    layout: u32,
    /// Serial of the latest input event, for clipboard requests.
    last_serial: u32,
    /// Keys whose press went to the program, by key code, so that their
    /// release goes there too (kitty keyboard protocol).
    sent_keys: HashSet<u32>,
    pointer: Option<ThemedPointer>,
    data_device: Option<DataDevice>,
    copy_source: Option<(CopyPasteSource, String)>,
    /// A file or directory being dragged out, until the drop is done.
    drag_out: Option<DragOut>,
    /// The primary selection: set by selecting text, pasted by middle click.
    primary_device: Option<PrimarySelectionDevice>,
    primary_source: Option<(PrimarySelectionSource, String)>,
    text_input: Option<ZwpTextInputV3>,
    /// The window the input method is working in.
    ime_focus: Option<WindowId>,
}

/// The state of one terminal window: its Wayland objects, the terminal and
/// the child behind it, input, selection and rendering.
struct TermWindow {
    id: WindowId,
    qh: QueueHandle<App>,
    loop_handle: LoopHandle<'static, App>,
    config: Rc<Config>,
    /// Frames in a row that failed to draw.
    draw_failures: u32,
    /// Present once the compositor agreed to blur behind the window.
    blur: Option<ExtBackgroundEffectSurfaceV1>,

    // Declared before `window` so the EGL surface is destroyed before the
    // wl_surface it renders to.
    renderer: Renderer,
    /// The title bar and borders, while the compositor wants client-side
    /// decorations. Declared before `window`: its subsurfaces are children
    /// of the window's surface.
    frame: Option<AdwaitaFrame<App>>,
    window: Window,
    /// The smallest size of the terminal area, in logical pixels.
    min_size: (u32, u32),
    /// The window title, also for a decorations frame created later and
    /// notifications without one.
    title: String,
    /// Programs can't change the title (`--title`).
    title_fixed: bool,
    app_id: String,
    term: Terminal,
    pty: Pty,
    /// The loop source woken by `pty_reader`, removed when the window
    /// closes.
    pty_source: Option<RegistrationToken>,
    pty_reader: PtyReader,
    /// The last output taken from `pty_reader`, whose buffer goes back to
    /// it.
    pty_output: Vec<u8>,
    /// While an image is decoded on another thread, the number of that job
    /// and the output read after it, which waits, and the pty source with
    /// it.
    paused_output: Option<(u64, Vec<u8>)>,
    /// What the file system said of the paths hints or file marks asked
    /// about, looked up off the event loop (see [`TermWindow::look_up`]).
    fs_lookups: HashMap<PathBuf, Option<FileKind>>,
    /// The request waiting for file system lookups, and the job that
    /// answers it; the job of an older request may be running instead.
    fs_wait: Option<(u64, FsWait)>,
    fs_jobs: u64,
    /// Whether a lookup thread is running. There is one at most, as one
    /// stuck on a dead mount never returns.
    fs_busy: bool,
    /// The number of the last image decoding job.
    decode_jobs: u64,
    /// The loop source writing what the pty couldn't take yet, if any.
    pty_writer: Option<RegistrationToken>,
    /// The moves regions made in the output being handled, kept to reuse
    /// its room.
    region_moves: Vec<RegionMove>,
    /// The buffers of the selected rows' fingerprints, kept to reuse their
    /// room between reads.
    live_rows: selection::LiveRows,
    /// The same for the file marks.
    mark_rows: MarkRows,

    /// Window size in logical pixels and the scale factor, which is
    /// fractional with wp-fractional-scale.
    size: (u32, u32),
    scale: f64,
    /// With fractional scaling, the buffer is drawn at the scaled size and
    /// the viewport maps it back to the logical size.
    viewport: Option<WpViewport>,
    fractional_scale: Option<WpFractionalScaleV1>,
    font_points: f32,
    configured: bool,
    /// The screen changed and needs drawing.
    dirty: bool,
    /// A frame callback is outstanding; drawing waits for it.
    frame_pending: bool,
    /// A frame callback was asked for by a draw that failed, and is due
    /// with the next commit.
    frame_callback_uncommitted: bool,
    /// When the program started a synchronized update that is still open.
    /// Which one, by its number, and whether it has taken too long.
    sync_hold: Option<(u64, bool)>,
    /// The window is to close.
    exit: bool,
    /// The child's side of the pty is gone.
    pty_closed: bool,

    focused: bool,
    /// Whether the window has had keyboard focus yet.
    ever_focused: bool,
    /// The compositor says the window can't be seen (minimized, on another
    /// workspace or covered).
    suspended: bool,
    /// A clipboard write (OSC 52) that came before the window first had
    /// keyboard focus, done when it gets it: compositors only take a
    /// selection with the serial of an input event the window received.
    pending_clipboard_write: Option<ClipboardWrite>,
    pointer_pos: (f64, f64),
    scroll_accum: Accumulated,
    /// The smooth scroll of wheel notches in progress, if any.
    glide: Option<Glide>,
    /// Button held down while reporting to the program, if any.
    held_buttons: Vec<MouseButton>,
    /// Cell (or pixel, for `?1016`) of the last reported pointer event, to
    /// report motion once per cell (or pixel).
    mouse_cell: Option<(usize, usize)>,
    detail: DetailedMouse,
    selection: Option<Selection>,
    selecting: bool,
    /// Scrollback search in progress.
    search: Option<Search>,
    /// The highlighted matches last computed for the search bar, with what
    /// they were computed from.
    search_view: Option<(SearchViewKey, Matches)>,
    /// The last search's query and direction, for `n` and `N` in vi mode.
    last_search: Option<(String, Direction)>,
    /// Vi mode, when on: a keyboard cursor over the screen and scrollback.
    vi: Option<ViMode>,
    /// Hint labels over the screen, while picking one with the keyboard.
    hints: Option<Hints>,
    /// The link under the pointer while Ctrl is held, drawn underlined.
    hovered_link: Option<Link>,
    /// The last path checked for a hovered link, with its working
    /// directory and what it resolved to; checking touches the file system.
    resolved_path: Option<ResolvedPath>,
    /// Whether a path for a hovered link is being checked, off the event
    /// loop. There is one check at most, as one stuck on a dead mount
    /// never returns.
    hover_busy: bool,
    /// Whether the compositor was asked for attention since the window
    /// was last focused: once is enough, and a bell per byte isn't.
    attention_requested: bool,
    /// The cell the pointer was last checked for a link in.
    hover_cell: Option<Point>,
    /// When a link was last clicked.
    last_link_click: Option<u32>,
    pointer_inside: bool,
    /// The pointer was hidden by typing (`hide_pointer_while_typing`).
    pointer_hidden: bool,
    /// When a blinking cursor last started its on phase.
    blink_epoch: Instant,
    /// When blinking text started its on phase; unlike the cursor, typing
    /// doesn't restart it.
    text_blink_epoch: Instant,
    /// Whether the blink timer runs.
    blink_timer: bool,
    /// A short message drawn in the top right corner (over vi mode's
    /// label) until the given time, such as what was just copied.
    notice: Option<(String, Instant)>,
    /// Whether the timer that takes the notice down runs.
    notice_timer: bool,
    /// Runs a command given to jotty rather than the shell.
    runs_command: bool,
    /// The dialog that asks whether to close the window, while it is up.
    close_dialog: Option<Vec<String>>,
    /// The key that took the dialog down, until another is pressed: its
    /// repeats, if it is held, aren't for the program.
    dialog_key: Option<u32>,
    /// The cursor last set over the decorations frame, to set it only
    /// when it changes.
    frame_cursor: Option<CursorIcon>,
    /// A cell marked by Shift+click; the next Shift+click selects from it.
    shift_mark: Option<Point>,
    /// Files and directories marked with Ctrl+right click or drag, to
    /// drag out together.
    file_marks: FileMarks,
    /// Where the current Ctrl+right press started marking.
    mark_sweep: Option<Point>,
    /// The file the program was given to read (`Spawn::temp_file`), kept
    /// only to be removed when the window goes.
    _temp_file: Option<TempFile>,
    /// The current left press was a Shift+click (it marks a cell unless
    /// it becomes a drag).
    shift_press: bool,
    /// Time, cell and count (1-3) of the last left click, to detect double
    /// and triple clicks.
    last_click: Option<(u32, Point, u8)>,
    /// The current left press was a Ctrl+press: on a file or directory it
    /// becomes a drag once the pointer moves, on a link it opens it unless
    /// the pointer moves.
    ctrl_press: Option<CtrlPress>,

    /// The seat's text input, while the input method works in this window.
    text_input: Option<ZwpTextInputV3>,
    ime: ImeState,
    ime_caused_change: bool,
    ime_cursor_rect: (i32, i32, i32, i32),
}

/// Runs the first window, and the ones opened from it, until all are
/// closed. `config_path` is the config file given on the command line. With
/// a `server`, other jottys can hand their windows over to this one.
pub fn run(
    config: Config,
    config_path: Option<PathBuf>,
    spawn: Spawn,
    server: Option<Server>,
) -> Result<u8, Box<dyn Error>> {
    let conn =
        Connection::connect_to_env().map_err(|e| format!("cannot connect to Wayland: {e}"))?;
    let (globals, event_queue) = globals::registry_queue_init::<App>(&conn)?;
    let qh = event_queue.handle();
    let mut event_loop: EventLoop<App> = EventLoop::try_new()?;
    let loop_handle = event_loop.handle();
    WaylandSource::new(conn.clone(), event_queue)
        .insert(loop_handle.clone())
        .map_err(|e| format!("cannot watch the Wayland socket: {e}"))?;

    let compositor =
        Arc::new(CompositorState::bind(&globals, &qh).map_err(|e| format!("wl_compositor: {e}"))?);
    let xdg_shell = XdgShell::bind(&globals, &qh).map_err(|e| format!("xdg_wm_base: {e}"))?;
    let shm = Shm::bind(&globals, &qh).map_err(|e| format!("wl_shm: {e}"))?;
    let subcompositor = SubcompositorState::bind(compositor.wl_compositor().clone(), &globals, &qh)
        .map(Arc::new)
        .map_err(|e| log::info!("no wl_subcompositor, no client-side decorations: {e}"))
        .ok();
    let background_effect = BackgroundEffectState::new(&globals, &qh);
    if config.window.blur
        && background_effect
            .ext_background_effect_manager_v1()
            .is_err()
    {
        log::warn!("blur requested, but the compositor lacks ext-background-effect-v1");
    }
    let data_device_manager = DataDeviceManagerState::bind(&globals, &qh).ok();
    let activation = ActivationState::bind(&globals, &qh)
        .map_err(|e| log::info!("no xdg-activation, the bell won't mark the window urgent: {e}"))
        .ok();
    let primary_selection_manager = PrimarySelectionManagerState::bind(&globals, &qh)
        .map_err(|e| log::info!("no primary selection: {e}"))
        .ok();
    let text_input_manager = globals
        .bind::<ZwpTextInputManagerV3, _, _>(&qh, 1..=1, TextInputManagerData)
        .map_err(|e| log::warn!("text-input-v3 unavailable, no input method support: {e}"))
        .ok();
    // Fractional scaling needs both protocols; otherwise the scale is the
    // integer buffer scale.
    let viewporter = globals
        .bind::<WpViewporter, _, _>(&qh, 1..=1, ScaleData)
        .ok();
    let fractional_manager = globals
        .bind::<WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ScaleData)
        .ok();
    if viewporter.is_none() || fractional_manager.is_none() {
        log::info!("no fractional scaling (wp-fractional-scale or wp-viewporter missing)");
    }
    let links = links_detector(&config);
    let hint_patterns = hint_patterns(&config);

    let mut app = App {
        shared: Shared {
            qh: qh.clone(),
            loop_handle,
            conn: conn.clone(),
            registry_state: RegistryState::new(&globals),
            seat_state: SeatState::new(&globals, &qh),
            output_state: OutputState::new(&globals, &qh),
            compositor,
            xdg_shell,
            subcompositor,
            frame_theme: OnceCell::new(),
            shm,
            viewporter,
            fractional_manager,
            data_device_manager,
            primary_selection_manager,
            activation,
            bus: None,
            notifier: Notifier::new(),
            server_source: None,
            text_input_manager,
            background_effect,
            config: Rc::new(config),
            config_path,
            reload_pending: false,
            links,
            hint_patterns,
            requests: Vec::new(),
            next_window: 0,
            keyboard: None,
            keyboard_focus: None,
            modifiers: Modifiers::default(),
            keymap: None,
            layout: 0,
            last_serial: 0,
            sent_keys: HashSet::new(),
            pointer: None,
            data_device: None,
            copy_source: None,
            drag_out: None,
            primary_device: None,
            primary_source: None,
            text_input: None,
            ime_focus: None,
        },
        windows: Vec::new(),
        exit_code: 0,
    };
    app.open_window(spawn)?;
    if let Some(server) = &server {
        app.serve(server);
    }

    app.watch_config();
    // SCTK reports only seats added later through `new_seat`.
    let seats: Vec<_> = app.shared.seat_state.seats().collect();
    for seat in seats {
        app.new_seat(&conn, &qh, seat);
    }

    while !app.windows.is_empty() {
        let streaming = app.take_streams();
        event_loop.dispatch(streaming.then_some(Duration::ZERO), &mut app)?;
        app.after_dispatch();
    }
    Ok(app.exit_code)
}

/// The link detector for the file kinds and URL patterns in `config`.
fn links_detector(config: &Config) -> Detector {
    let kinds = config.files.extensions_by_precedence();
    Detector::try_new(&kinds, &config.url.regex).expect("checked by Config::check")
}

/// The patterns that hints label besides links, from `config`.
fn hint_patterns(config: &Config) -> Patterns {
    Patterns::try_new(&config.hints.regex).expect("checked by Config::check")
}

/// Starts a link's launcher, and reaps it in the background so that it
/// doesn't linger as a zombie.
fn spawn_launcher(command: &mut Command) {
    let program = command.get_program().to_string_lossy().into_owned();
    match command.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || match child.wait() {
                Ok(status) if !status.success() => {
                    log::warn!("{program} failed to open the link: {status}")
                }
                _ => {}
            });
        }
        Err(e) => log::warn!("cannot run {program}: {e}"),
    }
}

/// The size of a grid of `cols` by `rows` cells, in the cells and in pixels.
fn window_size(cols: usize, rows: usize, cell: font::CellMetrics) -> WindowSize {
    let px = |count: usize, size: u32| (count as u32 * size).min(u16::MAX.into()) as u16;
    WindowSize {
        cols: cols as u16,
        rows: rows as u16,
        width: px(cols, cell.width),
        height: px(rows, cell.height),
    }
}

/// The smallest window size, in logical pixels: two columns and a row
/// plus the padding, from physical cell sizes and padding at `scale`.
fn min_window_size(cell_width: u32, cell_height: u32, padding: u32, scale: f64) -> (u32, u32) {
    let logical = |v: u32| (f64::from(v) / scale).ceil() as u32;
    (
        logical(cell_width * 2 + 2 * padding),
        logical(cell_height + 2 * padding),
    )
}

/// The exit code that reports how the child ended, as a shell would.
fn exit_code(status: ExitStatus) -> u8 {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => code as u8,
        (None, Some(signal)) => 128u8.wrapping_add(signal as u8),
        (None, None) => 1,
    }
}

impl TermWindow {
    /// Creates a window and starts its child.
    fn open(shared: &mut Shared, id: WindowId, spawn: Spawn) -> Result<Self, Box<dyn Error>> {
        let config = Rc::clone(&shared.config);
        let qh = &shared.qh;
        let load_fonts = || {
            Fonts::try_new(
                &config.font.family,
                &config.font.fallback,
                font::points_to_px(config.font.size, 1.0),
                config.font.ligatures,
            )
        };
        let fonts = load_fonts()?;
        let cell = fonts.metrics;
        let pad = config.window.padding;
        let cols = u32::from(config.window.columns);
        let lines = u32::from(config.window.lines);
        let size = (cols * cell.width + 2 * pad, lines * cell.height + 2 * pad);

        let surface = shared.compositor.create_surface(qh);
        let window = shared
            .xdg_shell
            .create_window(surface, WindowDecorations::RequestServer, qh);
        let title_fixed = spawn.title.is_some();
        // Too long a title or application ID would get jotty disconnected.
        let text = |own: Option<String>, default: &String| {
            truncate(own.unwrap_or_else(|| default.clone()), MAX_TITLE_CHARS)
        };
        let title = text(spawn.title, &config.window.title);
        let app_id = text(spawn.app_id, &config.window.app_id);
        window.set_title(title.clone());
        window.set_app_id(app_id.clone());
        let min_size = min_window_size(cell.width, cell.height, pad, 1.0);
        window.set_min_size(Some(min_size));
        // Before the first commit, so the first configure has the size.
        match config.window.startup_mode {
            StartupMode::Windowed => {}
            StartupMode::Maximized => window.set_maximized(),
            StartupMode::Fullscreen => window.set_fullscreen(None),
        }
        if config.window.opacity >= 1.0 {
            // Lets the compositor skip drawing what is behind the window.
            set_whole_region(&shared.compositor, |region| {
                window.wl_surface().set_opaque_region(region)
            });
        }
        let (viewport, fractional_scale) = match (&shared.viewporter, &shared.fractional_manager) {
            (Some(viewporter), Some(manager)) => (
                Some(viewporter.get_viewport(window.wl_surface(), qh, ScaleData)),
                Some(manager.get_fractional_scale(
                    window.wl_surface(),
                    qh,
                    FractionalScaleData(id),
                )),
            ),
            _ => (None, None),
        };
        window.commit();

        let theme = Theme::from_config(&config);
        let mut fonts = Some(fonts);
        let gpu = match config.window.renderer {
            // SAFETY: the display outlives the renderer (the event loop holds a
            // connection until after `App` is dropped), and `TermWindow` drops
            // the renderer before the window.
            RendererKind::Gpu => match unsafe {
                gl::Renderer::try_new(
                    shared.conn.backend().display_ptr().cast(),
                    window.wl_surface().id(),
                    size,
                    fonts.take().expect("fonts are taken only here"),
                    theme.clone(),
                )
            } {
                Ok(renderer) => Some(Renderer::Gpu(Box::new(renderer))),
                Err(e) => {
                    log::warn!("cannot render with the GPU, using the CPU instead: {e}");
                    None
                }
            },
            RendererKind::Cpu => None,
        };
        let renderer = match gpu {
            Some(renderer) => renderer,
            None => Renderer::Cpu(Box::new(software::Renderer::try_new(
                &shared.shm,
                window.wl_surface().clone(),
                size,
                fonts.map_or_else(load_fonts, Ok)?,
                theme,
            )?)),
        };

        let runs_command = spawn.command.is_some();
        let (program, args) = match spawn.command {
            Some(command) => {
                let mut command = command.into_iter();
                let program = command.next().ok_or("the command is empty")?;
                (program, command.collect())
            }
            None => (
                config
                    .terminal
                    .shell
                    .clone()
                    .unwrap_or_else(crate::pty::default_shell)
                    .into(),
                Vec::new(),
            ),
        };
        // The pixel size of the grid, from which programs work out the cell
        // size for images.
        let window_size = window_size(cols as usize, lines as usize, cell);
        if let (Some(activation), Some(token)) = (&shared.activation, spawn.activation_token) {
            activation.activate::<App>(window.wl_surface(), token);
        }
        let term = crate::terminfo::resolve(&config.terminal.term, &crate::terminfo::search_dirs());
        log::info!("TERM={} (terminfo: {:?})", term.name, term.terminfo);
        let pty = Pty::spawn(
            &program,
            &args,
            &term,
            window_size,
            spawn.cwd.as_deref(),
            spawn.env.as_deref(),
        )
        .map_err(|e| format!("cannot run {program:?}: {e}"))?;
        let (wake, woken) = ping::make_ping()?;
        let pty_reader = PtyReader::spawn(pty.fd().try_clone_to_owned()?, wake)
            .map_err(|e| format!("cannot read the pty: {e}"))?;
        let pty_source = shared
            .loop_handle
            .insert_source(woken, move |(), &mut (), app| {
                if let Some((shared, window)) = app.split(id) {
                    window.read_pty(shared);
                }
            })
            .map_err(|e| format!("cannot watch the pty: {e}"))?;

        let mut term = Terminal::new(cols as usize, lines as usize, config.terminal.scrollback);
        term.screen_mut()
            .set_default_colors(Theme::from_config(&config).default_colors());
        term.screen_mut()
            .set_default_cursor_style(cursor_style(&config));
        term.screen_mut().set_cell_size(cell.width, cell.height);
        let font_points = config.font.size;
        Ok(TermWindow {
            id,
            qh: qh.clone(),
            loop_handle: shared.loop_handle.clone(),
            config,
            draw_failures: 0,
            blur: None,
            renderer,
            frame: None,
            window,
            min_size,
            title,
            title_fixed,
            app_id,
            term,
            pty,
            pty_source: Some(pty_source),
            pty_reader,
            pty_output: Vec::new(),
            paused_output: None,
            fs_lookups: HashMap::new(),
            fs_wait: None,
            fs_jobs: 0,
            fs_busy: false,
            decode_jobs: 0,
            pty_writer: None,
            region_moves: Vec::new(),
            live_rows: selection::LiveRows::default(),
            mark_rows: MarkRows::default(),
            size,
            scale: 1.0,
            viewport,
            fractional_scale,
            font_points,
            configured: false,
            dirty: true,
            frame_pending: false,
            frame_callback_uncommitted: false,
            sync_hold: None,
            exit: false,
            pty_closed: false,
            focused: false,
            ever_focused: false,
            suspended: false,
            pending_clipboard_write: None,
            pointer_pos: (0.0, 0.0),
            scroll_accum: Accumulated::default(),
            glide: None,
            held_buttons: Vec::new(),
            mouse_cell: None,
            detail: DetailedMouse::default(),
            selection: None,
            selecting: false,
            search: None,
            search_view: None,
            last_search: None,
            vi: None,
            hints: None,
            hovered_link: None,
            resolved_path: None,
            hover_busy: false,
            attention_requested: false,
            hover_cell: None,
            last_link_click: None,
            pointer_inside: false,
            pointer_hidden: false,
            blink_epoch: Instant::now(),
            text_blink_epoch: Instant::now(),
            blink_timer: false,
            notice: None,
            notice_timer: false,
            runs_command,
            close_dialog: None,
            dialog_key: None,
            frame_cursor: None,
            last_click: None,
            ctrl_press: None,
            shift_mark: None,
            file_marks: FileMarks::default(),
            mark_sweep: None,
            _temp_file: spawn.temp_file,
            shift_press: false,
            text_input: None,
            ime: ImeState::default(),
            ime_caused_change: false,
            ime_cursor_rect: (0, 0, 0, 0),
        })
    }

    /// How the child ended, if it did. When it hung up the pty it is about
    /// to exit, so that gets a moment.
    fn child_status(&mut self) -> Option<ExitStatus> {
        let deadline = Instant::now() + CHILD_EXIT_WAIT;
        loop {
            match self.pty.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if self.pty_closed && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(None) => return None,
                Err(e) => {
                    log::debug!("cannot get the child's exit status: {e}");
                    return None;
                }
            }
        }
    }

    fn physical_size(&self) -> (u32, u32) {
        let scaled = |v: u32| (f64::from(v) * self.scale).round() as u32;
        (scaled(self.size.0), scaled(self.size.1))
    }

    fn padding(&self) -> u32 {
        (f64::from(self.config.window.padding) * self.scale).round() as u32
    }

    /// Applies a new scale factor: re-rasterizes the font and resizes.
    fn set_scale(&mut self, scale: f64) {
        if scale == self.scale || scale <= 0.0 {
            return;
        }
        log::info!("scale factor {scale}");
        self.scale = scale;
        if let Some(frame) = &mut self.frame {
            frame.set_scaling_factor(scale);
        }
        if self.viewport.is_none() {
            self.window.wl_surface().set_buffer_scale(scale as i32);
        }
        self.renderer
            .set_font_size(font::points_to_px(self.font_points, scale as f32));
        self.apply_size();
    }

    /// Grid dimensions that fit the window.
    fn grid_size(&self) -> (usize, usize) {
        let (w, h) = self.physical_size();
        let pad = self.padding();
        let cell = self.renderer.cell();
        let cols = (w.saturating_sub(2 * pad) / cell.width).max(1);
        let rows = (h.saturating_sub(2 * pad) / cell.height).max(1);
        (cols as usize, rows as usize)
    }

    /// Propagates a window, scale or font size change to the renderer,
    /// the terminal and the child.
    fn apply_size(&mut self) {
        if let Some(viewport) = &self.viewport {
            viewport.set_destination(self.size.0.max(1) as i32, self.size.1.max(1) as i32);
        }
        self.renderer.resize(self.physical_size());
        let (cols, rows) = self.grid_size();
        let cell = self.renderer.cell();
        let screen = self.term.screen_mut();
        let same_grid = (screen.cols(), screen.rows()) == (cols, rows);
        screen.set_cell_size(cell.width, cell.height);
        screen.resize(cols, rows);
        // The redraw below shows the change; only output needs
        // `after_output`, and a change left pending would keep the search
        // matches from being cached until the next output. A hovered link
        // moved with the text, though: the next pointer motion or output
        // looks for it again.
        if same_grid || self.hovered_link.is_none() {
            screen.take_dirty();
        }
        // The pixel size of the grid, from which programs work out the
        // cell size for images.
        let size = window_size(cols, rows, cell);
        if let Err(e) = self.pty.resize(size) {
            log::warn!("cannot resize pty: {e}");
        }
        // Compositors also configure on focus and state changes; the text
        // only moves if the grid changes.
        if !same_grid {
            self.selection = None;
            self.hints = None;
            // The text under the pointer moved: the next motion looks
            // for a link again, even within the same cell.
            self.hover_cell = None;
            // The reflowed text may match what didn't match before.
            if let Some(search) = &mut self.search {
                search.failed = None;
            }
            self.shift_mark = None;
            self.file_marks.clear();
            self.cancel_fs_wait();
            // The anchor would keep its old coordinates.
            if let Some(vi) = &mut self.vi {
                vi.end_visual();
            }
        }
        self.vi_refresh();
        self.update_min_size();
        self.request_redraw();
    }

    /// Recomputes the smallest window size, which follows the cell size
    /// and the padding.
    fn update_min_size(&mut self) {
        let cell = self.renderer.cell();
        let min_size = min_window_size(cell.width, cell.height, self.padding(), self.scale);
        if min_size != self.min_size {
            self.min_size = min_size;
            self.push_min_size();
        }
    }

    /// Tells the compositor the smallest window size, with the frame's
    /// borders if it is shown.
    fn push_min_size(&self) {
        let (w, h) = match &self.frame {
            Some(frame) if !frame.is_hidden() => {
                frame.add_borders(self.min_size.0, self.min_size.1)
            }
            _ => self.min_size,
        };
        self.window.set_min_size(Some((w, h)));
    }

    /// Shows or hides the decorations frame for `configure`, and returns
    /// the size it leaves for the terminal (`None` where the compositor
    /// leaves the size to jotty).
    fn decorate(
        &mut self,
        shared: &Shared,
        configure: &WindowConfigure,
    ) -> (Option<NonZeroU32>, Option<NonZeroU32>) {
        if configure.decoration_mode == DecorationMode::Server {
            if let Some(frame) = &mut self.frame
                && !frame.is_hidden()
            {
                frame.set_hidden(true);
                self.window.set_min_size(Some(self.min_size));
            }
            return configure.new_size;
        }
        if self.frame.is_none()
            && let Some(subcompositor) = &shared.subcompositor
        {
            // Asks the desktop for the title font and the button layout,
            // running `gsettings`, `fc-match` and `dbus-send` on this thread.
            let theme = shared.frame_theme.get_or_init(ColorTheme::auto).clone();
            match AdwaitaFrame::new(
                &self.window,
                &shared.shm,
                Arc::clone(&shared.compositor),
                Arc::clone(subcompositor),
                self.qh.clone(),
                FrameConfig::new(theme),
            ) {
                Ok(mut frame) => {
                    frame.set_scaling_factor(self.scale);
                    frame.set_title(self.title.clone());
                    self.frame = Some(frame);
                }
                Err(e) => log::warn!("cannot create the window decorations: {e}"),
            }
        }
        let Some(frame) = &mut self.frame else {
            return configure.new_size;
        };
        if frame.is_hidden() {
            frame.set_hidden(false);
        }
        // The state first: borders depend on it (none when fullscreen).
        frame.update_state(configure.state);
        frame.update_wm_capabilities(configure.capabilities);
        let (min_w, min_h) = frame.add_borders(self.min_size.0, self.min_size.1);
        self.window.set_min_size(Some((min_w, min_h)));
        match configure.new_size {
            (Some(w), Some(h)) => frame.subtract_borders(w, h),
            _ => (None, None),
        }
    }

    /// Sets the window geometry to the terminal area and its frame. Without
    /// a frame, the geometry is left to its default, the surface's extents.
    fn set_window_geometry(&mut self) {
        // Its `set_window_geometry` takes unsigned offsets; the frame's are negative.
        use smithay_client_toolkit::shell::xdg::XdgSurface;

        let (w, h) = (self.size.0.max(1), self.size.1.max(1));
        let Some(frame) = &mut self.frame else {
            return;
        };
        // A hidden frame (the compositor went back to server-side
        // decorations) resets it to the surface.
        let (x, y, outer) = if frame.is_hidden() {
            (0, 0, (w, h))
        } else {
            frame.resize(
                NonZeroU32::new(w).expect("clamped to 1"),
                NonZeroU32::new(h).expect("clamped to 1"),
            );
            let (x, y) = frame.location();
            (x, y, frame.add_borders(w, h))
        };
        self.window
            .xdg_surface()
            .set_window_geometry(x, y, outer.0 as i32, outer.1 as i32);
    }

    /// Handles a pointer event on the decorations frame.
    fn frame_pointer_event(
        &mut self,
        shared: &mut Shared,
        conn: &Connection,
        event: &PointerEvent,
    ) {
        let Some(frame) = &mut self.frame else {
            return;
        };
        let (x, y) = event.position;
        let cursor = match event.kind {
            PointerEventKind::Enter { .. } => {
                self.frame_cursor = None;
                frame.click_point_moved(Duration::ZERO, &event.surface.id(), x, y)
            }
            PointerEventKind::Motion { time } => frame.click_point_moved(
                Duration::from_millis(time.into()),
                &event.surface.id(),
                x,
                y,
            ),
            PointerEventKind::Leave { .. } => {
                frame.click_point_left();
                // Leaving doesn't mark the frame dirty, so a hovered button
                // would stay highlighted; setting the same title does.
                frame.set_title(self.title.clone());
                None
            }
            PointerEventKind::Press {
                button,
                serial,
                time,
            }
            | PointerEventKind::Release {
                button,
                serial,
                time,
            } => {
                let click = match button {
                    BTN_LEFT => FrameClick::Normal,
                    BTN_RIGHT => FrameClick::Alternate,
                    _ => return,
                };
                let pressed = matches!(event.kind, PointerEventKind::Press { .. });
                // The frame asks for the window menu on both press and
                // release of the right button.
                if click == FrameClick::Alternate && !pressed {
                    return;
                }
                if let Some(action) =
                    frame.on_click(Duration::from_millis(time.into()), click, pressed)
                {
                    self.frame_action(shared, serial, action);
                }
                None
            }
            PointerEventKind::Axis { .. } => None,
        };
        if let (Some(cursor), Some(pointer)) = (cursor, &shared.pointer)
            && self.frame_cursor != Some(cursor)
        {
            self.frame_cursor = Some(cursor);
            if let Err(e) = pointer.set_cursor(conn, cursor) {
                log::debug!("cannot set cursor: {e}");
            }
        }
        // Hovering a button highlights it.
        if self.frame.as_ref().is_some_and(|f| f.is_dirty()) {
            self.request_redraw();
        }
    }

    /// Does what a click on the decorations frame asks for.
    fn frame_action(&mut self, shared: &Shared, serial: u32, action: FrameAction) {
        let Some(seat) = shared
            .pointer
            .as_ref()
            .and_then(|p| p.pointer().data::<PointerData<()>>())
            .map(|data| data.seat().clone())
        else {
            return;
        };
        match action {
            FrameAction::Close => self.request_close(),
            FrameAction::Minimize => self.window.set_minimized(),
            FrameAction::Maximize => self.window.set_maximized(),
            FrameAction::UnMaximize => self.window.unset_maximized(),
            FrameAction::ShowMenu(x, y) => self.window.show_window_menu(&seat, serial, (x, y)),
            FrameAction::Move => self.window.move_(&seat, serial),
            FrameAction::Resize(edge) => {
                let edge = match edge {
                    ResizeEdge::Top => XdgResizeEdge::Top,
                    ResizeEdge::Bottom => XdgResizeEdge::Bottom,
                    ResizeEdge::Left => XdgResizeEdge::Left,
                    ResizeEdge::TopLeft => XdgResizeEdge::TopLeft,
                    ResizeEdge::BottomLeft => XdgResizeEdge::BottomLeft,
                    ResizeEdge::Right => XdgResizeEdge::Right,
                    ResizeEdge::TopRight => XdgResizeEdge::TopRight,
                    ResizeEdge::BottomRight => XdgResizeEdge::BottomRight,
                    _ => XdgResizeEdge::None,
                };
                self.window.resize(&seat, serial, edge);
            }
            _ => {}
        }
    }

    fn set_font_points(&mut self, points: f32) {
        self.font_points = points.clamp(4.0, 200.0);
        self.renderer
            .set_font_size(font::points_to_px(self.font_points, self.scale as f32));
        self.apply_size();
    }

    fn read_pty(&mut self, shared: &mut Shared) {
        if self.paused_output.is_some() {
            return;
        }
        let output = self.pty_reader.take(std::mem::take(&mut self.pty_output));
        let mut paused = false;
        if !output.bytes.is_empty() {
            let before = self.before_output();
            paused = self.feed(&output.bytes);
            self.after_output(shared, before);
        }
        self.pty_output = output.bytes;
        // After an image, the hang-up waits with the rest of the output.
        if output.closed && !paused {
            self.exit = true;
            self.pty_closed = true;
        }
    }

    /// Feeds output to the terminal, and returns whether it stopped at an
    /// image to decode. The image is decoded on another thread, and until
    /// [`TermWindow::decoded`] gets it, the rest of the output and the pty
    /// wait: what comes after an image may depend on where it put the
    /// cursor. Other windows go on meanwhile.
    fn feed(&mut self, bytes: &[u8]) -> bool {
        let was_detailed = self.detailed_mouse();
        let paused = self.feed_output(bytes);
        // A program that turns the mode on starts from a clean state: the
        // pointer is outside for it and no gesture is under way.
        if !was_detailed && self.detailed_mouse() {
            self.detail = DetailedMouse {
                serial: self.detail.serial,
                time: self.detail.time,
                ..DetailedMouse::default()
            };
        }
        paused
    }

    fn feed_output(&mut self, mut bytes: &[u8]) -> bool {
        loop {
            let Fed::Paused { consumed, decode } = self.term.feed_until_decode(bytes) else {
                return false;
            };
            match self.decode_elsewhere(decode) {
                Ok(job) => {
                    self.paused_output = Some((job, bytes[consumed..].to_vec()));
                    if let Some(token) = &self.pty_source
                        && let Err(e) = self.loop_handle.disable(token)
                    {
                        log::warn!("cannot pause reading the pty: {e}");
                    }
                    return true;
                }
                // Decoded here, then: slower, but nothing is lost.
                Err(decode) => {
                    self.term.finish_decode(decode.run());
                    bytes = &bytes[consumed..];
                }
            }
        }
    }

    /// Decodes an image on another thread, for [`TermWindow::decoded`], and
    /// returns the job's number, or gives the image back if it can't.
    fn decode_elsewhere(&mut self, decode: Decode) -> Result<u64, Decode> {
        let (sender, receiver) = channel::channel();
        let id = self.id;
        self.decode_jobs += 1;
        let job_number = self.decode_jobs;
        // If the thread dies without a result (a panic in a decoder), the
        // transmission fails instead of leaving the window waiting forever.
        let mut failed = Some(decode.failed());
        // The source goes away by itself once the thread drops the sender.
        let inserted = self
            .loop_handle
            .insert_source(receiver, move |event, _, app| {
                let decoded = match event {
                    channel::Event::Msg(decoded) => {
                        failed = None;
                        decoded
                    }
                    channel::Event::Closed => match failed.take() {
                        Some(failed) => {
                            log::warn!("the image decoder stopped without a result");
                            failed
                        }
                        None => return,
                    },
                };
                if let Some((shared, window)) = app.split(id) {
                    window.decoded(shared, job_number, decoded);
                }
            });
        if let Err(e) = inserted {
            log::warn!("cannot watch an image being decoded: {e}");
            return Err(decode);
        }
        // Sent once the thread runs, so that it comes back if it doesn't.
        let (job, jobs) = mpsc::channel::<Decode>();
        let spawned = std::thread::Builder::new()
            .name("image-decoder".into())
            .spawn(move || {
                if let Ok(decode) = jobs.recv() {
                    // The window may be gone by now, and that's fine.
                    let _ = sender.send(decode.run());
                }
            });
        if let Err(e) = spawned {
            log::warn!("cannot decode the image on another thread: {e}");
            return Err(decode);
        }
        job.send(decode).map_err(|mpsc::SendError(decode)| decode)?;
        Ok(job_number)
    }

    /// Image decoding job `job` is done: finishes its transmission and
    /// feeds the output that waited for it.
    fn decoded(&mut self, shared: &mut Shared, job: u64, decoded: Decoded) {
        // Not the job the window waits for: a stale event from an earlier
        // job, such as the channel closing after its result, or one that
        // was decoded here when the thread couldn't take it.
        let rest = match self.paused_output.take() {
            Some((waiting, rest)) if waiting == job => rest,
            other => {
                self.paused_output = other;
                return;
            }
        };
        let before = self.before_output();
        self.term.finish_decode(decoded);
        let paused = self.feed(&rest);
        self.after_output(shared, before);
        if paused {
            return;
        }
        if let Some(token) = &self.pty_source
            && let Err(e) = self.loop_handle.enable(token)
        {
            log::warn!("cannot resume reading the pty: {e}");
        }
        // What came meanwhile, which may have woken no one.
        self.read_pty(shared);
    }

    /// What output may move, from before it came.
    fn before_output(&mut self) -> BeforeOutput {
        let screen = self.term.screen();
        let mut marked = std::mem::take(&mut self.mark_rows);
        self.file_marks.live_rows(screen, &mut marked);
        BeforeOutput {
            scrolled: screen.grid().scrolled,
            alt: screen.is_alt_screen(),
            selected: self.selection.map(|s| {
                let mut rows = std::mem::take(&mut self.live_rows);
                s.live_rows(screen, &mut rows);
                rows
            }),
            marked,
        }
    }

    /// Handles what output changed and asked for: replies, the title,
    /// notifications, and what follows the text (the selection, marks,
    /// the vi cursor, search and hints).
    fn after_output(&mut self, shared: &mut Shared, before: BeforeOutput) {
        let BeforeOutput {
            scrolled: scrolled_before,
            alt: alt_before,
            selected,
            marked,
        } = before;
        let screen = self.term.screen_mut();
        let responses = screen.take_responses();
        let title = screen.take_title();
        let bell = screen.take_bell();
        let notifications = screen.take_notifications();
        let clipboard_write = screen
            .take_clipboard_write()
            .filter(|_| self.config.terminal.osc52);
        let finished_command = screen.take_finished_command();
        let dirty = screen.take_dirty();
        screen.take_region_moves(&mut self.region_moves);
        if !responses.is_empty() {
            let written = self.pty.write_response(&responses);
            self.finish_send(written);
        }
        if let Some(title) = title
            && !self.title_fixed
            && title != self.title
        {
            // Setting a title redraws the whole frame.
            if let Some(frame) = &mut self.frame {
                frame.set_title(title.clone());
                if !frame.is_hidden() {
                    self.request_redraw();
                }
            }
            self.window.set_title(title.clone());
            self.title = title;
        }
        if bell {
            self.ring_bell(shared);
        }
        for request in notifications {
            match request {
                NotifyRequest::Show(notification) => self.show_notification(shared, notification),
                NotifyRequest::Close(id) => shared.close_notification(self.id, &id),
                NotifyRequest::Alive(reply_id) => {
                    let ids = shared.alive_notifications(self.id).join(",");
                    let reply = format!("\x1b]99;i={reply_id}:p=alive;{ids}\x1b\\");
                    let written = self.pty.write_response(reply.as_bytes());
                    self.finish_send(written);
                }
            }
        }
        if let Some(done) = finished_command {
            self.command_finished(shared, done);
        }
        // A program may have turned blinking on.
        self.update_blink();
        if let Some(write) = clipboard_write {
            // Only a write from before the first focus waits for it; a
            // later one landing on the next focus would replace whatever
            // was copied elsewhere in the meantime.
            if self.ever_focused {
                self.write_clipboard(shared, write);
            } else {
                self.pending_clipboard_write
                    .get_or_insert_default()
                    .merge(write);
            }
        }
        if dirty {
            if self.hovered_link.is_some() {
                self.update_hovered_link(shared);
            }
            // New text may match what didn't match before.
            if let Some(search) = &mut self.search {
                search.failed = None;
            }
            let screen = self.term.screen();
            let delta = screen.grid().scrolled.wrapping_sub(scrolled_before) as isize;
            // Another buffer means other text; history and alternate
            // screens never share lines.
            let same_buffer = alt_before == screen.is_alt_screen();
            // What regions moved on another screen is not of this text.
            let moves = if same_buffer {
                &self.region_moves[..]
            } else {
                &[]
            };
            let steps = FollowSteps::new(moves, scrolled_before, screen.grid().scrolled);
            if let (Some(selection), Some(rows)) = (&mut self.selection, &selected) {
                let keep = same_buffer && selection.follow_output(screen, rows, steps.clone());
                if !keep {
                    self.selection = None;
                    self.selecting = false;
                }
            }
            if same_buffer {
                self.file_marks
                    .follow_output(screen, &marked, steps.clone());
            } else {
                self.file_marks.clear();
            }
            if let Some(vi) = &mut self.vi {
                if same_buffer {
                    vi.follow_output(steps.clone(), screen);
                } else {
                    // The anchor's text is on the other screen.
                    vi.end_visual();
                    vi.move_to(vi.cursor, screen);
                }
            }
            if let Some(search) = &mut self.search {
                search.follow_output(steps.clone(), screen);
            }
            // The selection shows the target hints picked, and goes with it.
            if let Some(hints) = &mut self.hints {
                if !(same_buffer && hints.follow_output(screen, steps.clone())) {
                    self.hints = None;
                    self.selection = None;
                } else if hints.chosen().is_none() {
                    self.selection = None;
                }
            }
            if let Some(mark) = &mut self.shift_mark {
                mark.line -= delta;
                if !same_buffer || screen.row_at(mark.line).is_none() {
                    self.shift_mark = None;
                }
            }
            // A sweep or drag waiting for lookups follows its text too.
            let mut text_gone = false;
            match &mut self.fs_wait {
                Some((_, FsWait::Marks { start, end })) => {
                    start.line -= delta;
                    end.line -= delta;
                    text_gone = !same_buffer
                        || screen.row_at(start.line).is_none()
                        || screen.row_at(end.line).is_none();
                }
                Some((_, FsWait::Drag { point, .. })) => {
                    point.line -= delta;
                    text_gone = !same_buffer || screen.row_at(point.line).is_none();
                }
                Some((_, FsWait::Hints | FsWait::HintAction { .. })) | None => {}
            }
            if text_gone {
                self.fs_wait = None;
            }
            // The start of a Ctrl+right sweep follows its text, as the
            // selection showing the sweep does.
            if let Some(sweep) = &mut self.mark_sweep {
                sweep.line -= delta;
                if !same_buffer || screen.row_at(sweep.line).is_none() {
                    self.mark_sweep = None;
                    self.selection = None;
                }
            }
            self.request_redraw();
        }
        // The buffers are kept for the next read, whatever this one did.
        if let Some(rows) = selected {
            self.live_rows = rows;
        }
        self.mark_rows = marked;
    }

    /// Sends input to the child, queueing what the pty cannot take yet.
    fn send(&mut self, bytes: &[u8]) {
        let written = self.pty.write(bytes);
        self.finish_send(written);
    }

    /// After queueing input: makes sure what the pty couldn't take yet gets
    /// written when it can.
    fn finish_send(&mut self, written: io::Result<()>) {
        if let Err(e) = written {
            log::warn!("cannot write to pty: {e}");
            self.pty.discard_pending();
            return;
        }
        if !self.pty.has_pending() || self.pty_writer.is_some() {
            return;
        }
        let Ok(fd) = self.pty.fd().try_clone_to_owned() else {
            return;
        };
        let source = Generic::new(File::from(fd), Interest::WRITE, Mode::Level);
        let id = self.id;
        let inserted = self.loop_handle.insert_source(source, move |_, _, app| {
            let Some(window) = app.window_mut(id) else {
                return Ok(PostAction::Remove);
            };
            if let Err(e) = window.pty.flush() {
                // It won't get better, and a level-triggered source would
                // call back at once, forever.
                log::warn!("cannot write to pty: {e}");
                window.pty.discard_pending();
            }
            if window.pty.has_pending() {
                Ok(PostAction::Continue)
            } else {
                window.pty_writer = None;
                Ok(PostAction::Remove)
            }
        });
        match inserted {
            Ok(token) => self.pty_writer = Some(token),
            // The input stays queued until the next `send` flushes it.
            Err(e) => log::warn!("cannot wait for the pty to take input: {e}"),
        }
    }

    fn request_redraw(&mut self) {
        self.dirty = true;
        if self.configured && !self.frame_pending && !self.holding_for_sync() {
            self.draw();
        }
    }

    /// Whether drawing waits for the program to finish a synchronized
    /// update. A timer redraws anyway after `SYNC_TIMEOUT`.
    fn holding_for_sync(&mut self) -> bool {
        let screen = self.term.screen();
        if !screen.modes.synchronized {
            self.sync_hold = None;
            return false;
        }
        // By number: an update can end and another begin within one read.
        let update = screen.synchronized_updates();
        match self.sync_hold {
            Some((held, expired)) if held == update => return !expired,
            _ => self.sync_hold = Some((update, false)),
        }
        let timer = Timer::from_duration(SYNC_TIMEOUT);
        let id = self.id;
        let inserted = self.loop_handle.insert_source(timer, move |_, _, app| {
            if let Some(window) = app.window_mut(id)
                && let Some((held, expired)) = &mut window.sync_hold
                && *held == update
            {
                *expired = true;
                if window.dirty {
                    window.request_redraw();
                }
            }
            TimeoutAction::Drop
        });
        if let Err(e) = inserted {
            // Without a timer, nothing would ever end the hold.
            log::warn!("cannot start the synchronized-output timer: {e}");
            return false;
        }
        true
    }

    fn draw(&mut self) {
        self.dirty = false;
        let surface = self.window.wl_surface().clone();
        // After a failed draw, the callback asked for then is still due
        // with the next commit; a second one would fire alongside it.
        if !std::mem::take(&mut self.frame_callback_uncommitted) {
            surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        }
        self.frame_pending = true;

        let pad = self.padding();
        let search_bar = self.search.as_ref().map(Search::bar);
        // Looking for matches costs a pass over the rows in view, which
        // redraws for a blinking cursor or a new frame need not repeat.
        let matches = match &self.search {
            Some(s) => {
                let screen = self.term.screen();
                // A screen with changes still waiting has no stable count,
                // so its matches are never reused (`None` equals nothing).
                let changes = (!screen.is_dirty()).then(|| screen.change_count());
                let fresh = changes.is_some()
                    && self.search_view.as_ref().is_some_and(|(k, _)| {
                        k.query == s.query
                            && k.found == s.found
                            && k.display_offset == screen.display_offset()
                            && k.size == (screen.cols(), screen.rows())
                            && k.changes == changes
                    });
                if !fresh {
                    let matches = Matches::in_view(screen, &s.query, s.found);
                    let key = SearchViewKey {
                        query: s.query.clone(),
                        found: s.found,
                        display_offset: screen.display_offset(),
                        size: (screen.cols(), screen.rows()),
                        changes,
                    };
                    self.search_view = Some((key, matches));
                }
                self.search_view.as_ref().map(|(_, m)| m)
            }
            None => {
                self.search_view = None;
                None
            }
        };
        let frame = Frame {
            screen: self.term.screen(),
            selection: self.selection.as_ref(),
            preedit: self.ime.preedit.as_ref(),
            focused: self.focused,
            origin: (pad, pad),
            scroll_px: self.scroll_px(),
            link: self.hovered_link.as_ref().map(|l| (l.start, l.end)),
            mark: self.shift_mark,
            file_marks: Some(&self.file_marks),
            matches,
            vi_cursor: self.vi.as_ref().map(|vi| vi.cursor),
            label: self
                .notice
                .as_ref()
                .map(|(text, _)| text.as_str())
                .or_else(|| {
                    self.vi.as_ref().map(|vi| match vi.visual() {
                        None => "VI",
                        Some(vi::Visual::Char) => "VISUAL",
                        Some(vi::Visual::Line) => "V-LINE",
                        Some(vi::Visual::Block) => "V-BLOCK",
                    })
                }),
            search: search_bar.as_deref(),
            hints: self.hints.as_ref(),
            dialog: self.close_dialog.as_deref(),
            cursor_blinked_off: self.cursor_blinked_off(),
            text_blinked_off: self.text_blinked_off(),
        };
        // The frame's subsurfaces are synced: what it commits shows with
        // the window's next commit, which the renderer makes.
        if let Some(decorations) = &mut self.frame
            && decorations.is_dirty()
            && !decorations.is_hidden()
        {
            decorations.draw();
        }
        let had_blinking_text = self.renderer.blinking_text();
        match self.renderer.draw(&frame) {
            Ok(()) => {
                self.draw_failures = 0;
                // Blinking text that just came into view starts shown,
                // rather than hidden for up to a phase.
                if !had_blinking_text && self.renderer.blinking_text() && self.text_blinked_off() {
                    self.text_blink_epoch = Instant::now();
                    self.request_redraw();
                }
            }
            Err(e) => self.draw_failed(&e),
        }
        self.update_blink();
        self.update_text_input(/* force= */ false);
    }

    /// A frame couldn't be drawn. That may pass (a failed allocation under
    /// memory pressure), and closing the window kills whatever runs in it,
    /// so it takes many failures in a row to give up.
    fn draw_failed(&mut self, error: &str) {
        log::error!("{error}");
        // Nothing was committed, so no frame callback will come until the
        // next draw commits the one asked for.
        self.frame_pending = false;
        self.frame_callback_uncommitted = true;
        self.draw_failures += 1;
        if self.draw_failures >= MAX_DRAW_FAILURES {
            log::error!("giving up after {MAX_DRAW_FAILURES} failed frames");
            self.exit = true;
            return;
        }
        let timer = Timer::from_duration(DRAW_RETRY);
        let id = self.id;
        let inserted = self.loop_handle.insert_source(timer, move |_, _, app| {
            if let Some(window) = app.window_mut(id) {
                window.request_redraw();
            }
            TimeoutAction::Drop
        });
        if let Err(e) = inserted {
            log::error!("cannot schedule a redraw: {e}");
            self.exit = true;
        }
    }

    fn key_modes(&self) -> KeyModes {
        let screen = self.term.screen();
        KeyModes {
            app_cursor: screen.modes.app_cursor,
            app_keypad: screen.modes.app_keypad,
            keyboard: screen.keyboard_flags(),
            modify_other_keys: screen.modes.modify_other_keys,
        }
    }

    fn handle_key(&mut self, shared: &mut Shared, event: KeyEvent, action: KeyAction) {
        self.restart_blink();
        if self.close_dialog.is_some() {
            // Repeats are of a key held since before the dialog came up, or
            // of one it ignored.
            if action == KeyAction::Press {
                self.close_dialog_key(shared, &event);
            }
            return;
        }
        if action == KeyAction::Press {
            self.dialog_key = None;
        } else if self.dialog_key == Some(event.raw_code) {
            return;
        }
        if self.hints.is_some() {
            return self.hints_key(shared, &event);
        }
        if self.search.is_some() {
            return self.search_key(shared, &event);
        }
        if self.shift_mark.is_some() && event.keysym == Keysym::Escape {
            self.shift_mark = None;
            return self.request_redraw();
        }
        // Vi mode takes Escape for itself.
        if !self.file_marks.is_empty() && self.vi.is_none() && event.keysym == Keysym::Escape {
            self.file_marks.clear();
            return self.request_redraw();
        }
        let base = shared.base_keysym(event.raw_code);
        let latin = shared.latin_keysym(event.raw_code);
        if let Some(bound) =
            self.config
                .keybinds
                .lookup_key(event.keysym, base, latin, shared.modifiers)
        {
            if action == KeyAction::Repeat && !bound.repeats() {
                return;
            }
            if self.run_action(shared, bound) {
                return;
            }
        }
        // In vi mode, keys move the vi cursor and never reach the program.
        if self.vi.is_some() {
            return self.vi_key(shared, &event, base);
        }
        let key = shared.key_for(&event, base, latin, action);
        if let Some(bytes) = input::encode(&key, shared.modifiers, self.key_modes()) {
            shared.sent_keys.insert(event.raw_code);
            // Holding Ctrl to click a link isn't typing.
            if !event.keysym.is_modifier_key() {
                self.hide_pointer(shared);
            }
            self.scroll_to_bottom();
            self.send(&bytes);
        }
    }

    /// Closes the window, as the user asked, or asks first if a program
    /// would be ended by that. Asking again while the dialog is up doesn't
    /// close it: the key that closes windows may repeat.
    fn request_close(&mut self) {
        let foreground = self
            .config
            .window
            .confirm_close
            .then(|| self.pty.foreground())
            .flatten();
        match foreground {
            Some(program) if ends_program(&program, self.runs_command) => {
                let name = program.name.as_deref().unwrap_or("A program");
                self.close_dialog = Some(vec![
                    "Close this window?".into(),
                    format!("{name} is still running."),
                    String::new(),
                    "Enter: close  Escape: cancel".into(),
                ]);
                self.request_redraw();
            }
            _ => self.exit = true,
        }
    }

    /// A key while the dialog asks whether to close the window: Enter
    /// closes it, Escape or Ctrl+C doesn't. No key reaches the program.
    fn close_dialog_key(&mut self, shared: &Shared, event: &KeyEvent) {
        // Ctrl+C by the Latin letter, whatever the layout.
        let latin = shared
            .latin_keysym(event.raw_code)
            .or_else(|| shared.base_keysym(event.raw_code));
        let ctrl_c = shared.modifiers.ctrl && latin == Some(Keysym::c);
        match event.keysym {
            Keysym::Return | Keysym::KP_Enter => self.exit = true,
            keysym if keysym == Keysym::Escape || ctrl_c => {
                self.close_dialog = None;
                self.dialog_key = Some(event.raw_code);
                self.request_redraw();
            }
            _ => {}
        }
    }

    /// Hides the pointer while it is over the window, if the config asks
    /// for that; any pointer event shows it again.
    fn hide_pointer(&mut self, shared: &Shared) {
        if !self.config.window.hide_pointer_while_typing
            || !self.pointer_inside
            || self.pointer_hidden
        {
            return;
        }
        let Some(pointer) = &shared.pointer else {
            return;
        };
        match pointer.hide_cursor() {
            Ok(()) => self.pointer_hidden = true,
            Err(e) => log::debug!("cannot hide the pointer: {e}"),
        }
    }

    /// Whether the cursor blinks now: only in a focused window.
    fn cursor_blinks(&self) -> bool {
        self.focused && self.term.screen().cursor_style().blink
    }

    /// Whether text may blink now: only in a focused window, with
    /// `terminal.text_blink`.
    fn text_may_blink(&self) -> bool {
        self.focused && self.config.terminal.text_blink
    }

    /// Whether anything blinks now, which the blink timer redraws.
    fn blinking(&self) -> bool {
        self.cursor_blinks() || self.text_may_blink() && self.renderer.blinking_text()
    }

    /// Whether a blinking cursor is in its off phase.
    fn cursor_blinked_off(&self) -> bool {
        self.cursor_blinks() && blinked_off(self.blink_epoch)
    }

    /// Whether blinking text is in its off phase.
    fn text_blinked_off(&self) -> bool {
        self.text_may_blink() && blinked_off(self.text_blink_epoch)
    }

    /// Time until the cursor or the text next blinks on or off.
    fn until_blink(&self) -> Duration {
        let cursor = self.cursor_blinks().then(|| until_phase(self.blink_epoch));
        let text = (self.text_may_blink() && self.renderer.blinking_text())
            .then(|| until_phase(self.text_blink_epoch));
        cursor.into_iter().chain(text).min().unwrap_or(BLINK)
    }

    /// Shows a blinking cursor at once, as typing does, and starts over
    /// its on phase.
    fn restart_blink(&mut self) {
        let was_off = self.cursor_blinked_off();
        // Before drawing, which may happen at once and reads the phase.
        self.blink_epoch = Instant::now();
        if was_off {
            self.request_redraw();
        }
    }

    /// Starts the blink timer when the cursor or text blinks; the timer
    /// stops itself once nothing does.
    fn update_blink(&mut self) {
        if self.blink_timer || !self.blinking() {
            return;
        }
        let id = self.id;
        let timer = Timer::from_duration(self.until_blink());
        let inserted = self.loop_handle.insert_source(timer, move |_, _, app| {
            let Some(window) = app.window_mut(id) else {
                return TimeoutAction::Drop;
            };
            // Draw the phase change, or what blinked back on when it stops.
            window.request_redraw();
            if window.blinking() {
                TimeoutAction::ToDuration(window.until_blink())
            } else {
                window.blink_timer = false;
                TimeoutAction::Drop
            }
        });
        match inserted {
            Ok(_) => self.blink_timer = true,
            Err(e) => log::warn!("cannot start the blink timer: {e}"),
        }
    }

    /// Shows a notice about the clipboard, if `window.copy_notice` allows
    /// those.
    fn show_copy_notice(&mut self, text: String) {
        if self.config.window.copy_notice {
            self.show_notice(text);
        }
    }

    /// Shows `text` in the top right corner for [`NOTICE`], replacing the
    /// notice already up.
    fn show_notice(&mut self, text: String) {
        self.notice = Some((text, Instant::now() + NOTICE));
        self.request_redraw();
        if self.notice_timer {
            return;
        }
        let id = self.id;
        let inserted =
            self.loop_handle
                .insert_source(Timer::from_duration(NOTICE), move |_, _, app| {
                    let Some(window) = app.window_mut(id) else {
                        return TimeoutAction::Drop;
                    };
                    // A later notice moved the time on.
                    if let Some((_, until)) = &window.notice
                        && let Some(left) = until.checked_duration_since(Instant::now())
                        && !left.is_zero()
                    {
                        return TimeoutAction::ToDuration(left);
                    }
                    window.notice = None;
                    window.notice_timer = false;
                    window.request_redraw();
                    TimeoutAction::Drop
                });
        match inserted {
            Ok(_) => self.notice_timer = true,
            Err(e) => {
                log::warn!("cannot start the notice timer: {e}");
                self.notice = None;
            }
        }
    }

    /// The pointer's shape over the text: a hand over a link.
    fn text_cursor(&self) -> CursorIcon {
        if self.hovered_link.is_some() {
            CursorIcon::Pointer
        } else {
            CursorIcon::Text
        }
    }

    /// Reports a key release to the program, if it got the press and asked
    /// for releases.
    fn release(&mut self, shared: &mut Shared, event: KeyEvent) {
        if !shared.sent_keys.remove(&event.raw_code) {
            return;
        }
        let base = shared.base_keysym(event.raw_code);
        let latin = shared.latin_keysym(event.raw_code);
        let key = shared.key_for(&event, base, latin, KeyAction::Release);
        if let Some(bytes) = input::encode(&key, shared.modifiers, self.key_modes()) {
            self.send(&bytes);
        }
    }

    /// Labels the links and other useful text on the screen, for
    /// [`TermWindow::hints_key`] to pick one; a notice says when there is
    /// none. The names on the screen are checked on the file system off
    /// the event loop first, so the labels come up once that is done.
    fn start_hints(&mut self, shared: &mut Shared, lookup: Lookup) {
        // The labels are drawn on whole rows.
        self.term.screen_mut().scroll_display(0);
        let cwd = OnceCell::new();
        let wanted = RefCell::default();
        let check = |text: &str| self.resolve_path(text, &cwd, &wanted);
        let targets = hints::find(
            self.term.screen(),
            &shared.links,
            &shared.hint_patterns,
            |text| {
                check(text)
                    .filter(|&(_, kind)| kind == FileKind::File)
                    .map(|(path, _)| path.to_string_lossy().into_owned())
            },
            |name| check(name).is_some(),
        );
        let wanted = wanted.into_inner();
        if lookup == Lookup::Gather && !wanted.is_empty() {
            return self.look_up(shared, wanted, FsWait::Hints);
        }
        self.fs_lookups.clear();
        self.hints = Hints::new(targets, &self.config.hints.alphabet);
        self.selection = None;
        if self.hints.is_none() {
            log::info!("nothing on the screen to hint");
            self.show_notice("Nothing to hint".into());
        }
        self.request_redraw();
    }

    /// Leaves hints, and the target they highlighted.
    fn end_hints(&mut self) {
        self.hints = None;
        self.selection = None;
        self.request_redraw();
    }

    /// A key while hints are shown: letters type a label, which highlights
    /// its target; Ctrl+C copies it, Ctrl+O opens it, Ctrl+I inserts it,
    /// and Enter opens it, or copies what can't be opened. Escape (or the
    /// `hints` binding again) leaves. No key reaches the program.
    fn hints_key(&mut self, shared: &mut Shared, event: &KeyEvent) {
        let mods = shared.modifiers;
        let base = shared.base_keysym(event.raw_code);
        let latin = shared.latin_keysym(event.raw_code);
        if event.keysym == Keysym::Escape
            || self
                .config
                .keybinds
                .lookup_key(event.keysym, base, latin, mods)
                == Some(Action::Hints)
        {
            return self.end_hints();
        }
        // By the key's letter in a Latin layout, whatever the active one.
        let letter = latin
            .or(base)
            .and_then(|k| k.key_char())
            .map(|c| c.to_ascii_lowercase());
        match event.keysym {
            Keysym::Return | Keysym::KP_Enter => {
                self.hint_action(shared, HintAction::Default, Lookup::Gather)
            }
            Keysym::BackSpace => {
                if let Some(hints) = &mut self.hints {
                    hints.backspace();
                }
                self.show_hint_pick(shared);
            }
            _ if mods.ctrl && !mods.alt && !mods.logo => match letter {
                Some('c') => self.hint_action(shared, HintAction::Copy, Lookup::Gather),
                Some('o') => self.hint_action(shared, HintAction::Open, Lookup::Gather),
                Some('i') => self.hint_action(shared, HintAction::Insert, Lookup::Gather),
                _ => {}
            },
            _ if !mods.ctrl && !mods.alt && !mods.logo => {
                let Some(c) = letter else {
                    return;
                };
                if let Some(hints) = &mut self.hints {
                    hints.type_char(c);
                }
                self.show_hint_pick(shared);
            }
            _ => {}
        }
        self.request_redraw();
    }

    /// Highlights the target picked by a hint, as the selection (and the
    /// primary selection), or nothing when none is picked.
    fn show_hint_pick(&mut self, shared: &mut Shared) {
        let selection = self
            .hints
            .as_ref()
            .and_then(Hints::chosen)
            .map(|t| Selection::span(t.start, t.end, Unit::Fixed));
        if selection != self.selection {
            self.selection = selection;
            if selection.is_some() {
                self.set_primary(shared);
            }
        }
    }

    /// Does `action` with the highlighted target, if there is one, and
    /// leaves hints. Besides links, an existing file or directory that the
    /// target names opens with `url.launcher`; opening anything else says
    /// it can't instead.
    fn hint_action(&mut self, shared: &mut Shared, action: HintAction, lookup: Lookup) {
        let Some(target) = self.hints.as_ref().and_then(Hints::chosen).cloned() else {
            return;
        };
        // Checked now, not when the labels came up: the file may be gone.
        // Like the labels, off the event loop.
        let cwd = OnceCell::new();
        let wanted = RefCell::default();
        let resolve = |text: &str| self.resolve_path(text, &cwd, &wanted);
        let opens = matches!(action, HintAction::Open | HintAction::Default);
        let (at_line, file) = if opens && target.link.is_none() {
            let at_line = hints::split_line(&target.text)
                .and_then(|(name, position)| Some((resolve(name)?, position)))
                .filter(|((_, kind), _)| *kind != FileKind::Dir);
            (at_line, resolve(&target.text))
        } else {
            (None, None)
        };
        let wanted = wanted.into_inner();
        if lookup == Lookup::Gather && !wanted.is_empty() {
            let text = target.text.clone();
            return self.look_up(shared, wanted, FsWait::HintAction { action, text });
        }
        self.fs_lookups.clear();
        // A file with a line number opens in the editor, at the line.
        if let Some(((path, _), position)) = at_line {
            self.end_hints();
            return self.open_file_in_editor(shared, &path, position);
        }
        let link = match action {
            HintAction::Open | HintAction::Default => target.link.clone().or_else(|| {
                file.map(|(path, _)| Link {
                    start: target.start,
                    end: target.end,
                    target: path.to_string_lossy().into_owned(),
                    kind: None,
                })
            }),
            HintAction::Copy | HintAction::Insert => None,
        }
        // What `open_link` would refuse is copied or reported instead.
        .filter(|link| crate::links::is_openable(&link.target));
        match (action, &link) {
            (HintAction::Open | HintAction::Default, Some(link)) => {
                self.end_hints();
                self.open_link(shared, link);
            }
            (HintAction::Open, None) => {
                self.show_notice("Can't open this".into());
            }
            (HintAction::Copy | HintAction::Default, _) => {
                self.end_hints();
                self.copy_text(shared, target.text);
            }
            (HintAction::Insert, _) => {
                self.end_hints();
                self.paste_text(&target.text);
            }
        }
    }

    /// Handles a key while searching: it edits the query or moves between
    /// matches instead of going to the program.
    fn search_key(&mut self, shared: &mut Shared, event: &KeyEvent) {
        let ctrl = shared.modifiers.ctrl;
        // Ctrl+R and Ctrl+S by the Latin letter, whatever the layout.
        let key = match shared.latin_keysym(event.raw_code) {
            Some(latin) if ctrl => latin,
            _ => event.keysym,
        };
        match key {
            Keysym::Escape => {
                self.search = None;
                self.selection = None;
                self.vi_refresh();
            }
            Keysym::Return | Keysym::KP_Enter => {
                let Some(search) = self.search.take() else {
                    return;
                };
                if !search.query.is_empty() {
                    self.last_search = Some((search.query, search.direction));
                }
                // In vi mode, the cursor goes to the match.
                match (&mut self.vi, search.found) {
                    (Some(vi), Some((start, _))) => vi.move_to(start, self.term.screen()),
                    (Some(_), None) => {}
                    (None, _) => self.set_primary(shared),
                }
                self.vi_refresh();
            }
            Keysym::BackSpace => {
                let Some(search) = &mut self.search else {
                    return;
                };
                search.query.pop();
                let direction = search.direction;
                self.search_step(direction, /* inclusive= */ true);
            }
            Keysym::Up => self.search_step(Direction::Older, /* inclusive= */ false),
            Keysym::Down => self.search_step(Direction::Newer, /* inclusive= */ false),
            Keysym::r if ctrl => self.search_step(Direction::Older, /* inclusive= */ false),
            Keysym::s if ctrl => self.search_step(Direction::Newer, /* inclusive= */ false),
            _ if !ctrl && !shared.modifiers.alt => {
                if let Some(text) = &event.utf8 {
                    self.search_type(text);
                }
            }
            _ => {}
        }
        self.request_redraw();
    }

    /// Adds typed (or input-method) text to the search query.
    fn search_type(&mut self, text: &str) {
        let Some(search) = &mut self.search else {
            return;
        };
        search
            .query
            .extend(text.chars().filter(|c| !c.is_control()));
        let direction = search.direction;
        self.search_step(direction, /* inclusive= */ true);
    }

    /// Opens the search bar, searching in `direction` from the vi cursor,
    /// or from the bottom.
    fn start_search(&mut self, direction: Direction) {
        let screen = self.term.screen();
        let origin = self.vi.as_ref().map_or(
            Point {
                line: screen.rows() as isize - 1,
                col: usize::MAX,
            },
            |vi| vi.cursor,
        );
        self.search = Some(Search {
            query: String::new(),
            found: None,
            failed: None,
            direction,
            origin,
        });
        self.request_redraw();
    }

    /// Extends the selection to the cell at `position`, as the pointer
    /// drags it.
    fn extend_selection_to(&mut self, position: (f64, f64)) {
        let point = self.point_at(position);
        if let Some(selection) = &mut self.selection {
            let before = *selection;
            selection.extend(
                self.term.screen(),
                point,
                &self.config.terminal.word_delimiters,
            );
            if *selection != before {
                self.request_redraw();
            }
        }
    }

    /// Steps the search (see [`Search::step`]), selecting the match and
    /// scrolling it into view.
    fn search_step(&mut self, direction: Direction, inclusive: bool) {
        let Some(search) = &mut self.search else {
            return;
        };
        match search.step(self.term.screen(), direction, inclusive) {
            Some(Some(found)) => {
                self.selection = Some(Selection::span(found.0, found.1, Unit::Word));
                self.term.screen_mut().show_line(found.0.line);
            }
            Some(None) => self.selection = None,
            None => {}
        }
    }

    /// Handles a key in vi mode.
    fn vi_key(&mut self, shared: &mut Shared, event: &KeyEvent, base: Option<Keysym>) {
        if shared.modifiers.alt || shared.modifiers.logo {
            return;
        }
        let key = match event.keysym {
            Keysym::Escape => vi::Key::Escape,
            Keysym::Left => vi::Key::Left,
            Keysym::Right => vi::Key::Right,
            Keysym::Up => vi::Key::Up,
            Keysym::Down => vi::Key::Down,
            Keysym::Home => vi::Key::Home,
            Keysym::End => vi::Key::End,
            Keysym::Page_Up => vi::Key::PageUp,
            Keysym::Page_Down => vi::Key::PageDown,
            _ if shared.modifiers.ctrl => match base.and_then(|k| k.key_char()) {
                Some(c) if c.is_ascii_alphabetic() || c == '[' => {
                    vi::Key::Ctrl(c.to_ascii_lowercase())
                }
                _ => return,
            },
            _ => {
                let mut chars = event.utf8.as_deref().unwrap_or("").chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => vi::Key::Char(c),
                    _ => return,
                }
            }
        };
        let Some(vi) = &mut self.vi else {
            return;
        };
        match vi.key(self.term.screen(), key) {
            vi::Outcome::Done => {}
            vi::Outcome::Ignored => return,
            vi::Outcome::Exit => {
                self.vi = None;
                self.selection = None;
                return self.request_redraw();
            }
            vi::Outcome::Yank(text) => self.copy_text(shared, text),
            vi::Outcome::Search(direction) => return self.start_search(direction),
            vi::Outcome::Next { reverse } => self.search_next(reverse),
        }
        self.vi_refresh();
    }

    /// `n` and `N`: moves the vi cursor to the next match of the last
    /// search, in its direction or reversed.
    fn search_next(&mut self, reverse: bool) {
        let (Some((query, direction)), Some(vi)) = (&self.last_search, &mut self.vi) else {
            return;
        };
        let direction = if reverse {
            direction.reversed()
        } else {
            *direction
        };
        let screen = self.term.screen();
        if let Some((start, _)) = search::find_wrapping(
            screen, query, vi.cursor, direction, /* inclusive= */ false,
        ) {
            vi.move_to(start, screen);
        }
    }

    /// After the vi cursor or the screen changed: selects what visual mode
    /// covers and keeps the cursor in view.
    fn vi_refresh(&mut self) {
        let Some(vi) = &mut self.vi else {
            return;
        };
        let screen = self.term.screen();
        vi.move_to(vi.cursor, screen);
        self.selection = vi.selection(screen);
        let line = vi.cursor.line;
        self.term.screen_mut().show_line(line);
        self.request_redraw();
    }

    fn scroll_to_bottom(&mut self) {
        self.glide = None;
        if self.term.screen().is_scrolled() {
            self.term.screen_mut().reset_display();
            self.request_redraw();
        }
    }

    /// Runs a bound action. Returns false when the action declined the key,
    /// which then goes to the program as usual.
    fn run_action(&mut self, shared: &mut Shared, action: Action) -> bool {
        let page = self.term.screen().rows() as isize;
        match action {
            Action::Copy => self.copy(shared),
            Action::CopyOrInterrupt => {
                if !self.selection.is_some_and(|s| !s.is_empty()) {
                    return false;
                }
                self.copy(shared);
                // Cleared, so pressing the key again interrupts.
                self.selection = None;
                self.request_redraw();
            }
            Action::Paste => self.paste(shared),
            Action::ScrollLineUp => self.term.screen_mut().scroll_display(1),
            Action::ScrollLineDown => self.term.screen_mut().scroll_display(-1),
            Action::ScrollPageUp => self.term.screen_mut().scroll_display(page),
            Action::ScrollPageDown => self.term.screen_mut().scroll_display(-page),
            Action::ScrollToTop => self.term.screen_mut().scroll_display(isize::MAX),
            Action::ScrollToBottom => self.term.screen_mut().reset_display(),
            Action::ScrollToPrevPrompt => self.term.screen_mut().scroll_to_prompt(Direction::Older),
            Action::ScrollToNextPrompt => self.term.screen_mut().scroll_to_prompt(Direction::Newer),
            Action::FontLarger => {
                self.set_font_points(self.font_points + self.config.font.size_step)
            }
            Action::FontSmaller => {
                self.set_font_points(self.font_points - self.config.font.size_step)
            }
            Action::FontReset => self.set_font_points(self.config.font.size),
            Action::Search => self.start_search(Direction::Older),
            Action::ViMode => {
                if self.vi.take().is_some() {
                    self.selection = None;
                    self.request_redraw();
                } else {
                    let (row, col) = self.term.screen().cursor();
                    self.vi = Some(ViMode::new(Point {
                        line: row as isize,
                        col,
                    }));
                    self.selection = None;
                    self.vi_refresh();
                }
            }
            Action::NewWindow => self.new_window(shared),
            Action::ReloadConfig => shared.requests.push(Request::ReloadConfig),
            Action::CopyLastOutput => {
                if let Some(text) = self.last_output_text() {
                    self.copy_text(shared, text);
                }
            }
            Action::OpenLastOutput => {
                if let Some(text) = self.last_output_text() {
                    self.open_in_editor(shared, text);
                }
            }
            Action::Hints => self.start_hints(shared, Lookup::Gather),
        }
        if self.term.screen_mut().take_dirty() {
            self.request_redraw();
        }
        true
    }

    /// How many pixels the grid is drawn down from its place; see
    /// [`Screen::scroll_px`].
    fn scroll_px(&self) -> u32 {
        let most = self.renderer.cell().height.saturating_sub(1);
        self.term.screen().scroll_px().min(most)
    }

    /// The visible cell under a surface-local position, as (column, row):
    /// the one drawn there, which in a smooth scroll region is moved by its
    /// offset.
    fn cell_at(&self, (x, y): (f64, f64)) -> (usize, usize) {
        let scale = self.scale;
        let pad = f64::from(self.padding());
        let cell = self.renderer.cell();
        let screen = self.term.screen();
        let col = ((x * scale - pad) / f64::from(cell.width)).floor().max(0.0) as usize;
        let shift = f64::from(self.scroll_px());
        let row = ((y * scale - pad - shift) / f64::from(cell.height))
            .floor()
            .max(0.0) as usize;
        let at = (col.min(screen.cols() - 1), row.min(screen.rows() - 1));
        if screen.scroll_regions().is_empty() {
            return at;
        }
        let pixel = (x * scale - pad, y * scale - pad - shift);
        let size = (f64::from(cell.width), f64::from(cell.height));
        let offset = screen.display_offset();
        let (col, row) =
            scroll_region::drawn_cell(screen.scroll_regions(), at, pixel, size, offset);
        // A region scrolled down may reach below the grid.
        (col, row.min(screen.rows() - 1))
    }

    /// A surface-local position in buffer pixels from the first cell,
    /// negative above or left of it, and counting the pixel scroll.
    fn text_offset(&self, (x, y): (f64, f64)) -> (f64, f64) {
        let pad = f64::from(self.padding());
        (
            x * self.scale - pad,
            y * self.scale - pad - f64::from(self.scroll_px()),
        )
    }

    /// The pixel of the text area under a surface-local position, as (x,
    /// y) in buffer pixels, the unit of the cell size reports (`CSI 16 t`).
    fn pixel_at(&self, pos: (f64, f64)) -> (usize, usize) {
        let (x, y) = self.text_offset(pos);
        let cell = self.renderer.cell();
        let screen = self.term.screen();
        let width = (screen.cols() * cell.width as usize).max(1);
        let height = (screen.rows() * cell.height as usize).max(1);
        let px = x.floor().max(0.0) as usize;
        let py = y.floor().max(0.0) as usize;
        (px.min(width - 1), py.min(height - 1))
    }

    /// The first cell of the character at `p`: the second half of a wide
    /// character counts as the first.
    fn cell_start(&self, p: Point) -> Point {
        let spacer = self
            .term
            .screen()
            .row_at(p.line)
            .and_then(|r| r.cells().get(p.col))
            .is_some_and(|c| c.flags.contains(Flags::WIDE_SPACER));
        Point {
            col: if spacer {
                p.col.saturating_sub(1)
            } else {
                p.col
            },
            ..p
        }
    }

    /// The grid cell under a surface-local position, in selection coordinates.
    fn point_at(&self, pos: (f64, f64)) -> Point {
        let (col, row) = self.cell_at(pos);
        let screen = self.term.screen();
        let top = -(screen.display_offset() as isize);
        // The strip of the partly shown line above the view, in a pixel
        // scroll, belongs to that line (if there is one), not to row 0.
        let above = self.text_offset(pos).1 < 0.0
            && pos.1 * self.scale >= f64::from(self.padding())
            && screen.row_at(top - 1).is_some();
        Point {
            line: if above { top - 1 } else { top + row as isize },
            col,
        }
    }

    /// Tells the shell about a click at `point` of its prompt, if it asked
    /// for clicks there (OSC 133;A;click_events), so it can move its cursor
    /// to the click.
    fn click_prompt(&mut self, shared: &Shared, point: Point) {
        let modifiers = shared.modifiers;
        // A program that turned on mouse reporting since the press gets
        // no click it didn't ask for. Clicks while searching, in vi mode
        // or over hints are for those.
        if modifiers.ctrl
            || modifiers.alt
            || modifiers.shift
            || modifiers.logo
            || self.term.screen().modes.mouse != MouseMode::Off
            || self.search.is_some()
            || self.vi.is_some()
            || self.hints.is_some()
        {
            return;
        }
        let Ok(row) = usize::try_from(point.line) else {
            return;
        };
        if let Some(click) = self.term.screen().prompt_click(row, point.col) {
            self.send(&click);
        }
    }

    /// A selection of the whole command output under `point`, for a
    /// Ctrl+double click.
    fn output_selection(&self, point: Point) -> Option<Selection> {
        let lines = self.term.screen().command_output(point.line)?;
        self.lines_selection(lines)
    }

    /// The text of the last command's output that finished, if the shell
    /// marked it and it printed something; otherwise a notice says so.
    fn last_output_text(&mut self) -> Option<String> {
        let screen = self.term.screen();
        let text = screen
            .last_command_output()
            .and_then(|lines| self.lines_selection(lines))
            .map(|selection| selection.text(screen));
        if text.is_none() {
            log::info!("no output of a finished command to take");
            self.show_notice("No command output".into());
        }
        text
    }

    /// Does what `terminal.output_click` says with the command output a
    /// Ctrl+double click selected.
    fn output_clicked(&mut self, shared: &mut Shared, output: Selection) {
        match self.config.terminal.output_click {
            OutputClick::Select => {}
            OutputClick::Copy => self.copy_text(shared, output.text(self.term.screen())),
            OutputClick::Open => self.open_in_editor(shared, output.text(self.term.screen())),
        }
    }

    /// Opens `text` in `terminal.editor`, in a new window in the current
    /// directory.
    fn open_in_editor(&self, shared: &mut Shared, mut text: String) {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        let file = match TempFile::create(&text) {
            Ok(file) => file,
            Err(e) => return log::warn!("cannot write the text for the editor: {e}"),
        };
        let mut command = editor::command(&self.config.terminal.editor);
        command.push(file.path().into());
        log::info!("opening {} in {:?}", file.path().display(), command[0]);
        shared.requests.push(Request::NewWindow(Spawn {
            command: Some(command),
            cwd: self.pty.foreground_cwd(),
            temp_file: Some(file),
            ..Spawn::default()
        }));
    }

    /// Opens the file at `path` in `terminal.editor` at `position`, in a
    /// new window in the current directory.
    fn open_file_in_editor(&self, shared: &mut Shared, path: &Path, position: Position) {
        let mut command = editor::command(&self.config.terminal.editor);
        let args = editor::open_at(&command[0], path, position);
        command.extend(args);
        log::info!(
            "opening {} at {position:?} in {:?}",
            path.display(),
            command[0]
        );
        shared.requests.push(Request::NewWindow(Spawn {
            command: Some(command),
            cwd: self.pty.foreground_cwd(),
            ..Spawn::default()
        }));
    }

    /// A selection of whole lines, from `first` to `last` inclusive.
    fn lines_selection(&self, (first, last): (isize, isize)) -> Option<Selection> {
        let screen = self.term.screen();
        let end = screen.row_at(last)?.width().saturating_sub(1);
        Some(Selection::span(
            Point {
                line: first,
                col: 0,
            },
            Point {
                line: last,
                col: end,
            },
            Unit::Word,
        ))
    }

    /// Underlines the link under the pointer while Ctrl is held, and shows
    /// a hand pointer over it.
    fn update_hovered_link(&mut self, shared: &mut Shared) {
        let mut wanted = None;
        let link = if shared.modifiers.ctrl && self.pointer_inside && !self.reporting_mouse(shared)
        {
            let cwd = OnceCell::new();
            // Checking a path touches the file system, which may be slow
            // (a network mount): it is checked off the event loop, and the
            // same path in the same directory once, not on every pointer
            // move and pty read. Until the answer comes, a path is no link
            // (or what it was when last checked).
            let wanted_cell = RefCell::new(None);
            let resolve = |text: &str| {
                let path = expand_home(text)?;
                let dir = if path.is_relative() {
                    cwd.get_or_init(|| self.pty.foreground_cwd()).clone()
                } else {
                    None
                };
                let cached = self
                    .resolved_path
                    .as_ref()
                    .filter(|cached| cached.text == text && cached.dir == dir);
                if cached.is_none_or(|cached| cached.checked.elapsed() >= RESOLVED_PATH_TTL) {
                    let full = dir.as_ref().map_or(path.clone(), |dir| dir.join(&path));
                    *wanted_cell.borrow_mut() = Some((text.to_owned(), dir, full));
                }
                cached.and_then(|cached| cached.file.clone())
            };
            let link =
                shared
                    .links
                    .link_at(self.term.screen(), self.point_at(self.pointer_pos), resolve);
            wanted = wanted_cell.into_inner();
            link
        } else {
            self.resolved_path = None;
            None
        };
        if link != self.hovered_link {
            self.hovered_link = link;
            // A hidden pointer gets the new shape when it shows again.
            if !self.pointer_hidden
                && let Some(pointer) = &shared.pointer
                && let Err(e) = pointer.set_cursor(&shared.conn, self.text_cursor())
            {
                log::debug!("cannot set cursor: {e}");
            }
            self.request_redraw();
        }
        // Last: without a thread, the answer comes at once and looks for
        // the link again, which this call mustn't overwrite.
        if let Some((text, dir, full)) = wanted {
            self.look_up_hovered(shared, text, dir, full);
        }
    }

    /// Checks `full`, the path a hovered link may name (`text` in `dir`),
    /// off the event loop, then looks for the link again with the answer.
    /// While an older check runs, this one waits: the link is looked for
    /// again once that one answers.
    fn look_up_hovered(
        &mut self,
        shared: &mut Shared,
        text: String,
        dir: Option<PathBuf>,
        full: PathBuf,
    ) {
        if self.hover_busy {
            return;
        }
        // Answered on this thread if no other can be started, which makes
        // it free again.
        self.hover_busy = true;
        let paths = HashSet::from([full.clone()]);
        self.look_up_elsewhere(shared, paths, move |window, shared, lookups| {
            let file = lookups.get(&full) == Some(&Some(FileKind::File));
            window.hover_busy = false;
            window.resolved_path = Some(ResolvedPath {
                text,
                dir,
                file: file.then(|| full.to_string_lossy().into_owned()),
                checked: Instant::now(),
            });
            window.update_hovered_link(shared);
        });
    }

    /// The file or directory named at `point`, and what it is, from the
    /// lookups done for the request under way; names not looked up yet go
    /// into `wanted` (see [`TermWindow::looked_up`]).
    fn path_at(
        &self,
        point: Point,
        wanted: &RefCell<HashSet<PathBuf>>,
    ) -> Option<links::Found<(PathBuf, FileKind)>> {
        let cwd = OnceCell::new();
        links::path_at(self.term.screen(), point, |text| {
            self.resolve_path(text, &cwd, wanted)
        })
    }

    /// The path that `text` names, relative names taken from the current
    /// directory of the program in the foreground, which `cwd` keeps once
    /// asked for.
    fn full_path(&self, text: &str, cwd: &OnceCell<Option<PathBuf>>) -> Option<PathBuf> {
        let path = expand_home(text)?;
        let path = if path.is_relative() {
            cwd.get_or_init(|| self.pty.foreground_cwd())
                .as_ref()?
                .join(path)
        } else {
            path
        };
        // Without `.` components or a trailing `/`, which some
        // applications don't take in a URI.
        Some(path.components().collect())
    }

    /// The file `text` names and what it is, from the lookups done for the
    /// request under way (see [`TermWindow::full_path`] and
    /// [`TermWindow::looked_up`]).
    fn resolve_path(
        &self,
        text: &str,
        cwd: &OnceCell<Option<PathBuf>>,
        wanted: &RefCell<HashSet<PathBuf>>,
    ) -> Option<(PathBuf, FileKind)> {
        let path = self.full_path(text, cwd)?;
        let kind = self.looked_up(&path, wanted)?;
        Some((path, kind))
    }

    /// What `path` is, from the lookups done for the request under way;
    /// `None` when it doesn't exist or wasn't looked up, in which case it
    /// goes into `wanted`.
    fn looked_up(&self, path: &Path, wanted: &RefCell<HashSet<PathBuf>>) -> Option<FileKind> {
        match self.fs_lookups.get(path) {
            Some(&kind) => kind,
            None => {
                wanted.borrow_mut().insert(path.to_owned());
                None
            }
        }
    }

    /// Looks `paths` up on the file system off the event loop, as a slow
    /// network mount would stall every window, then goes on with `wait`
    /// (see [`TermWindow::fs_looked_up`]). A newer request replaces it.
    /// While an older lookup runs, `wait` waits for it and then starts
    /// again with its answers.
    fn look_up(&mut self, shared: &mut Shared, paths: HashSet<PathBuf>, wait: FsWait) {
        self.fs_jobs += 1;
        let job = self.fs_jobs;
        self.fs_wait = Some((job, wait));
        if self.fs_busy {
            self.show_notice("Still checking files".into());
            return;
        }
        // Answered on this thread if no other can be started, which makes
        // it free again.
        self.fs_busy = true;
        self.look_up_elsewhere(shared, paths, move |window, shared, lookups| {
            window.fs_looked_up(shared, job, lookups);
        });
    }

    /// Drops the request waiting for file system lookups, whose text is
    /// gone; a running lookup still finishes.
    fn cancel_fs_wait(&mut self) {
        self.fs_wait = None;
    }

    /// Looks `paths` up on another thread, then calls `done` with the
    /// answers; on this one if no thread can be started.
    fn look_up_elsewhere<F>(&mut self, shared: &mut Shared, paths: HashSet<PathBuf>, done: F)
    where
        F: FnOnce(&mut TermWindow, &mut Shared, HashMap<PathBuf, Option<FileKind>>) + 'static,
    {
        let (sender, receiver) = channel::channel();
        // Sent once the answers are watched for, so that they come back
        // if that fails.
        let (job_sender, jobs) = mpsc::channel::<HashSet<PathBuf>>();
        let spawned = std::thread::Builder::new()
            .name("fs-lookup".into())
            .spawn(move || {
                if let Ok(paths) = jobs.recv() {
                    // The window may be gone by now, and that's fine.
                    let _ = sender.send(look_up_paths(paths));
                }
            });
        if let Err(e) = spawned {
            log::warn!("cannot look the files up on another thread: {e}");
            return done(self, shared, look_up_paths(paths));
        }
        let id = self.id;
        // The source goes away by itself once the thread drops the sender.
        // If the thread dies without answers (a panic), the request goes
        // on without them rather than leaving the window busy forever.
        let done = Rc::new(RefCell::new(Some(done)));
        let answer = Rc::clone(&done);
        let inserted = self
            .loop_handle
            .insert_source(receiver, move |event, _, app| {
                let Some(done) = answer.borrow_mut().take() else {
                    return;
                };
                let lookups = match event {
                    channel::Event::Msg(lookups) => lookups,
                    channel::Event::Closed => {
                        log::warn!("the file system lookups stopped without a result");
                        HashMap::new()
                    }
                };
                if let Some((shared, window)) = app.split(id) {
                    done(window, shared, lookups);
                }
            });
        if let Err(e) = inserted {
            // Dropping the job sender ends the thread.
            log::warn!("cannot watch the file system lookups: {e}");
            let done = done
                .borrow_mut()
                .take()
                .expect("never watched, so not called");
            return done(self, shared, look_up_paths(paths));
        }
        // The thread waits for this, so it can't be gone; if it were, the
        // source would go on without answers.
        let _ = job_sender.send(paths);
    }

    /// Lookup job `job` is done: goes on with what waited for it, which
    /// takes paths it still lacks as missing.
    fn fs_looked_up(
        &mut self,
        shared: &mut Shared,
        job: u64,
        lookups: HashMap<PathBuf, Option<FileKind>>,
    ) {
        self.fs_busy = false;
        self.fs_lookups.extend(lookups);
        let Some((waiting, wait)) = self.fs_wait.take() else {
            self.fs_lookups.clear();
            return;
        };
        // A newer request than the job's starts again, with its answers.
        let lookup = if waiting == job {
            Lookup::Final
        } else {
            Lookup::Gather
        };
        match wait {
            // Not over another mode the user went to meanwhile.
            FsWait::Hints if self.search.is_some() || self.vi.is_some() || self.hints.is_some() => {
                self.fs_lookups.clear();
            }
            FsWait::Hints => self.start_hints(shared, lookup),
            FsWait::HintAction { action, text } => {
                let chosen = self.hints.as_ref().and_then(Hints::chosen);
                if chosen.is_some_and(|target| target.text == text) {
                    self.hint_action(shared, action, lookup);
                } else {
                    self.fs_lookups.clear();
                }
            }
            FsWait::Drag { point, serial } => self.drag_from(shared, point, serial, lookup),
            FsWait::Marks { start, end } => {
                self.mark_files(shared, start, end, lookup);
                self.request_redraw();
            }
        }
    }

    /// Marks the file or directory at `start` (or unmarks it), or, when the
    /// pointer moved to `end`, every one named in between.
    fn mark_files(&mut self, shared: &mut Shared, start: Point, end: Point, lookup: Lookup) {
        if start == end {
            // A mark is unmarked even when its file is gone.
            if self.file_marks.remove_at(start) {
                self.fs_lookups.clear();
                return;
            }
            let wanted = RefCell::default();
            let found = self.path_at(start, &wanted);
            let wanted = wanted.into_inner();
            if lookup == Lookup::Gather && !wanted.is_empty() {
                return self.look_up(shared, wanted, FsWait::Marks { start, end });
            }
            self.fs_lookups.clear();
            if let Some(found) = found {
                self.file_marks.toggle(FileMark {
                    start: found.start,
                    end: found.end,
                    path: found.value.0,
                });
            }
            return;
        }
        // A sweep may name thousands of files.
        let cwd = OnceCell::new();
        let wanted = RefCell::default();
        let found = links::paths_in(
            self.term.screen(),
            start.min(end),
            start.max(end),
            MAX_FILE_MARKS.saturating_sub(self.file_marks.len()),
            |text| {
                let (path, kind) = self.resolve_path(text, &cwd, &wanted)?;
                Some((path, kind == FileKind::Dir))
            },
        );
        let wanted = wanted.into_inner();
        if lookup == Lookup::Gather && !wanted.is_empty() {
            return self.look_up(shared, wanted, FsWait::Marks { start, end });
        }
        self.fs_lookups.clear();
        for found in found {
            self.file_marks.add(FileMark {
                start: found.start,
                end: found.end,
                path: found.value.0,
            });
        }
    }

    /// Drags `paths` out of the window, for another application to drop
    /// (as a copy). `serial` is that of the press that started it.
    /// `paths` aren't empty; `label` says what follows the pointer, and
    /// `marks` whether they are the window's marks.
    fn start_drag(
        &mut self,
        shared: &mut Shared,
        paths: Vec<PathBuf>,
        marks: bool,
        label: &str,
        serial: u32,
    ) {
        let (Some(manager), Some(device)) = (&shared.data_device_manager, &shared.data_device)
        else {
            log::warn!("cannot drag (wl_data_device_manager missing)");
            return;
        };
        // Drag sources set their actions, which needs version 3.
        if manager.data_device_manager().version() < 3 {
            log::warn!("cannot drag (wl_data_device_manager older than version 3)");
            return;
        }
        // The press started no selection that the drag should leave behind.
        self.selection = None;
        self.selecting = false;
        self.shift_press = false;
        self.last_click = None;
        self.request_redraw();
        // Compositors (wlroots ones, at least) keep the cursor the window
        // set last for the whole drag, as no window has the pointer then.
        if let Some(pointer) = &shared.pointer
            && let Err(e) = pointer.set_cursor(&shared.conn, CursorIcon::Grabbing)
        {
            log::debug!("cannot set cursor: {e}");
        }
        let source = manager.create_drag_and_drop_source(&self.qh, DRAG_MIMES, DndAction::Copy);
        // The icon's content is committed once it has its role, which
        // starting the drag gives it.
        let icon = shared.compositor.create_surface(&self.qh);
        source.start_drag(device, self.window.wl_surface(), Some(&icon), serial);
        log::info!(
            "dragging {} file(s), from {}",
            paths.len(),
            paths[0].display()
        );
        let icon = self.draw_drag_icon(shared, icon, label);
        shared.drag_out = Some(DragOut {
            source,
            paths,
            window: self.id,
            marks,
            _icon: icon,
        });
    }

    /// Drags the file or directory named at `point` out, or every marked
    /// file if `point` is on a mark and they all still exist. `serial` is
    /// that of the press that started it, whose button must still be held
    /// once the files have been looked up.
    fn drag_from(&mut self, shared: &mut Shared, point: Point, serial: u32, lookup: Lookup) {
        let wanted = RefCell::default();
        let (found, marks) = if self.file_marks.at(point).is_some() {
            let marks: Vec<(&Path, Option<FileKind>)> = self
                .file_marks
                .paths()
                .map(|path| (path, self.looked_up(path, &wanted)))
                .collect();
            (None, marks)
        } else {
            (self.path_at(point, &wanted), Vec::new())
        };
        let wanted = wanted.into_inner();
        if lookup == Lookup::Gather && !wanted.is_empty() {
            return self.look_up(shared, wanted, FsWait::Drag { point, serial });
        }
        let (paths, label, marked) = if let Some(found) = found {
            let (path, kind) = found.value;
            let label = drag_label(&path, kind == FileKind::Dir);
            (vec![path], label, false)
        } else if let Some(&(first, first_kind)) = marks.first() {
            if let Some(&(gone, _)) = marks.iter().find(|(_, kind)| kind.is_none()) {
                log::warn!("not dragging the marked files: {} is gone", gone.display());
                self.fs_lookups.clear();
                return;
            }
            let label = marks_label(first, first_kind == Some(FileKind::Dir), marks.len());
            let paths: Vec<PathBuf> = marks.iter().map(|&(path, _)| path.to_path_buf()).collect();
            (paths, label, true)
        } else {
            self.fs_lookups.clear();
            return;
        };
        self.fs_lookups.clear();
        self.start_drag(shared, paths, marked, &label, serial);
    }

    /// Shows `text` on `surface`, the icon of a drag, in the window's font
    /// and colors, below and right of the pointer.
    fn draw_drag_icon(&mut self, shared: &Shared, surface: WlSurface, text: &str) -> DragIcon {
        let mut icon = DragIcon {
            surface,
            viewport: None,
            buffer: None,
        };
        // With fractional scaling, a viewport maps the buffer to the
        // logical size; otherwise the integer buffer scale does.
        let fractional = self.viewport.is_some();
        let multiple = if fractional {
            1
        } else {
            (self.scale as u32).max(1)
        };
        let padding = (DRAG_ICON_PADDING * self.scale).round() as u32;
        let label = self.renderer.label(text, padding, multiple);
        let (width, height) = (label.width as i32, label.height as i32);
        let drawn = SlotPool::new(label.pixels.len(), &shared.shm)
            .map_err(|e| e.to_string())
            .and_then(|mut pool| {
                let (buffer, canvas) = pool
                    .create_buffer(width, height, width * 4, wl_shm::Format::Argb8888)
                    .map_err(|e| e.to_string())?;
                // sctk rounds slots up to 64 bytes: the canvas may be
                // longer than the image.
                canvas[..label.pixels.len()].copy_from_slice(&label.pixels);
                Ok((buffer, pool))
            });
        let (buffer, pool) = match drawn {
            Ok(drawn) => drawn,
            Err(e) => {
                log::warn!("cannot draw the drag icon: {e}");
                return icon;
            }
        };
        let surface = &icon.surface;
        if fractional {
            if let Some(viewporter) = &shared.viewporter {
                let viewport = viewporter.get_viewport(surface, &self.qh, ScaleData);
                let logical = |px: i32| ((f64::from(px) / self.scale).round() as i32).max(1);
                viewport.set_destination(logical(width), logical(height));
                icon.viewport = Some(viewport);
            }
        } else {
            surface.set_buffer_scale(multiple as i32);
        }
        if let Err(e) = buffer.attach_to(surface) {
            log::warn!("cannot attach the drag icon: {e}");
            return icon;
        }
        let (x, y) = DRAG_ICON_OFFSET;
        if surface.version() >= 5 {
            surface.offset(x, y);
        } else {
            surface.attach(Some(buffer.wl_buffer()), x, y);
        }
        surface.damage_buffer(0, 0, width, height);
        surface.commit();
        icon.buffer = Some((buffer, pool));
        icon
    }

    /// Loses the keyboard focus.
    fn lose_keyboard(&mut self, shared: &mut Shared) {
        if shared.keyboard_focus == Some(self.id) {
            shared.keyboard_focus = None;
        }
        // Releases of keys pressed here go elsewhere now.
        shared.sent_keys.clear();
        self.focused = false;
        if self.term.screen().modes.focus_events {
            self.send(b"\x1b[O");
        }
        self.request_redraw();
    }

    /// Opens another window in the current directory of the program in
    /// the foreground.
    fn new_window(&self, shared: &mut Shared) {
        let cwd = self.pty.foreground_cwd();
        if let Some(dir) = &cwd {
            log::info!("opening a new window in {}", dir.display());
        }
        shared.requests.push(Request::NewWindow(Spawn {
            cwd,
            ..Spawn::default()
        }));
    }

    /// Opens a link with its launcher (its file kind's, or else
    /// `url.launcher`), without waiting for it. The launcher gets a fresh
    /// activation token if the compositor can issue one, so that the
    /// window it opens may take the focus.
    fn open_link(&self, shared: &Shared, link: &Link) {
        let target = &link.target;
        let launcher = link
            .kind
            .and_then(|i| self.config.files.by_precedence().get(i).copied())
            .map(|kind| &kind.launcher)
            .filter(|launcher| !launcher.is_empty())
            .unwrap_or(&self.config.url.launcher);
        let Some((program, args)) = launcher.split_first() else {
            return;
        };
        if !crate::links::is_openable(target) {
            log::warn!("not opening {target:?}: the launcher would take it for an option");
            return;
        }
        log::info!("opening {target}");
        // Browsers print noise on startup (Chromium's "zygote" errors when
        // an instance is already running); only the exit status matters.
        let mut command = Command::new(program);
        command
            .args(args)
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Jotty's own were spent on its window.
            .env_remove("XDG_ACTIVATION_TOKEN")
            .env_remove("DESKTOP_STARTUP_ID");
        let (Some(activation), Some(seat)) = (&shared.activation, shared.seat()) else {
            log::debug!("launching without an activation token: no xdg-activation or no seat");
            return spawn_launcher(&mut command);
        };
        // The launcher starts once the token arrives.
        request_token(
            activation,
            &self.qh,
            TokenRequest {
                app_id: Some(self.app_id.clone()),
                seat_and_serial: Some((seat, shared.last_serial)),
                surface: self.window.wl_surface().clone(),
                launcher: Some(Mutex::new(command)),
            },
        );
    }

    /// Whether pointer events go to the program: it asked for them, and
    /// Shift isn't held (Shift keeps selecting and scrolling in jotty).
    fn reporting_mouse(&self, shared: &Shared) -> bool {
        self.term.screen().modes.mouse != MouseMode::Off && !shared.modifiers.shift
    }

    /// Whether pointer events use the detailed encoding: `?5523` is set
    /// and the mode is one it applies to.
    fn detailed_mouse(&self) -> bool {
        let modes = self.term.screen().modes;
        modes.detailed_mouse
            && matches!(
                modes.mouse,
                MouseMode::Normal | MouseMode::ButtonMotion | MouseMode::AnyMotion
            )
    }

    /// The pointer in pixels from the first cell, as `?1016` counts them
    /// but negative where the pointer is above or left of it.
    fn pointer_pixel(&self, pos: (f64, f64)) -> (i64, i64) {
        let (x, y) = self.text_offset(pos);
        (x.floor() as i64, y.floor() as i64)
    }

    /// Sends a detailed event, after entering if the program wasn't told
    /// yet. `pos` is where the pointer is, or `None` for where it was.
    fn send_detailed(&mut self, shared: &Shared, kind: DetailedKind, pos: Option<(f64, f64)>) {
        if !self.detail.inside && kind != DetailedKind::Leave {
            self.detail.inside = true;
            // The pointer entered before the press.
            let pressed = match kind {
                DetailedKind::Press { button, .. } => button,
                _ => 0,
            };
            self.send_detail_event(shared, DetailedKind::Enter, pos, pressed);
        }
        self.send_detail_event(shared, kind, pos, 0);
    }

    /// Sends one detailed event, with the buttons held except `without`.
    fn send_detail_event(
        &mut self,
        shared: &Shared,
        kind: DetailedKind,
        pos: Option<(f64, f64)>,
        without: u8,
    ) {
        if let Some(pos) = pos {
            self.detail.at = (self.cell_at(pos), self.pointer_pixel(pos));
        }
        let ((col, row), (x, y)) = self.detail.at;
        self.detail.serial = self.detail.serial % 2_147_483_647 + 1;
        let buttons = self
            .held_buttons
            .iter()
            .filter(|button| button.number() != without)
            .filter_map(|button| button.index())
            .fold(0, |bits, index| bits | 1 << index);
        let event = DetailedMouseEvent {
            kind,
            serial: self.detail.serial,
            col,
            row,
            x,
            y,
            buttons,
            mods: shared.modifiers,
            time_ms: self.detail.time,
        };
        self.send(&input::encode_detailed(&event));
    }

    /// Sends a button or motion event in the detailed encoding, if the
    /// mode includes it.
    fn report_detailed(&mut self, shared: &Shared, action: MouseAction, pos: (f64, f64)) {
        let pixel = self.pointer_pixel(pos);
        let kind = match action {
            MouseAction::Press(button) => {
                let radius = i64::from(self.renderer.cell().height / 2);
                let time = self.detail.time;
                // A press within the double click interval and a short
                // distance of the last one goes on counting.
                let count = match self.detail.last_press {
                    Some((last, same, at, n))
                        if same == button
                            && time.wrapping_sub(last) <= DOUBLE_CLICK_MS
                            && (pixel.0 - at.0).pow(2) + (pixel.1 - at.1).pow(2)
                                <= radius.pow(2) =>
                    {
                        n.saturating_add(1)
                    }
                    _ => 1,
                };
                self.detail.last_press = Some((time, button, pixel, count));
                self.detail.set_count(button, count);
                DetailedKind::Press {
                    button: button.number(),
                    count,
                }
            }
            MouseAction::Release(button) => DetailedKind::Release {
                button: button.number(),
                count: self.detail.count(button),
            },
            MouseAction::Motion(held) => {
                let wanted = match self.term.screen().modes.mouse {
                    MouseMode::AnyMotion => true,
                    MouseMode::ButtonMotion => held.is_some(),
                    _ => false,
                };
                if !wanted || (self.detail.inside && self.detail.at.1 == pixel) {
                    return;
                }
                DetailedKind::Motion
            }
        };
        self.send_detailed(shared, kind, Some(pos));
    }

    /// Sends a scroll in the detailed encoding: wheel clicks as they come,
    /// touchpad movement in whole pixels.
    fn report_detailed_scroll(
        &mut self,
        shared: &Shared,
        vertical: &AxisScroll,
        horizontal: &AxisScroll,
        pos: (f64, f64),
    ) {
        let stop = vertical.stop || horizontal.stop;
        if vertical.is_none() && horizontal.is_none() {
            return;
        }
        let clicks = |axis: &AxisScroll| {
            i64::from(if axis.value120 != 0 {
                axis.value120
            } else {
                axis.discrete * 120
            })
        };
        let (mut dx, mut dy) = (clicks(horizontal), clicks(vertical));
        let (unit, phase) = if dx != 0 || dy != 0 {
            self.detail.scrolling &= !stop;
            (1, 0)
        } else {
            let pixels = &mut self.detail.pixels;
            pixels.0 += horizontal.absolute * self.scale;
            pixels.1 += vertical.absolute * self.scale;
            (dx, dy) = (pixels.0.trunc() as i64, pixels.1.trunc() as i64);
            *pixels = if stop {
                (0.0, 0.0)
            } else {
                (pixels.0 - dx as f64, pixels.1 - dy as f64)
            };
            let phase = match (stop, self.detail.scrolling) {
                (true, _) => 3,
                (false, true) => 2,
                (false, false) => 1,
            };
            self.detail.scrolling = !stop;
            // Less than a pixel is reported with a later event.
            if dx == 0 && dy == 0 && phase == 2 {
                return;
            }
            (2, phase)
        };
        let inverted = [vertical, horizontal]
            .iter()
            .any(|axis| axis.relative_direction == Some(AxisRelativeDirection::Inverted));
        let source = self.detail.source.unwrap_or(u8::from(unit == 1));
        if stop {
            self.detail.source = None;
        }
        let kind = DetailedKind::Scroll {
            dx,
            dy,
            unit,
            source,
            phase,
            flags: 2 * u8::from(inverted),
        };
        self.send_detailed(shared, kind, Some(pos));
    }

    /// Sends a pointer event to the program, if its mode includes it.
    fn report_mouse(&mut self, shared: &mut Shared, action: MouseAction, pos: (f64, f64)) {
        if self.detailed_mouse() {
            self.report_detailed(shared, action, pos);
            return;
        }
        let modes = self.term.screen().modes;
        let (col, row) = if modes.mouse_encoding == MouseEncoding::SgrPixels {
            self.pixel_at(pos)
        } else {
            self.cell_at(pos)
        };
        if matches!(action, MouseAction::Motion(_)) && self.mouse_cell == Some((col, row)) {
            return;
        }
        self.mouse_cell = Some((col, row));
        let event = MouseEvent {
            action,
            col,
            row,
            mods: shared.modifiers,
        };
        if let Some(bytes) = input::encode_mouse(event, modes.mouse, modes.mouse_encoding) {
            self.send(&bytes);
        }
    }

    /// Converts a scroll event into whole steps, `per_notch` per wheel notch
    /// (touchpads scroll by pixels: one step per cell height).
    fn scroll_steps(&mut self, axis: &AxisScroll, direction: Axis, per_notch: f64) -> isize {
        let cell_height = f64::from(self.renderer.cell().height) / self.scale;
        let accum = match direction {
            Axis::Vertical => &mut self.scroll_accum.vertical,
            Axis::Horizontal => &mut self.scroll_accum.horizontal,
        };
        // The finger left the touchpad; a part of a step doesn't carry over.
        if axis.stop {
            *accum = 0.0;
        }
        *accum += if axis.value120 != 0 {
            f64::from(axis.value120) / 120.0 * per_notch
        } else if axis.discrete != 0 {
            f64::from(axis.discrete) * per_notch
        } else {
            axis.absolute / cell_height
        };
        let steps = accum.trunc();
        *accum -= steps;
        steps as isize
    }

    /// Runs the actions bound to the wheel with the held modifiers, or else
    /// reports it to the program or scrolls.
    fn wheel(
        &mut self,
        shared: &mut Shared,
        vertical: &AxisScroll,
        horizontal: &AxisScroll,
        pos: (f64, f64),
    ) {
        if self.run_wheel_bindings(shared, vertical, horizontal) {
            return;
        }
        if self.reporting_mouse(shared) {
            self.report_wheel(shared, vertical, horizontal, pos);
        } else {
            self.scroll(vertical);
        }
    }

    /// Runs the action bound to each direction the wheel turned in, once per
    /// notch. Returns whether any was bound.
    fn run_wheel_bindings(
        &mut self,
        shared: &mut Shared,
        vertical: &AxisScroll,
        horizontal: &AxisScroll,
    ) -> bool {
        let mut bound = false;
        for (axis, direction_of_axis, back, forward) in [
            (vertical, Axis::Vertical, Wheel::Up, Wheel::Down),
            (horizontal, Axis::Horizontal, Wheel::Left, Wheel::Right),
        ] {
            let direction = axis.value120.signum() + axis.discrete.signum();
            let wheel = match (direction, axis.absolute) {
                (d, _) if d < 0 => back,
                (d, _) if d > 0 => forward,
                (_, a) if a < 0.0 => back,
                (_, a) if a > 0.0 => forward,
                _ => continue,
            };
            let Some(action) = self.config.keybinds.lookup_wheel(wheel, shared.modifiers) else {
                continue;
            };
            bound = true;
            for _ in 0..self
                .scroll_steps(axis, direction_of_axis, 1.0)
                .unsigned_abs()
            {
                self.run_action(shared, action);
            }
        }
        bound
    }

    /// Reports wheel movement as button 64–67 presses, one per notch.
    fn report_wheel(
        &mut self,
        shared: &mut Shared,
        vertical: &AxisScroll,
        horizontal: &AxisScroll,
        pos: (f64, f64),
    ) {
        if self.detailed_mouse() {
            self.report_detailed_scroll(shared, vertical, horizontal, pos);
            return;
        }
        for (axis, direction, back, forward) in [
            (
                vertical,
                Axis::Vertical,
                MouseButton::WheelUp,
                MouseButton::WheelDown,
            ),
            (
                horizontal,
                Axis::Horizontal,
                MouseButton::WheelLeft,
                MouseButton::WheelRight,
            ),
        ] {
            if axis.is_none() {
                continue;
            }
            let steps = self.scroll_steps(axis, direction, 1.0);
            let button = if steps < 0 { back } else { forward };
            for _ in 0..steps.unsigned_abs() {
                self.mouse_cell = None;
                self.report_mouse(shared, MouseAction::Press(button), pos);
            }
        }
    }

    fn scroll(&mut self, axis: &AxisScroll) {
        let touchpad = axis.value120 == 0 && axis.discrete == 0;
        // Hint labels sit on whole rows, so they keep scrolling by rows.
        if touchpad && !self.term.screen().is_alt_screen() && self.hints.is_none() {
            self.scroll_pixels(axis);
            return;
        }
        let lines = self.scroll_steps(axis, Axis::Vertical, 3.0);
        if lines == 0 {
            return;
        }
        let screen = self.term.screen();
        if screen.is_alt_screen() {
            // Full-screen programs have no scrollback; send arrow keys instead.
            let key: &[u8] = match (lines < 0, screen.modes.app_cursor) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            self.send(&key.repeat(lines.unsigned_abs()));
        } else if touchpad || !self.config.terminal.smooth_scroll || self.hints.is_some() {
            self.term.screen_mut().scroll_display(-lines);
            if self.term.screen_mut().take_dirty() {
                self.request_redraw();
            }
        } else {
            // Positive is into the history for the screen.
            let pixels = -lines as i64 * i64::from(self.renderer.cell().height);
            let now = Instant::now();
            let view = self.view_pos();
            // Nowhere to go: at the bottom going down, or at the top going up.
            let at_top = screen.display_offset() >= screen.grid().history.len();
            if (pixels < 0 && view.0 <= 0) || (pixels > 0 && at_top) {
                return;
            }
            match &mut self.glide {
                Some(glide) if glide.follows(view, 0) => glide.extend(pixels, now),
                glide => *glide = Some(Glide::new(pixels, view, now)),
            }
            // The frame that follows moves the view.
            self.request_redraw();
        }
    }

    /// The view's position in pixels from the bottom of the history, and
    /// from the first line ever scrolled off, as [`Glide`] wants it.
    fn view_pos(&self) -> (i64, i64) {
        let screen = self.term.screen();
        let height = i64::from(self.renderer.cell().height);
        let from_bottom = screen.display_offset() as i64 * height + i64::from(screen.scroll_px());
        (
            from_bottom,
            screen.grid().scrolled as i64 * height - from_bottom,
        )
    }

    /// Moves the view on in the wheel's smooth scroll, once per frame. It
    /// ends at its target, at an end of the history, or when anything else
    /// moved the view.
    fn step_glide(&mut self) {
        let Some(mut glide) = self.glide.take() else {
            return;
        };
        if !glide.follows(self.view_pos(), 0)
            || self.term.screen().is_alt_screen()
            || self.hints.is_some()
        {
            return;
        }
        let (delta, done) = glide.step(Instant::now());
        let before = self.view_pos();
        let height = self.renderer.cell().height;
        self.term.screen_mut().scroll_pixels(delta, height);
        self.term.screen_mut().take_dirty();
        let view = self.view_pos();
        // Short of where it should be: the end of the history.
        if glide.follows(view, delta) && !done {
            glide.set_view(view);
            self.glide = Some(glide);
            // The next step needs a frame, even when this one moved nothing.
            self.dirty = true;
        } else if view != before {
            self.dirty = true;
        }
    }

    /// Scrolls the history by the pixels a touchpad moved.
    fn scroll_pixels(&mut self, axis: &AxisScroll) {
        let accum = &mut self.scroll_accum.pixels;
        if axis.stop {
            *accum = 0.0;
        }
        // Positive is toward the bottom, which moves the content up.
        *accum -= axis.absolute * self.scale;
        let pixels = accum.trunc();
        *accum -= pixels;
        if pixels == 0.0 {
            return;
        }
        let cell_height = self.renderer.cell().height;
        self.term
            .screen_mut()
            .scroll_pixels(pixels as i64, cell_height);
        if self.term.screen_mut().take_dirty() {
            self.request_redraw();
        }
    }

    fn copy(&mut self, shared: &mut Shared) {
        let Some(selection) = self.selection.filter(|s| !s.is_empty()) else {
            return;
        };
        self.copy_text(shared, selection.text(self.term.screen()));
    }

    /// Puts `text` on the clipboard, and says what was copied.
    fn copy_text(&mut self, shared: &mut Shared, text: String) {
        let notice = copied_notice(&text);
        if self.set_clipboard(shared, text) {
            self.show_copy_notice(notice);
        }
    }

    /// Puts `text` on the clipboard. Returns whether it did: not for empty
    /// text, nor without a clipboard, which is then also shown.
    fn set_clipboard(&mut self, shared: &mut Shared, text: String) -> bool {
        if text.is_empty() {
            return false;
        }
        let (Some(manager), Some(device)) = (&shared.data_device_manager, &shared.data_device)
        else {
            log::warn!("no clipboard support (wl_data_device_manager missing)");
            self.show_copy_notice("Nothing copied: no clipboard".into());
            return false;
        };
        let source = manager.create_copy_paste_source(&self.qh, PASTE_MIMES);
        source.set_selection(device, shared.last_serial);
        shared.copy_source = Some((source, text));
        true
    }

    /// Puts the text a program sent (OSC 52) on the clipboard or the
    /// primary selection, or clears it for an empty text. Only the
    /// clipboard is shown: it is what pasting elsewhere takes.
    fn write_clipboard(&mut self, shared: &mut Shared, write: ClipboardWrite) {
        match write.clipboard {
            Some(text) if text.is_empty() => {
                if let Some(device) = &shared.data_device {
                    device.unset_selection(shared.last_serial);
                    shared.copy_source = None;
                    self.show_copy_notice("Clipboard cleared by program".into());
                }
            }
            Some(text) => {
                if self.set_clipboard(shared, text) {
                    self.show_copy_notice("Clipboard set by program".into());
                }
            }
            None => {}
        }
        match write.primary {
            Some(text) if text.is_empty() => {
                if let Some(device) = &shared.primary_device {
                    device.unset_selection(shared.last_serial);
                    shared.primary_source = None;
                }
            }
            Some(text) => self.set_primary_text(shared, text),
            None => {}
        }
    }

    /// Offers the selection as the primary selection, which a middle click
    /// pastes (here or in other applications).
    fn set_primary(&mut self, shared: &mut Shared) {
        let Some(selection) = self.selection.filter(|s| !s.is_empty()) else {
            return;
        };
        let text = selection.text(self.term.screen());
        self.set_primary_text(shared, text);
    }

    /// Offers `text` as the primary selection.
    fn set_primary_text(&mut self, shared: &mut Shared, text: String) {
        let (Some(manager), Some(device)) =
            (&shared.primary_selection_manager, &shared.primary_device)
        else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let source = manager.create_selection_source(&self.qh, PASTE_MIMES);
        source.set_selection(device, shared.last_serial);
        shared.primary_source = Some((source, text));
    }

    /// Pastes the primary selection, or the clipboard where the compositor
    /// has no primary selection.
    fn paste_primary(&mut self, shared: &mut Shared) {
        if shared.primary_selection_manager.is_none() {
            return self.paste(shared);
        }
        if let Some((_, text)) = &shared.primary_source {
            let text = text.clone();
            return self.paste_text(&text);
        }
        let Some(offer) = shared
            .primary_device
            .as_ref()
            .and_then(|d| d.data().selection_offer())
        else {
            return;
        };
        let Some(mime) = offer.with_mime_types(paste_mime) else {
            return;
        };
        match offer.receive(mime) {
            Ok(pipe) => self.paste_from(pipe, None),
            Err(e) => log::warn!("cannot read the primary selection: {e}"),
        }
    }

    fn paste(&mut self, shared: &mut Shared) {
        // Our own selection: skip the round trip through the compositor.
        if let Some((_, text)) = &shared.copy_source {
            let text = text.clone();
            self.paste_text(&text);
            return;
        }
        let Some(offer) = shared
            .data_device
            .as_ref()
            .and_then(|d| d.data().selection_offer())
        else {
            return;
        };
        let Some(mime) = offer.with_mime_types(paste_mime) else {
            return;
        };
        match offer.receive(mime) {
            Ok(pipe) => self.paste_from(pipe, None),
            Err(e) => log::warn!("cannot read clipboard: {e}"),
        }
    }

    /// Reads pasted text from another client without blocking, then sends it.
    /// `dropped` is the drop it comes from, if it isn't a paste.
    fn paste_from(&mut self, pipe: ReadPipe, dropped: Option<Dropped>) {
        let mut data = Vec::new();
        let id = self.id;
        // When data last arrived, and whether the pipe's source is gone,
        // for the timeout below.
        let last_read = Rc::new(Cell::new(Instant::now()));
        let finished = Rc::new(Cell::new(false));
        let (read_at, done) = (Rc::clone(&last_read), Rc::clone(&finished));
        let inserted = self.loop_handle.insert_source(pipe, move |_, file, app| {
            let action = Self::read_paste(file, app, id, &mut data, dropped.as_ref());
            read_at.set(Instant::now());
            if matches!(action, PostAction::Remove) {
                done.set(true);
            }
            action
        });
        let token = match inserted {
            Ok(token) => token,
            Err(e) => return log::warn!("cannot read clipboard: {e}"),
        };
        let handle = self.loop_handle.clone();
        let timer = Timer::from_duration(PASTE_TIMEOUT);
        let inserted = self.loop_handle.insert_source(timer, move |_, _, _| {
            if finished.get() {
                return TimeoutAction::Drop;
            }
            let idle = last_read.get().elapsed();
            if idle < PASTE_TIMEOUT {
                return TimeoutAction::ToDuration(PASTE_TIMEOUT - idle);
            }
            log::warn!("the clipboard owner stopped sending; dropping the paste");
            handle.remove(token);
            TimeoutAction::Drop
        });
        if let Err(e) = inserted {
            log::warn!("cannot time out the paste: {e}");
        }
    }

    /// Reads what the clipboard owner sent so far into `data`, and pastes
    /// it once the pipe closes.
    fn read_paste(
        file: &mut NoIoDrop<File>,
        app: &mut App,
        id: WindowId,
        data: &mut Vec<u8>,
        dropped: Option<&Dropped>,
    ) -> PostAction {
        use std::io::Read;
        // The window closed before the paste arrived.
        let Some(window) = app.window_mut(id) else {
            return PostAction::Remove;
        };
        // SAFETY: the file is only read, never closed or replaced.
        let file: &mut File = unsafe { file.get_mut() };
        let mut buf = [0u8; 1 << 14];
        match file.read(&mut buf) {
            Ok(0) => {
                let text = match dropped {
                    Some(dropped) => {
                        dropped.read.set(true);
                        match dropped.uri_list {
                            true => Cow::Owned(drop::uri_list_text(data)),
                            false => String::from_utf8_lossy(data),
                        }
                    }
                    None => String::from_utf8_lossy(data),
                };
                window.paste_text(&text);
                PostAction::Remove
            }
            Ok(n) if data.len() + n > MAX_PASTE => {
                log::warn!("clipboard data over {MAX_PASTE} bytes; not pasting it");
                *data = Vec::new();
                PostAction::Remove
            }
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                PostAction::Continue
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                PostAction::Continue
            }
            Err(e) => {
                log::warn!("cannot read clipboard: {e}");
                PostAction::Remove
            }
        }
    }

    /// Asks the compositor to draw attention to the window, if it isn't
    /// focused: an activation request without a valid input serial, which
    /// compositors show as urgency instead of switching focus.
    fn ring_bell(&mut self, shared: &mut Shared) {
        if self.focused || !self.config.window.bell_urgent {
            return;
        }
        self.request_attention(shared);
    }

    fn request_attention(&mut self, shared: &mut Shared) {
        if self.attention_requested {
            return;
        }
        self.attention_requested = true;
        if let Some(activation) = &shared.activation {
            request_token(
                activation,
                &self.qh,
                TokenRequest {
                    app_id: Some(self.app_id.clone()),
                    seat_and_serial: None,
                    surface: self.window.wl_surface().clone(),
                    launcher: None,
                },
            );
        }
    }

    /// Notifies that a command finished, if it ran long enough.
    fn command_finished(&mut self, shared: &mut Shared, done: FinishedCommand) {
        let after = self.config.window.command_notify_after;
        if after == 0 || done.duration < Duration::from_secs(after.into()) {
            return;
        }
        let duration = format_duration(done.duration);
        let body = match done.exit_code {
            Some(code) if code != 0 => format!("Failed with exit code {code} after {duration}"),
            _ => format!("Finished after {duration}"),
        };
        self.show_notification(shared, Notification::new(done.command, body));
    }

    /// Shows a desktop notification, if the window isn't focused (or, if
    /// the program asks, can't be seen) and the program isn't sending too
    /// many. Clicking it focuses the window.
    fn show_notification(&mut self, shared: &mut Shared, notification: Notification) {
        if self.focused
            || notification.only_invisible && !self.suspended
            || !self.config.window.notifications
        {
            return;
        }
        if !shared.notifier.limit.allow(Instant::now()) {
            log::debug!("too many notifications; dropping one");
            return;
        }
        let title = notification
            .title
            .as_deref()
            .unwrap_or(&self.title)
            .to_string();
        if shared.bus.is_some() {
            shared.send_notification(self.id, &title, &notification);
            return;
        }
        if !shared.connect_bus() {
            return;
        }
        let queued = &mut shared.notifier.queued;
        // An update of one still waiting takes its place.
        let same = |(window, _, n): &(WindowId, String, Notification)| {
            *window == self.id && n.id.is_some() && n.id == notification.id
        };
        if let Some(i) = queued.iter().position(same) {
            queued[i] = (self.id, title, notification);
        } else if queued.len() < MAX_QUEUED_NOTIFICATIONS {
            queued.push((self.id, title, notification));
        }
    }

    fn paste_text(&mut self, text: &str) {
        let bytes = input::encode_paste(text, self.term.screen().modes.bracketed_paste);
        self.scroll_to_bottom();
        self.send(&bytes);
    }

    /// Applies a reloaded config, `new`, that replaces `old`. `fonts` are
    /// the window's new fonts when the family changed.
    fn apply_config(
        &mut self,
        compositor: &CompositorState,
        old: &Config,
        new: &Rc<Config>,
        fonts: Option<Fonts>,
    ) {
        self.config = Rc::clone(new);
        let mut relayout = old.window.padding != new.window.padding;
        if let Some(fonts) = fonts {
            self.renderer.set_fonts(fonts);
            relayout = true;
        }
        if old.font.size != new.font.size {
            // A new configured size replaces any zooming.
            self.font_points = new.font.size;
            self.renderer
                .set_font_size(font::points_to_px(self.font_points, self.scale as f32));
            relayout = true;
        }

        let theme = Theme::from_config(new);
        self.term
            .screen_mut()
            .set_default_colors(theme.default_colors());
        self.term
            .screen_mut()
            .set_default_cursor_style(cursor_style(new));
        // Redrawn below, as in `apply_size`.
        self.term.screen_mut().take_dirty();
        self.update_blink();
        self.renderer.set_theme(theme);

        if (old.window.opacity >= 1.0) != (new.window.opacity >= 1.0) {
            let surface = self.window.wl_surface();
            if new.window.opacity >= 1.0 {
                set_whole_region(compositor, |region| surface.set_opaque_region(region));
            } else {
                surface.set_opaque_region(None);
            }
        }
        if !new.window.blur
            && let Some(blur) = self.blur.take()
        {
            blur.destroy();
        }
        if (&old.url, &old.files) != (&new.url, &new.files) {
            self.hovered_link = None;
        }

        if relayout {
            self.apply_size();
        } else {
            self.request_redraw();
        }
    }

    /// An input method event for this window, which has the input method's
    /// focus (or just lost it).
    fn text_input_event(
        &mut self,
        shared: &Shared,
        text_input: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
    ) {
        use zwp_text_input_v3::Event;
        match event {
            Event::Enter { .. } => {
                self.ime.active = true;
                text_input.enable();
                self.update_text_input(/* force= */ true);
            }
            Event::Leave { .. } => {
                text_input.disable();
                text_input.commit();
                self.ime.reset();
                self.text_input = None;
                self.request_redraw();
            }
            Event::PreeditString {
                text,
                cursor_begin,
                cursor_end,
            } => self.ime.set_preedit(text, cursor_begin, cursor_end),
            Event::CommitString { text } => self.ime.set_commit(text),
            Event::DeleteSurroundingText {
                before_length,
                after_length,
            } => self.ime.set_delete(before_length, after_length),
            Event::Done { .. } => {
                if let Some(search) = &mut self.search
                    && self.close_dialog.is_none()
                {
                    // The query is the text being edited, not the screen.
                    self.ime.done_into(&mut search.query);
                    let direction = search.direction;
                    self.search_step(direction, /* inclusive= */ true);
                } else {
                    let bytes = self.ime.done();
                    if self.vi.is_some() || self.hints.is_some() || self.close_dialog.is_some() {
                        // Vi mode, hints and the dialog take keys, not text,
                        // and the program isn't the one being typed to.
                    } else if !bytes.is_empty() {
                        // Text from an input method is typing too.
                        self.hide_pointer(shared);
                        self.restart_blink();
                        self.ime_caused_change = true;
                        self.scroll_to_bottom();
                        self.send(&bytes);
                    }
                }
                self.request_redraw();
            }
            _ => {}
        }
    }

    /// Tells the input method about the text around the cursor and where
    /// the cursor is, if either changed (or always, with `force`).
    fn update_text_input(&mut self, force: bool) {
        if !self.ime.active {
            return;
        }
        let Some(text_input) = self.text_input.clone() else {
            return;
        };
        let screen = self.term.screen();
        let (row, col) = screen.cursor();
        let surrounding = match &self.search {
            // The search bar is what is typed into; the IME deletes from it.
            Some(search) => Surrounding::at_end(&search.query),
            None => Surrounding::from_row(&screen.grid().rows[row], screen.input_start(), col),
        };
        // The preedit moves left when it doesn't fit before the line end,
        // and the input method's window goes with it.
        let col = match (&self.search, &self.ime.preedit) {
            (None, Some(preedit)) => renderer::preedit_column(preedit, col, screen.cols()),
            _ => col,
        };
        let cell = self.renderer.cell();
        let pad = self.padding();
        let logical = |px: u32| (f64::from(px) / self.scale) as i32;
        let rect = (
            logical(pad + col as u32 * cell.width),
            logical(pad + self.scroll_px() + row as u32 * cell.height),
            logical(cell.width).max(1),
            logical(cell.height).max(1),
        );
        // A password prompt (echo off) tells the input method to pass keys
        // through as typed. Inside a multiplexer the pty is in raw mode, so
        // the multiplexer reports its pane's prompt (OSC 7700;password).
        // The search bar, vi mode and the dialog take keys themselves, so they
        // never are.
        let own_input = self.search.is_some() || self.vi.is_some() || self.close_dialog.is_some();
        let content = Content::new(
            self.pty.password_input() || screen.password_prompt(),
            own_input,
        );
        if !force
            && surrounding == self.ime.surrounding
            && rect == self.ime_cursor_rect
            && content == self.ime.content
        {
            return;
        }
        if force || content != self.ime.content {
            match content {
                Content::Password => text_input.set_content_type(
                    ContentHint::HiddenText | ContentHint::SensitiveData,
                    ContentPurpose::Password,
                ),
                Content::Terminal => {
                    text_input.set_content_type(ContentHint::None, ContentPurpose::Terminal)
                }
            }
        }
        let cursor = surrounding.cursor as i32;
        text_input.set_surrounding_text(surrounding.text.clone(), cursor, cursor);
        let cause = if std::mem::take(&mut self.ime_caused_change) {
            ChangeCause::InputMethod
        } else {
            ChangeCause::Other
        };
        text_input.set_text_change_cause(cause);
        text_input.set_cursor_rectangle(rect.0, rect.1, rect.2, rect.3);
        text_input.commit();
        self.ime.surrounding = surrounding;
        self.ime_cursor_rect = rect;
        self.ime.content = content;
    }
}

impl Shared {
    /// Whether the compositor said it can blur behind windows.
    fn can_blur(&self) -> bool {
        self.background_effect
            .capabilities()
            .is_some_and(|c| c.contains(EffectCapability::Blur))
    }

    /// `event` as the input encoder takes it, with its `base` and `latin`
    /// symbols.
    fn key_for<'a>(
        &self,
        event: &'a KeyEvent,
        base: Option<Keysym>,
        latin: Option<Keysym>,
        action: KeyAction,
    ) -> Key<'a> {
        Key {
            keysym: event.keysym,
            us: self.us_key(event.raw_code),
            base,
            latin,
            text: event.utf8.as_deref(),
            action,
        }
    }

    /// The symbol `raw_code` produces without modifiers, in the active layout.
    fn base_keysym(&self, raw_code: u32) -> Option<Keysym> {
        let keymap = self.keymap.as_ref()?;
        // Wayland key codes are evdev codes; xkb's are offset by 8.
        let code = xkb::Keycode::new(raw_code + 8);
        keymap
            .key_get_syms_by_level(code, self.layout, 0)
            .first()
            .copied()
    }

    /// What `raw_code` types on a US layout without modifiers, from the
    /// name the keymap gives the key.
    fn us_key(&self, raw_code: u32) -> Option<char> {
        let keymap = self.keymap.as_ref()?;
        let code = xkb::Keycode::new(raw_code + 8);
        keymap.key_get_name(code).and_then(input::us_key)
    }

    /// The Latin letter `raw_code` produces without modifiers in the first
    /// layout that has one there, when the active layout's symbol isn't
    /// ASCII (`None` when it is, or no layout has one).
    fn latin_keysym(&self, raw_code: u32) -> Option<Keysym> {
        let keymap = self.keymap.as_ref()?;
        let code = xkb::Keycode::new(raw_code + 8);
        let latin = |layout: u32| {
            let syms = keymap.key_get_syms_by_level(code, layout, 0);
            syms.first()
                .copied()
                .filter(|sym| sym.key_char().is_some_and(|c| c.is_ascii_alphabetic()))
        };
        if latin(self.layout).is_some() {
            return None;
        }
        (0..keymap.num_layouts()).find_map(latin)
    }

    /// Shows a notification for `window`, titled `title`.
    fn send_notification(&mut self, window: WindowId, title: &str, notification: &Notification) {
        let Some((bus, _)) = &mut self.bus else {
            return;
        };
        let app_id = &self.config.window.app_id;
        if let Err(e) = bus.notify(window.0, app_id, title, notification) {
            log::warn!("cannot show a notification: {e}");
            self.disconnect_bus();
            return;
        }
        self.watch_bus_writes();
        self.arm_expiry();
    }

    /// Closes the notification `window` asked for with the identifier `id`.
    fn close_notification(&mut self, window: WindowId, id: &str) {
        self.notifier
            .queued
            .retain(|(w, _, n)| *w != window || n.id.as_deref() != Some(id));
        let Some((bus, _)) = &mut self.bus else {
            return;
        };
        if let Err(e) = bus.close(window.0, id) {
            log::warn!("cannot close a notification: {e}");
            self.disconnect_bus();
            return;
        }
        self.watch_bus_writes();
    }

    /// The identifiers of the notifications `window` asked for that are
    /// still shown, or waiting to be.
    fn alive_notifications(&self, window: WindowId) -> Vec<String> {
        let mut ids = self
            .bus
            .as_ref()
            .map(|(bus, _)| bus.alive(window.0))
            .unwrap_or_default();
        for (w, _, n) in &self.notifier.queued {
            if *w == window
                && let Some(id) = &n.id
                && !ids.contains(id)
            {
                ids.push(id.clone());
            }
        }
        ids
    }

    /// Makes sure a timer closes the next notification whose time runs out.
    fn arm_expiry(&mut self) {
        let next = self.bus.as_ref().and_then(|(bus, _)| bus.next_expiry());
        if self.notifier.expiry.map(|(_, at)| at) == next {
            return;
        }
        if let Some((token, _)) = self.notifier.expiry.take() {
            self.loop_handle.remove(token);
        }
        let Some(at) = next else {
            return;
        };
        let inserted = self
            .loop_handle
            .insert_source(Timer::from_deadline(at), |_, _, app| {
                let shared = &mut app.shared;
                shared.notifier.expiry = None;
                shared.expire_notifications();
                TimeoutAction::Drop
            });
        match inserted {
            Ok(token) => self.notifier.expiry = Some((token, at)),
            // The daemon closes them too, as told.
            Err(e) => log::warn!("cannot start the notification timer: {e}"),
        }
    }

    fn expire_notifications(&mut self) {
        let Some((bus, _)) = &mut self.bus else {
            return;
        };
        if let Err(e) = bus.expire(Instant::now()) {
            log::warn!("cannot close a notification: {e}");
            self.disconnect_bus();
            return;
        }
        self.watch_bus_writes();
        self.arm_expiry();
    }

    /// Makes sure messages the bus couldn't take yet get written when it can.
    fn watch_bus_writes(&mut self) {
        let Some((bus, _)) = &self.bus else {
            return;
        };
        if !bus.has_outgoing() || self.notifier.write_queued {
            return;
        }
        let Ok(socket) = bus.socket() else {
            return;
        };
        let source = Generic::new(socket, Interest::WRITE, Mode::Level);
        let inserted = self.loop_handle.insert_source(source, |_, _, app| {
            let shared = &mut app.shared;
            let Some((bus, _)) = &mut shared.bus else {
                shared.notifier.write_queued = false;
                return Ok(PostAction::Remove);
            };
            if let Err(e) = bus.flush() {
                log::info!("lost the session bus: {e}");
                shared.disconnect_bus();
                shared.notifier.write_queued = false;
                return Ok(PostAction::Remove);
            }
            if bus.has_outgoing() {
                return Ok(PostAction::Continue);
            }
            shared.notifier.write_queued = false;
            Ok(PostAction::Remove)
        });
        self.notifier.write_queued = inserted.is_ok();
    }

    /// Starts connecting to the session bus on another thread, as it may
    /// take seconds. Returns whether a connection is on its way.
    fn connect_bus(&mut self) -> bool {
        if self.notifier.connecting {
            return true;
        }
        if self.notifier.retry_at.is_some_and(|at| Instant::now() < at) {
            return false;
        }
        let (sender, receiver) = channel::channel();
        // The source goes away by itself once the thread drops the sender.
        // A thread that dies (panics) without a result closes it: that
        // counts as failing to connect, or no notification would be shown
        // again.
        let mut answered = false;
        let inserted = self
            .loop_handle
            .insert_source(receiver, move |event, _, app| match event {
                channel::Event::Msg(result) => {
                    answered = true;
                    app.shared.bus_connected(result);
                }
                channel::Event::Closed if !answered => {
                    let e = io::Error::other("the connecting thread died");
                    app.shared.bus_connected(Err(e));
                }
                channel::Event::Closed => {}
            });
        if let Err(e) = inserted {
            log::warn!("cannot watch the session bus connection: {e}");
            return false;
        }
        let spawned = std::thread::Builder::new()
            .name("session-bus".into())
            .spawn(move || {
                // The window may be gone by now, and that's fine.
                let _ = sender.send(Bus::connect());
            });
        if let Err(e) = spawned {
            log::warn!("cannot connect to the session bus: {e}");
            self.notifier.retry_at = Some(Instant::now() + BUS_RETRY);
            return false;
        }
        self.notifier.connecting = true;
        true
    }

    /// The thread from `connect_bus` is done.
    fn bus_connected(&mut self, result: io::Result<Bus>) {
        self.notifier.connecting = false;
        let queued = std::mem::take(&mut self.notifier.queued);
        let registered = result.and_then(|bus| {
            let socket = bus.socket()?;
            let source = Generic::new(socket, Interest::READ, Mode::Level);
            let token = self
                .loop_handle
                .insert_source(source, |_, _, app| {
                    app.read_bus();
                    Ok(PostAction::Continue)
                })
                .map_err(|e| io::Error::other(e.to_string()))?;
            Ok((bus, token))
        });
        match registered {
            Ok(bus) => {
                self.notifier.retry_at = None;
                self.bus = Some(bus);
                self.watch_bus_writes();
                for (window, title, notification) in queued {
                    self.send_notification(window, &title, &notification);
                }
            }
            Err(e) => {
                log::warn!("cannot connect to the session bus for notifications: {e}");
                self.notifier.retry_at = Some(Instant::now() + BUS_RETRY);
            }
        }
    }

    fn disconnect_bus(&mut self) {
        if let Some((_, token)) = self.bus.take() {
            self.loop_handle.remove(token);
        }
        // The notifications it tracked are forgotten with it.
        if let Some((token, _)) = self.notifier.expiry.take() {
            self.loop_handle.remove(token);
        }
    }
}

impl App {
    fn window_mut(&mut self, id: WindowId) -> Option<&mut TermWindow> {
        self.windows.iter_mut().find(|w| w.id == id)
    }

    /// A window and the shared state, to call the window's methods with.
    fn split(&mut self, id: WindowId) -> Option<(&mut Shared, &mut TermWindow)> {
        let window = self.windows.iter_mut().find(|w| w.id == id)?;
        Some((&mut self.shared, window))
    }

    /// The window of a surface and the shared state.
    fn split_by_surface(&mut self, surface: &WlSurface) -> Option<(&mut Shared, &mut TermWindow)> {
        let window = self
            .windows
            .iter_mut()
            .find(|w| w.window.wl_surface() == surface)?;
        Some((&mut self.shared, window))
    }

    /// The window whose decorations frame has `surface`, and the shared state.
    fn split_by_frame_surface(
        &mut self,
        surface: &WlSurface,
    ) -> Option<(&mut Shared, &mut TermWindow)> {
        let parent = surface.data::<SurfaceData<()>>()?.parent_surface()?;
        self.split_by_surface(parent)
            .filter(|(_, window)| window.frame.is_some())
    }

    /// The window with keyboard focus and the shared state.
    fn split_focused(&mut self) -> Option<(&mut Shared, &mut TermWindow)> {
        let id = self.shared.keyboard_focus?;
        self.split(id)
    }

    /// Opens a window running `spawn`'s command, or the shell.
    fn open_window(&mut self, spawn: Spawn) -> Result<WindowId, Box<dyn Error>> {
        let shared = &mut self.shared;
        let id = WindowId(shared.next_window);
        let mut window = TermWindow::open(shared, id, spawn)?;
        shared.next_window = shared.next_window.wrapping_add(1);
        // Windows open when the compositor said it can blur got their blur
        // then; later ones ask now.
        if shared.config.window.blur && shared.can_blur() {
            window.enable_blur(shared);
        }
        self.windows.push(window);
        Ok(id)
    }

    /// Takes the output of the windows it streams into, and returns
    /// whether any does, for the loop not to sleep.
    fn take_streams(&mut self) -> bool {
        let mut streaming = false;
        for window in &mut self.windows {
            if window.pty_reader.streaming() {
                window.read_pty(&mut self.shared);
                streaming = true;
            }
        }
        streaming
    }

    /// Carries out what windows asked for, and closes the windows that are
    /// done.
    fn after_dispatch(&mut self) {
        for request in std::mem::take(&mut self.shared.requests) {
            match request {
                Request::ReloadConfig => self.reload_config(),
                Request::NewWindow(spawn) => {
                    if let Err(e) = self.open_window(spawn) {
                        log::warn!("cannot open a new window: {e}");
                    }
                }
            }
        }
        while let Some(i) = self.windows.iter().position(|w| w.exit) {
            let mut window = self.windows.remove(i);
            if self.windows.is_empty() {
                let status = window.child_status();
                if let Some(status) = status {
                    log::info!("child exited: {status}");
                }
                self.exit_code = status.map_or(0, exit_code);
            }
            self.close(window);
        }
    }

    /// Takes down a window that was removed from the list.
    fn close(&mut self, mut window: TermWindow) {
        let shared = &mut self.shared;
        if shared.keyboard_focus == Some(window.id) {
            shared.keyboard_focus = None;
        }
        if shared.ime_focus == Some(window.id) {
            shared.ime_focus = None;
            // No leave event may come for a destroyed surface.
            if let Some(text_input) = &shared.text_input {
                text_input.disable();
                text_input.commit();
            }
        }
        // The writer holds a copy of the pty's descriptor, which must close,
        // as does the pty reader, dropped with the window.
        for token in [window.pty_source.take(), window.pty_writer.take()]
            .into_iter()
            .flatten()
        {
            shared.loop_handle.remove(token);
        }
        if let Some(blur) = window.blur.take() {
            blur.destroy();
        }
        if let Some(viewport) = window.viewport.take() {
            viewport.destroy();
        }
        if let Some(fractional_scale) = window.fractional_scale.take() {
            fractional_scale.destroy();
        }
    }

    /// Opens the windows other jottys hand over to this one.
    fn serve(&mut self, server: &Server) {
        let listener = match server.listener() {
            Ok(listener) => listener,
            Err(e) => return log::warn!("cannot serve other jottys: {e}"),
        };
        let source = Generic::new(listener, Interest::READ, Mode::Level);
        let inserted = self
            .shared
            .loop_handle
            .insert_source(source, |_, listener, app| {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => app.accept_client(stream),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            // Such as EMFILE. The connection waits in the
                            // backlog, which keeps the socket readable:
                            // trying again at once would spin.
                            log::warn!("cannot accept a jotty: {e}");
                            app.retry_accepting();
                            return Ok(PostAction::Disable);
                        }
                    }
                }
                Ok(PostAction::Continue)
            });
        match inserted {
            Ok(token) => self.shared.server_source = Some(token),
            Err(e) => log::warn!("cannot serve other jottys: {e}"),
        }
    }

    /// Accepts other jottys again after `ACCEPT_RETRY`.
    fn retry_accepting(&self) {
        let enable = |shared: &Shared| {
            if let Some(token) = shared.server_source
                && let Err(e) = shared.loop_handle.enable(&token)
            {
                log::warn!("cannot serve other jottys: {e}");
            }
        };
        let timer = Timer::from_duration(ACCEPT_RETRY);
        let inserted = self
            .shared
            .loop_handle
            .insert_source(timer, move |_, _, app| {
                enable(&app.shared);
                TimeoutAction::Drop
            });
        if let Err(e) = inserted {
            // Better to try again at once than to stop serving for good.
            log::warn!("cannot wait to accept other jottys: {e}");
            enable(&self.shared);
        }
    }

    /// Reads the window a jotty asks for, opens it and answers.
    fn accept_client(&mut self, stream: std::os::unix::net::UnixStream) {
        let watched = Client::new(stream).and_then(|client| Ok((client.socket()?, client)));
        let (socket, mut client) = match watched {
            Ok(watched) => watched,
            Err(e) => return log::warn!("cannot read from a jotty: {e}"),
        };
        let source = Generic::new(socket, Interest::READ, Mode::Level);
        let inserted = self
            .shared
            .loop_handle
            .insert_source(source, move |_, _, app| {
                let reply = match client.read() {
                    Ok(Received::Incomplete) => return Ok(PostAction::Continue),
                    Ok(Received::Request(request)) => app.open_requested(request),
                    Ok(Received::Invalid(DecodeError::Version(_))) => Reply::VersionMismatch,
                    Ok(Received::Invalid(e)) => {
                        log::warn!("a jotty sent a bad request: {e}");
                        Reply::Failed(e.to_string())
                    }
                    Err(e) => {
                        log::debug!("a jotty went away before asking for a window: {e}");
                        return Ok(PostAction::Remove);
                    }
                };
                if let Err(e) = client.reply(&reply) {
                    log::debug!("cannot answer a jotty: {e}");
                }
                Ok(PostAction::Remove)
            });
        let token = match inserted {
            Ok(token) => token,
            Err(e) => return log::warn!("cannot read from a jotty: {e}"),
        };
        // A client that never finishes its request mustn't hold a
        // descriptor forever. Removing a source that is already gone does
        // nothing: tokens are never reused.
        let timer = Timer::from_duration(CLIENT_TIMEOUT);
        let inserted = self
            .shared
            .loop_handle
            .insert_source(timer, move |_, _, app| {
                app.shared.loop_handle.remove(token);
                TimeoutAction::Drop
            });
        if let Err(e) = inserted {
            log::warn!("cannot time out a jotty: {e}");
            self.shared.loop_handle.remove(token);
        }
    }

    /// Opens the window another jotty asked for, with its directory and
    /// environment.
    fn open_requested(&mut self, request: instance::Request) -> Reply {
        let activation_token = request
            .env
            .iter()
            .find(|(name, _)| name == "XDG_ACTIVATION_TOKEN")
            .and_then(|(_, token)| token.to_str())
            // A NUL can't be sent to the compositor.
            .filter(|token| !token.is_empty() && !token.contains('\0'))
            .map(String::from);
        let spawn = Spawn {
            command: request.command,
            cwd: Some(request.cwd),
            env: Some(request.env),
            activation_token,
            app_id: request.app_id,
            title: request.title,
            temp_file: None,
        };
        match self.open_window(spawn) {
            Ok(_) => Reply::Opened,
            Err(e) => {
                log::warn!("cannot open the window a jotty asked for: {e}");
                Reply::Failed(e.to_string())
            }
        }
    }

    /// Hands a key to the window with keyboard focus.
    fn key(&mut self, event: KeyEvent, action: KeyAction) {
        if let Some((shared, window)) = self.split_focused() {
            window.handle_key(shared, event, action);
        }
    }

    /// Reloads the config when its file or the overrides change, or on
    /// SIGUSR1.
    fn watch_config(&mut self) {
        let path = self
            .shared
            .config_path
            .clone()
            .or_else(crate::config::default_path);
        let overrides = crate::config::overrides_path();
        // Created up front: inotify can't watch a directory that doesn't
        // exist yet, and a config file written later, or `jotty config`,
        // would otherwise go unnoticed until the next window.
        for path in path.into_iter().chain(overrides) {
            if let Some(dir) = path.parent()
                && let Err(e) = std::fs::create_dir_all(dir)
            {
                log::info!("cannot create {}: {e}", dir.display());
            }
            self.watch_config_file(path);
        }
        match watch::sigusr1() {
            Ok(file) => {
                let source = Generic::new(file, Interest::READ, Mode::Level);
                let inserted = self
                    .shared
                    .loop_handle
                    .insert_source(source, |_, file, app| {
                        // SAFETY: the file is only read, never closed or replaced.
                        watch::drain(unsafe { file.get_mut() });
                        app.reload_config();
                        Ok(PostAction::Continue)
                    });
                if let Err(e) = inserted {
                    log::warn!("cannot handle SIGUSR1: {e}");
                }
            }
            Err(e) => log::warn!("cannot handle SIGUSR1: {e}"),
        }
    }

    /// Schedules a reload whenever the file at `path` changes.
    fn watch_config_file(&mut self, path: PathBuf) {
        if let Some(name) = path.file_name().map(|n| n.to_owned()) {
            match watch::watch_file(&path) {
                Ok(file) => {
                    let source = Generic::new(file, Interest::READ, Mode::Level);
                    let inserted =
                        self.shared
                            .loop_handle
                            .insert_source(source, move |_, file, app| {
                                // SAFETY: the file is only read, never closed or replaced.
                                if watch::changed(unsafe { file.get_mut() }, &name) {
                                    app.schedule_reload();
                                }
                                Ok(PostAction::Continue)
                            });
                    if let Err(e) = inserted {
                        log::warn!("cannot watch the config file: {e}");
                    }
                }
                // Typically: no config directory yet.
                Err(e) => log::info!("not watching {} for changes: {e}", path.display()),
            }
        }
    }

    /// Reloads shortly, once the burst of changes from saving a file is over.
    fn schedule_reload(&mut self) {
        if std::mem::replace(&mut self.shared.reload_pending, true) {
            return;
        }
        let timer = Timer::from_duration(Duration::from_millis(100));
        let inserted = self.shared.loop_handle.insert_source(timer, |_, _, app| {
            app.shared.reload_pending = false;
            app.reload_config();
            TimeoutAction::Drop
        });
        if let Err(e) = inserted {
            log::warn!("cannot schedule a config reload: {e}");
            self.shared.reload_pending = false;
        }
    }

    /// Reads the config file again and applies what can change in running
    /// windows. An invalid file is reported and the current config kept.
    fn reload_config(&mut self) {
        let shared = &mut self.shared;
        let mut new = match Config::load(shared.config_path.as_deref()) {
            Ok(config) => config,
            Err(e) => return log::error!("{e}; keeping the current configuration"),
        };
        if new == *shared.config {
            return;
        }
        log::info!("reloading the configuration");
        let old = Rc::clone(&shared.config);

        for (changed, what) in [
            (old.terminal.shell != new.terminal.shell, "terminal.shell"),
            (old.terminal.term != new.terminal.term, "terminal.term"),
            (
                old.terminal.scrollback != new.terminal.scrollback,
                "terminal.scrollback",
            ),
            (
                old.window.renderer != new.window.renderer,
                "window.renderer",
            ),
            (
                (old.window.columns, old.window.lines) != (new.window.columns, new.window.lines),
                "window.columns and window.lines",
            ),
            (
                old.window.startup_mode != new.window.startup_mode,
                "window.startup_mode",
            ),
            (
                (&old.window.title, &old.window.app_id) != (&new.window.title, &new.window.app_id),
                "window.title and window.app_id",
            ),
        ] {
            if changed {
                log::info!("{what} applies to new windows");
            }
        }
        if old.window.single_instance != new.window.single_instance {
            log::info!("window.single_instance applies when jotty starts");
        }

        // Every window's fonts first: a family that can't be loaded leaves
        // all of them as they are.
        let mut fonts: Vec<Option<Fonts>> = Vec::new();
        let (o, n) = (&old.font, &new.font);
        if (&o.family, &o.fallback, o.ligatures) != (&n.family, &n.fallback, n.ligatures) {
            let loaded: Result<Vec<Fonts>, _> = self
                .windows
                .iter()
                .map(|w| {
                    let px = font::points_to_px(w.font_points, w.scale as f32);
                    Fonts::try_new(&new.font.family, &new.font.fallback, px, new.font.ligatures)
                })
                .collect();
            match loaded {
                Ok(loaded) => fonts = loaded.into_iter().map(Some).collect(),
                Err(e) => {
                    log::error!("{e}; keeping the current font");
                    // So that saving the file again tries again.
                    new.font.family = old.font.family.clone();
                    new.font.fallback = old.font.fallback.clone();
                    new.font.ligatures = old.font.ligatures;
                }
            }
        }
        if (&old.url, &old.files) != (&new.url, &new.files) {
            // `Config::load` has already checked that the detector builds.
            shared.links = links_detector(&new);
        }
        if old.hints != new.hints {
            shared.hint_patterns = hint_patterns(&new);
        }
        let new = Rc::new(new);
        shared.config = Rc::clone(&new);
        fonts.resize_with(self.windows.len(), || None);
        for (window, fonts) in self.windows.iter_mut().zip(fonts) {
            window.apply_config(&shared.compositor, &old, &new, fonts);
        }
        if new.window.blur && !old.window.blur {
            self.update_capabilities();
        }
    }

    fn read_bus(&mut self) {
        let Some((bus, _)) = &mut self.shared.bus else {
            return;
        };
        let events = match bus.read() {
            Ok(events) => events,
            Err(e) => {
                // Connected again on the next notification.
                log::info!("lost the session bus: {e}");
                self.shared.disconnect_bus();
                return;
            }
        };
        for event in events {
            match event {
                notify::Event::Activate { tag, token } => {
                    let Some((shared, window)) = self.split(WindowId(tag)) else {
                        continue;
                    };
                    match token {
                        Some(token) => {
                            if let Some(activation) = &shared.activation {
                                activation.activate::<App>(window.window.wl_surface(), token);
                            }
                        }
                        // A daemon without activation tokens: only urgency
                        // is possible.
                        None => window.request_attention(shared),
                    }
                }
                // OSC 99 reports; a notification without an identifier is
                // reported as `i=0`.
                notify::Event::Clicked { tag, id, button } => {
                    let id = id.as_deref().unwrap_or("0");
                    let button = button.map(|b| b.to_string()).unwrap_or_default();
                    self.report_notification(tag, &format!("i={id};{button}"));
                }
                notify::Event::Closed { tag, id } => {
                    let id = id.as_deref().unwrap_or("0");
                    self.report_notification(tag, &format!("i={id}:p=close;"));
                }
            }
        }
        // Replies may have sent updates and closes, or changed which
        // notification closes next.
        self.shared.watch_bus_writes();
        self.shared.arm_expiry();
    }

    /// Sends an OSC 99 report to the program of the window `tag` names.
    fn report_notification(&mut self, tag: u32, report: &str) {
        let Some(window) = self.window_mut(WindowId(tag)) else {
            return;
        };
        let reply = format!("\x1b]99;{report}\x1b\\");
        let written = window.pty.write_response(reply.as_bytes());
        window.finish_send(written);
    }

    fn text_input_event(&mut self, text_input: &ZwpTextInputV3, event: zwp_text_input_v3::Event) {
        use zwp_text_input_v3::Event;
        let target = match &event {
            Event::Enter { surface } => {
                let Some((shared, window)) = self.split_by_surface(surface) else {
                    return;
                };
                shared.ime_focus = Some(window.id);
                window.text_input = Some(text_input.clone());
                window.id
            }
            Event::Leave { .. } => match self.shared.ime_focus.take() {
                Some(id) => id,
                None => return,
            },
            _ => match self.shared.ime_focus {
                Some(id) => id,
                None => return,
            },
        };
        if let Some((shared, window)) = self.split(target) {
            window.text_input_event(shared, text_input, event);
        }
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &WlSurface,
        factor: i32,
    ) {
        // wp-fractional-scale reports the exact scale instead.
        if let Some((_, window)) = self.split_by_surface(surface)
            && window.viewport.is_none()
        {
            window.set_scale(f64::from(factor.max(1)));
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, _: u32) {
        let Some((_, window)) = self.split_by_surface(surface) else {
            return;
        };
        window.frame_pending = false;
        window.step_glide();
        if window.dirty {
            window.request_redraw();
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.shared.output_state
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window) {
        if let Some((_, window)) = self.split_by_surface(window.wl_surface()) {
            window.request_close();
        }
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        window: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        let Some((shared, window)) = self.split_by_surface(window.wl_surface()) else {
            return;
        };
        let size_before = window.size;
        window.suspended = configure.state.contains(WindowState::SUSPENDED);
        let (width, height) = window.decorate(shared, &configure);
        if let Some(w) = width {
            window.size.0 = w.get();
        }
        if let Some(h) = height {
            window.size.1 = h.get();
        }
        window.set_window_geometry();
        let unchanged = window.configured && window.size == size_before;
        window.configured = true;
        // Focus and state changes are configures too, with the same size.
        if unchanged {
            window.request_redraw();
        } else {
            window.apply_size();
        }
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.shared.seat_state
    }

    fn new_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: WlSeat) {
        let shared = &mut self.shared;
        // Created before the window gets focus, so the compositor's focus
        // change reaches it as an `enter` event.
        if let (None, Some(manager)) = (&shared.text_input, &shared.text_input_manager) {
            shared.text_input = Some(manager.get_text_input(&seat, qh, TextInputData));
        }
    }

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: WlSeat,
        capability: Capability,
    ) {
        let shared = &mut self.shared;
        match capability {
            Capability::Keyboard if shared.keyboard.is_none() => {
                shared.bind_keyboard(&seat);
                if let (None, Some(manager)) = (&shared.data_device, &shared.data_device_manager) {
                    shared.data_device = Some(manager.get_data_device(qh, &seat));
                }
                if let (None, Some(manager)) =
                    (&shared.primary_device, &shared.primary_selection_manager)
                {
                    shared.primary_device = Some(manager.get_selection_device(qh, &seat));
                }
            }
            Capability::Pointer if shared.pointer.is_none() => {
                let surface = shared.compositor.create_surface(qh);
                let pointer = shared.seat_state.get_pointer_with_theme::<_, ()>(
                    qh,
                    &seat,
                    shared.shm.wl_shm(),
                    surface,
                    ThemeSpec::default(),
                );
                match pointer {
                    Ok(pointer) => shared.pointer = Some(pointer),
                    Err(e) => log::warn!("cannot use pointer: {e}"),
                }
            }
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Keyboard => {
                if let Some(keyboard) = self.shared.keyboard.take() {
                    keyboard.release();
                }
                // No leave event comes for a keyboard that went away.
                if let Some((shared, window)) = self.split_focused() {
                    window.lose_keyboard(shared);
                }
                let shared = &mut self.shared;
                shared.keyboard_focus = None;
                shared.modifiers = Modifiers::default();
                shared.sent_keys.clear();
            }
            Capability::Pointer => {
                if let Some(pointer) = self.shared.pointer.take() {
                    pointer.pointer().release();
                }
            }
            _ => {}
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        surface: &WlSurface,
        serial: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        let Some((shared, window)) = self.split_by_surface(surface) else {
            return;
        };
        shared.keyboard_focus = Some(window.id);
        shared.last_serial = serial;
        window.focused = true;
        window.ever_focused = true;
        window.restart_blink();
        window.update_blink();
        window.attention_requested = false;
        // Not if a reload turned `terminal.osc52` off while it waited.
        if let Some(write) = window.pending_clipboard_write.take()
            && window.config.terminal.osc52
        {
            window.write_clipboard(shared, write);
        }
        if window.term.screen().modes.focus_events {
            window.send(b"\x1b[I");
        }
        window.request_redraw();
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        surface: &WlSurface,
        _: u32,
    ) {
        if let Some((shared, window)) = self.split_by_surface(surface) {
            window.lose_keyboard(shared);
        }
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        if !self.shared.is_current_keyboard(keyboard) {
            return;
        }
        self.shared.last_serial = serial;
        self.key(event, KeyAction::Press);
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        if !self.shared.is_current_keyboard(keyboard) {
            return;
        }
        self.key(event, KeyAction::Repeat);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        if !self.shared.is_current_keyboard(keyboard) {
            return;
        }
        if let Some((shared, window)) = self.split_focused() {
            window.release(shared, event);
        }
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        layout: u32,
    ) {
        if !self.shared.is_current_keyboard(keyboard) {
            return;
        }
        let shared = &mut self.shared;
        shared.modifiers = modifiers;
        shared.layout = layout;
        // Ctrl shows links in the window under the pointer.
        for window in &mut self.windows {
            window.update_hovered_link(shared);
        }
    }

    fn update_keymap(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        keymap: Keymap<'_>,
    ) {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        self.shared.keymap = xkb::Keymap::new_from_string(
            &context,
            keymap.as_string(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
        if self.shared.keymap.is_none() {
            log::warn!("cannot compile the keymap; key bindings match shifted symbols only");
        }
    }
}

/// A Ctrl+press that may become a drag; see [`TermWindow::ctrl_press`].
struct CtrlPress {
    /// The link to open on release.
    link: Option<Link>,
    serial: u32,
    position: (f64, f64),
}

/// How many files can be marked in a window at once, so that sweeping
/// over a long history doesn't stall the window.
const MAX_FILE_MARKS: usize = 1000;

/// How far, in logical pixels, the pointer moves before a press is a drag.
const DRAG_THRESHOLD: f64 = 4.0;

/// Where the icon of a drag sits from the pointer's hotspot, and the room
/// around its text, in logical pixels.
const DRAG_ICON_OFFSET: (i32, i32) = (14, 14);
const DRAG_ICON_PADDING: f64 = 6.0;

/// How many columns of a name a drag icon shows.
const DRAG_LABEL_COLUMNS: usize = 40;

/// A file or directory being dragged out.
struct DragOut {
    source: DragSource,
    paths: Vec<PathBuf>,
    /// The window it started in.
    window: WindowId,
    /// The window's marks are dragged, which a drop clears.
    marks: bool,
    /// Only kept until the drag ends, which destroys it.
    _icon: DragIcon,
}

/// The surface following the pointer during a drag, and what it shows
/// (`None` if it couldn't be drawn).
struct DragIcon {
    surface: WlSurface,
    viewport: Option<WpViewport>,
    buffer: Option<(Buffer, SlotPool)>,
}

impl Drop for DragIcon {
    fn drop(&mut self) {
        if let Some(viewport) = &self.viewport {
            viewport.destroy();
        }
        self.surface.destroy();
    }
}

/// What a drag icon says for `path`: its last component, with a `/` for
/// a directory, cut to [`DRAG_LABEL_COLUMNS`] columns. Control characters
/// show as `?`.
fn drag_label(path: &Path, is_dir: bool) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    let mut name: String = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    if is_dir && !name.ends_with('/') {
        name.push('/');
    }
    // As the label draws them: every cluster takes at least a cell.
    let width = |g: &str| g.width().max(1);
    if name.graphemes(true).map(width).sum::<usize>() <= DRAG_LABEL_COLUMNS {
        return name;
    }
    let mut cut = String::new();
    let mut columns = 0;
    for grapheme in name.graphemes(true) {
        columns += width(grapheme);
        if columns > DRAG_LABEL_COLUMNS - 1 {
            break;
        }
        cut.push_str(grapheme);
    }
    cut.push('…');
    cut
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if let Some((shared, window)) = self.split_by_surface(&event.surface) {
                window.pointer_event(shared, conn, event);
            } else if let Some((shared, window)) = self.split_by_frame_surface(&event.surface) {
                window.frame_pointer_event(shared, conn, event);
            }
        }
    }
}

impl TermWindow {
    fn pointer_event(&mut self, shared: &mut Shared, conn: &Connection, event: &PointerEvent) {
        self.pointer_pos = event.position;
        match &event.kind {
            PointerEventKind::Motion { time }
            | PointerEventKind::Press { time, .. }
            | PointerEventKind::Release { time, .. } => self.detail.time = *time,
            // The event that only names the source has no time.
            PointerEventKind::Axis { time, .. } if *time != 0 => self.detail.time = *time,
            _ => {}
        }
        if !self.detailed_mouse() {
            self.detail.inside = false;
        }
        // Any pointer event shows a pointer that typing hid. Entering sets
        // the shape below, and leaving hands the pointer to another surface.
        if std::mem::take(&mut self.pointer_hidden)
            && !matches!(
                event.kind,
                PointerEventKind::Enter { .. } | PointerEventKind::Leave { .. }
            )
            && let Some(pointer) = &shared.pointer
            && let Err(e) = pointer.set_cursor(conn, self.text_cursor())
        {
            log::debug!("cannot set cursor: {e}");
        }
        if matches!(event.kind, PointerEventKind::Motion { .. }) {
            if shared.modifiers.ctrl || self.hovered_link.is_some() {
                // Motion within a cell can't change the link under it.
                let cell = self.point_at(event.position);
                if self.hover_cell != Some(cell) {
                    self.hover_cell = Some(cell);
                    self.update_hovered_link(shared);
                }
            } else {
                // Not tracked: the cell it was in tells nothing once Ctrl
                // is pressed again.
                self.hover_cell = None;
            }
        }
        match &event.kind {
            PointerEventKind::Enter { .. } => {
                self.pointer_inside = true;
                if let Some(pointer) = &shared.pointer
                    && let Err(e) = pointer.set_cursor(conn, CursorIcon::Text)
                {
                    log::debug!("cannot set cursor: {e}");
                }
                self.update_hovered_link(shared);
            }
            PointerEventKind::Leave { .. } => {
                self.pointer_inside = false;
                // Leaving with a button held means the compositor took the
                // grab, so the release won't come: report it now.
                if self.detail.inside {
                    while let Some(button) = self.held_buttons.pop() {
                        let count = self.detail.count(button);
                        let release = DetailedKind::Release {
                            button: button.number(),
                            count,
                        };
                        self.send_detailed(shared, release, None);
                    }
                    self.detail.inside = false;
                    self.send_detailed(shared, DetailedKind::Leave, None);
                }
                self.update_hovered_link(shared);
            }
            PointerEventKind::Motion { .. } if self.mark_sweep.is_some() => {
                self.extend_selection_to(event.position);
            }
            PointerEventKind::Motion { .. } if self.ctrl_press.is_some() => {
                let press = self
                    .ctrl_press
                    .as_ref()
                    .expect("checked by the match guard");
                let (dx, dy) = (
                    event.position.0 - press.position.0,
                    event.position.1 - press.position.1,
                );
                // The file system is only looked at once the press becomes
                // a drag: it may be slow (a network mount).
                if dx.hypot(dy) >= DRAG_THRESHOLD {
                    let press = self.ctrl_press.take().expect("checked by the match guard");
                    let point = self.point_at(press.position);
                    self.drag_from(shared, point, press.serial, Lookup::Gather);
                }
            }
            // A drag that started as a selection stays one, even if
            // Shift goes up on the way.
            PointerEventKind::Motion { .. } if self.selecting => {
                self.extend_selection_to(event.position);
            }
            PointerEventKind::Motion { .. } if self.reporting_mouse(shared) => {
                let held = self.held_buttons.last().copied();
                self.report_mouse(shared, MouseAction::Motion(held), event.position);
            }
            // The dialog is in front of everything that takes clicks.
            PointerEventKind::Press { serial, .. } if self.close_dialog.is_some() => {
                shared.last_serial = *serial;
            }
            PointerEventKind::Axis { .. } if self.close_dialog.is_some() => {}
            PointerEventKind::Press { button, serial, .. }
                if self.reporting_mouse(shared) && mouse_button(*button).is_some() =>
            {
                shared.last_serial = *serial;
                let button = mouse_button(*button).expect("checked by the match guard");
                self.held_buttons.retain(|&held| held != button);
                self.held_buttons.push(button);
                self.mouse_cell = None;
                self.report_mouse(shared, MouseAction::Press(button), event.position);
            }
            // A release always follows a reported press, even if Shift
            // went down in between.
            PointerEventKind::Release { button, .. }
                if mouse_button(*button).is_some_and(|b| self.held_buttons.contains(&b)) =>
            {
                self.held_buttons
                    .retain(|&held| Some(held) != mouse_button(*button));
                self.mouse_cell = None;
                self.report_mouse(
                    shared,
                    MouseAction::Release(
                        mouse_button(*button).expect("checked by the match guard"),
                    ),
                    event.position,
                );
            }
            PointerEventKind::Axis {
                vertical,
                horizontal,
                source,
                ..
            } => {
                if let Some(source) = source {
                    self.detail.source = Some(match source {
                        AxisSource::Wheel => 1,
                        AxisSource::Finger => 2,
                        AxisSource::Continuous => 3,
                        AxisSource::WheelTilt => 4,
                        _ => 0,
                    });
                }
                self.wheel(shared, vertical, horizontal, event.position);
            }
            PointerEventKind::Press {
                button: BTN_LEFT,
                serial,
                time,
            } if self.hovered_link.is_some() => {
                shared.last_serial = *serial;
                // A double click opens it once.
                let again = self
                    .last_link_click
                    .is_some_and(|last| time.wrapping_sub(last) <= DOUBLE_CLICK_MS);
                self.last_link_click = Some(*time);
                self.ctrl_press = Some(CtrlPress {
                    link: self.hovered_link.clone().filter(|_| !again),
                    serial: *serial,
                    position: event.position,
                });
            }
            // The second Shift+click: select from the marked cell.
            PointerEventKind::Press {
                button: BTN_LEFT,
                serial,
                ..
            } if shared.modifiers.shift && self.shift_mark.is_some() => {
                shared.last_serial = *serial;
                let mark = self.shift_mark.take().expect("checked by the match guard");
                let point = self.cell_start(self.point_at(event.position));
                let (start, end) = (mark.min(point), mark.max(point));
                self.selection = Some(Selection::span(start, end, Unit::Word));
                self.selecting = false;
                self.shift_press = false;
                self.last_click = None;
                self.request_redraw();
            }
            PointerEventKind::Press {
                button: BTN_LEFT,
                serial,
                time,
            } => {
                shared.last_serial = *serial;
                // A plain click cancels a Shift+click mark; a Shift+click
                // that isn't dragged sets one (on release).
                self.shift_press = shared.modifiers.shift;
                if !shared.modifiers.shift {
                    self.shift_mark = None;
                }
                let point = self.point_at(event.position);
                // A fourth click starts over as a single click.
                let clicks = match self.last_click {
                    Some((last, at, n))
                        if at == point && time.wrapping_sub(last) <= DOUBLE_CLICK_MS =>
                    {
                        n % 3 + 1
                    }
                    _ => 1,
                };
                self.last_click = Some((*time, point, clicks));
                let output = (clicks == 2 && shared.modifiers.ctrl)
                    .then(|| self.output_selection(point))
                    .flatten();
                let screen = self.term.screen();
                let selection = match clicks {
                    2 if output.is_some() => output,
                    2 => Selection::word(screen, point, &self.config.terminal.word_delimiters),
                    3 => Some(Selection::line(screen, point)),
                    _ => None,
                };
                self.selection = Some(selection.unwrap_or_else(|| Selection::new(point)));
                self.selecting = true;
                // A double or triple Ctrl+click selects; only a single one
                // may drag.
                self.ctrl_press = (shared.modifiers.ctrl && clicks == 1).then_some(CtrlPress {
                    link: None,
                    serial: *serial,
                    position: event.position,
                });
                if let Some(output) = output {
                    self.output_clicked(shared, output);
                }
                self.request_redraw();
            }
            PointerEventKind::Release {
                button: BTN_LEFT, ..
            } => {
                // A drag can't start once its button is up.
                if matches!(self.fs_wait, Some((_, FsWait::Drag { .. }))) {
                    self.cancel_fs_wait();
                }
                let ctrl_press = self.ctrl_press.take();
                let ctrl_pressed = ctrl_press.is_some();
                if let Some(link) = ctrl_press.and_then(|press| press.link) {
                    self.open_link(shared, &link);
                }
                self.selecting = false;
                if let Some(selection) = self.selection.filter(|s| s.is_empty()) {
                    self.selection = None;
                    if std::mem::take(&mut self.shift_press) {
                        self.shift_mark = Some(self.cell_start(selection.range().0));
                    } else if !ctrl_pressed
                        && let Some((_, point, 1)) = self.last_click
                        // The view may have scrolled since the press.
                        && point == self.point_at(event.position)
                    {
                        // A plain click that didn't drag: the shell may
                        // move its cursor there.
                        self.click_prompt(shared, point);
                    }
                }
                self.set_primary(shared);
                self.request_redraw();
            }
            PointerEventKind::Press {
                button: BTN_MIDDLE,
                serial,
                ..
            } => {
                shared.last_serial = *serial;
                self.paste_primary(shared);
            }
            // Ctrl+right click or drag marks files; the sweep shows as a
            // selection meanwhile.
            PointerEventKind::Press {
                button: BTN_RIGHT,
                serial,
                ..
            } if shared.modifiers.ctrl => {
                shared.last_serial = *serial;
                let point = self.point_at(event.position);
                self.mark_sweep = Some(point);
                self.selection = Some(Selection::new(point));
                self.selecting = false;
                self.request_redraw();
            }
            PointerEventKind::Release {
                button: BTN_RIGHT, ..
            } if self.mark_sweep.is_some() => {
                let start = self.mark_sweep.take().expect("checked by the match guard");
                let end = self.point_at(event.position);
                self.selection = None;
                self.mark_files(shared, start, end, Lookup::Gather);
                self.request_redraw();
            }
            _ => {}
        }
    }
}

/// What a path on the file system is, as far as hints and file marks
/// care.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    File,
    Dir,
    /// A socket, a device or a pipe.
    Other,
}

/// What waits for file system lookups.
#[derive(Debug, Clone)]
enum FsWait {
    Hints,
    /// `action` with the target hints picked, while it is still the one
    /// with `text`.
    HintAction {
        action: HintAction,
        text: String,
    },
    /// A sweep from `start` to `end` that marks files, or a click on
    /// `start` when they are the same.
    Marks {
        start: Point,
        end: Point,
    },
    /// A Ctrl+drag from `point`, started by the press with `serial`.
    Drag {
        point: Point,
        serial: u32,
    },
}

/// How hints and file marks treat a path that wasn't looked up yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lookup {
    /// Gather it, to look it up off the event loop and start again.
    Gather,
    /// Take it as missing: the lookups are done.
    Final,
}

/// What each of `paths` is on the file system, `None` for one that
/// doesn't exist; this may block on a slow mount.
fn look_up_paths(paths: HashSet<PathBuf>) -> HashMap<PathBuf, Option<FileKind>> {
    paths
        .into_iter()
        .map(|path| {
            let kind = std::fs::metadata(&path).ok().map(|m| {
                if m.is_file() {
                    FileKind::File
                } else if m.is_dir() {
                    FileKind::Dir
                } else {
                    FileKind::Other
                }
            });
            (path, kind)
        })
        .collect()
}

/// Calls `apply` with a region covering any surface size; compositors clip
/// it to the surface, so it never needs updating on resize.
fn set_whole_region(compositor: &CompositorState, apply: impl FnOnce(Option<&WlRegion>)) {
    match Region::new(compositor) {
        Ok(region) => {
            region.add(0, 0, i32::MAX, i32::MAX);
            apply(Some(region.wl_region()));
        }
        Err(e) => log::warn!("cannot create region: {e}"),
    }
}

impl BackgroundEffectHandler for App {
    fn background_effect_state(&mut self) -> &mut BackgroundEffectState {
        &mut self.shared.background_effect
    }

    fn update_capabilities(&mut self) {
        let shared = &mut self.shared;
        if !shared.config.window.blur || self.windows.iter().all(|w| w.blur.is_some()) {
            return;
        }
        if !shared.can_blur() {
            log::warn!("blur requested, but the compositor cannot blur");
            return;
        }
        for window in &mut self.windows {
            window.enable_blur(shared);
        }
    }
}

impl TermWindow {
    /// Asks the compositor to blur behind the window, once it can.
    fn enable_blur(&mut self, shared: &mut Shared) {
        if self.blur.is_some() {
            return;
        }
        let surface = self.window.wl_surface().clone();
        match shared
            .background_effect
            .get_background_effect(&surface, &shared.qh)
        {
            Ok(effect) => {
                set_whole_region(&shared.compositor, |region| effect.set_blur_region(region));
                self.blur = Some(effect);
                // The blur region applies on the next commit, i.e. frame.
                self.request_redraw();
            }
            Err(e) => log::warn!("cannot enable blur: {e}"),
        }
    }
}

/// The reportable button for a Linux input button code.
fn mouse_button(code: u32) -> Option<MouseButton> {
    match code {
        BTN_LEFT => Some(MouseButton::Left),
        BTN_MIDDLE => Some(MouseButton::Middle),
        BTN_RIGHT => Some(MouseButton::Right),
        _ => None,
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shared.shm
    }
}

impl App {
    /// The offer being dragged over a window, the window, and the type
    /// that window takes from it (`None` for a drag it doesn't take).
    fn drag_offer(&self) -> Option<(DragOffer, WindowId, Option<&'static str>)> {
        let offer = self.shared.data_device.as_ref()?.data().drag_offer()?;
        let window = self
            .windows
            .iter()
            .find(|w| w.window.wl_surface() == &offer.surface)?
            .id;
        // Files dragged out of a window would only come back typed into it.
        let own = self.shared.drag_out.as_ref().map(|d| d.window) == Some(window);
        let mime = (!own).then(|| offer.with_mime_types(drop_mime)).flatten();
        Some((offer, window, mime))
    }
}

/// The type a window takes from a drop offering `offered`: file names, or
/// else text.
fn drop_mime(offered: &[String]) -> Option<&'static str> {
    if offered.iter().any(|o| o == URI_LIST_MIME) {
        return Some(URI_LIST_MIME);
    }
    PASTE_MIMES
        .into_iter()
        .find(|m| offered.iter().any(|o| o == m))
}

/// A drop being read into a window. Dropping it ends the drop: finished
/// for the drag's source once its data was read, cancelled otherwise.
struct Dropped {
    offer: DragOffer,
    /// The data is a `text/uri-list`.
    uri_list: bool,
    /// All of the data was read.
    read: Cell<bool>,
}

impl Drop for Dropped {
    fn drop(&mut self) {
        // A drag that entered a window since then has had sctk destroy it.
        if !self.offer.inner().is_alive() {
            return;
        }
        if self.read.get() {
            self.offer.finish();
        }
        self.offer.destroy();
    }
}

impl DataDeviceHandler for App {
    // Only a copy is taken: a move would have the source delete the files.
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataDevice,
        _: f64,
        _: f64,
        _: &WlSurface,
    ) {
        let Some((offer, _, mime)) = self.drag_offer() else {
            return;
        };
        offer.accept_mime_type(offer.serial, mime.map(str::to_string));
        let action = match mime {
            Some(_) => DndAction::Copy,
            None => DndAction::empty(),
        };
        offer.set_actions(action, action);
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, _: f64, _: f64) {}

    // The offer is read lazily, when the user pastes.
    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        let Some((offer, id, Some(mime))) = self.drag_offer() else {
            return;
        };
        // Finishing a drop without an action is a protocol error. Before
        // version 3 there are no actions, and nothing to finish.
        if offer.inner().version() >= 3 && !offer.selected_action.contains(DndAction::Copy) {
            return;
        }
        let pipe = match offer.receive(mime.to_string()) {
            Ok(pipe) => pipe,
            Err(e) => return log::warn!("cannot read the drop: {e}"),
        };
        let dropped = Dropped {
            offer,
            uri_list: mime == URI_LIST_MIME,
            read: Cell::new(false),
        };
        if let Some(window) = self.window_mut(id) {
            window.paste_from(pipe, Some(dropped));
        }
    }
}

impl DataOfferHandler for App {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }

    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
}

impl ActivationHandler for App {
    /// Tokens are requested with [`request_token`], which handles them (and
    /// destroys them) itself.
    type RequestUdata = ();

    fn new_token(&mut self, _: String, _: &RequestData<()>) {}
}

/// What an xdg-activation token is asked for.
struct TokenRequest {
    app_id: Option<String>,
    seat_and_serial: Option<(WlSeat, u32)>,
    surface: WlSurface,
    /// The launcher of a link to start with the token. Without one, the
    /// token activates `surface`.
    launcher: Option<Mutex<Command>>,
}

/// Asks for a token like `ActivationState::request_token`, but destroys
/// the token object once it has answered, which that doesn't.
fn request_token(activation: &ActivationState, qh: &QueueHandle<App>, request: TokenRequest) {
    let Ok(global) = ProvidesBoundGlobal::<XdgActivationV1, 1>::bound_global(activation) else {
        return;
    };
    let token = global.get_activation_token(qh, request);
    let Some(request) = token.data::<TokenRequest>() else {
        return;
    };
    if let Some(app_id) = &request.app_id {
        token.set_app_id(app_id.clone());
    }
    if let Some((seat, serial)) = &request.seat_and_serial {
        token.set_serial(*serial, seat);
    }
    token.set_surface(&request.surface);
    token.commit();
}

impl Dispatch2<XdgActivationTokenV1, App> for TokenRequest {
    fn event(
        &self,
        state: &mut App,
        proxy: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            if let Some(launcher) = &self.launcher {
                let mut command = launcher.lock().unwrap_or_else(PoisonError::into_inner);
                command
                    .env("XDG_ACTIVATION_TOKEN", &token)
                    .env("DESKTOP_STARTUP_ID", &token);
                spawn_launcher(&mut command);
            } else if let Some(activation) = &state.shared.activation {
                activation.activate::<App>(&self.surface, token);
            }
            proxy.destroy();
        }
    }
}

impl PrimarySelectionDeviceHandler for App {
    // The offer is read lazily, on middle click.
    fn selection(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &ZwpPrimarySelectionDeviceV1,
    ) {
    }
}

impl PrimarySelectionSourceHandler for App {
    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &ZwpPrimarySelectionSourceV1,
        _: String,
        pipe: WritePipe,
    ) {
        if let Some((_, text)) = self
            .shared
            .primary_source
            .as_ref()
            .filter(|(s, _)| s.inner() == source)
        {
            write_in_background(pipe, text.clone());
        }
    }

    fn cancelled(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &ZwpPrimarySelectionSourceV1,
    ) {
        if self
            .shared
            .primary_source
            .as_ref()
            .is_some_and(|(s, _)| s.inner() == source)
        {
            self.shared.primary_source = None;
        }
    }
}

/// Writes selection data to a reader, which may be slow (or be us), without
/// blocking the event loop. At most `MAX_SELECTION_WRITERS` threads write at
/// once: a client asking in a loop and never reading would otherwise start
/// a thread per request.
fn write_in_background(mut pipe: WritePipe, text: String) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static WRITERS: AtomicUsize = AtomicUsize::new(0);
    /// Counts a writer until dropped, even by a panic.
    struct Writer;
    impl Drop for Writer {
        fn drop(&mut self) {
            WRITERS.fetch_sub(1, Ordering::Relaxed);
        }
    }
    if WRITERS.fetch_add(1, Ordering::Relaxed) >= MAX_SELECTION_WRITERS {
        WRITERS.fetch_sub(1, Ordering::Relaxed);
        return log::debug!("too many selection writes waiting; dropping one");
    }
    let writer = Writer;
    let spawned = std::thread::Builder::new()
        .name("selection-write".into())
        .spawn(move || {
            let _writer = writer;
            if let Err(e) = write_with_timeout(&mut pipe, text.as_bytes(), SELECTION_WRITE_TIMEOUT)
            {
                log::debug!("selection write: {e}");
            }
        });
    if let Err(e) = spawned {
        log::warn!("cannot write the selection: {e}");
    }
}

/// Writes all of `data`, giving up once the reader has taken nothing for
/// `timeout`: a client that asks for the selection and never reads must not
/// keep a thread forever.
fn write_with_timeout<W: Write + AsRawFd>(
    pipe: &mut W,
    mut data: &[u8],
    timeout: Duration,
) -> io::Result<()> {
    let fd = pipe.as_raw_fd();
    // SAFETY: `fd` is open for as long as `pipe` is borrowed; these calls
    // read and set its status flags, and poll reads the one pollfd.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    while !data.is_empty() {
        match pipe.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut poll = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let millis = timeout.as_millis().min(i32::MAX as u128) as i32;
                // SAFETY: as above.
                match unsafe { libc::poll(&mut poll, 1, millis) } {
                    0 => return Err(io::ErrorKind::TimedOut.into()),
                    n if n < 0 => {
                        let e = io::Error::last_os_error();
                        if e.kind() != io::ErrorKind::Interrupted {
                            return Err(e);
                        }
                    }
                    _ => {}
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl App {
    /// Forgets the drag of `source`, once dropped (`finished`, which clears
    /// the marks if they were what was dragged) or cancelled.
    fn end_drag(&mut self, source: &WlDataSource, finished: bool) {
        let Some(drag) = self.shared.drag_out.take_if(|d| d.source.inner() == source) else {
            return;
        };
        if finished
            && drag.marks
            && let Some(window) = self.window_mut(drag.window)
        {
            window.file_marks.clear();
            window.request_redraw();
        }
        drop(drag);
        self.renew_keyboard();
    }

    /// Asks for the keyboard again, after a drag. The compositor has the
    /// keyboard during a drag, and wlroots-based ones don't send the
    /// modifiers again once it ends: the Ctrl that started a Ctrl+drag
    /// would stay held for good. A new keyboard gets the keymap, the
    /// focus and the modifiers as they are now.
    fn renew_keyboard(&mut self) {
        let shared = &mut self.shared;
        // `release` needs version 3; an older keyboard is kept.
        let Some(seat) = shared
            .keyboard
            .as_ref()
            .filter(|k| k.version() >= 3)
            .and_then(|k| k.data::<KeyboardData<App, ()>>())
            .map(|data| data.seat().clone())
        else {
            return;
        };
        if let Some(old) = shared.keyboard.take() {
            old.release();
        }
        shared.modifiers = Modifiers::default();
        // No leave comes for a released keyboard. The new one enters the
        // window that has the focus now, which the drop may have moved.
        if let Some((shared, window)) = self.split_focused() {
            window.lose_keyboard(shared);
        }
        self.shared.sent_keys.clear();
        // Without Ctrl, no link stays underlined.
        let shared = &mut self.shared;
        for window in &mut self.windows {
            window.update_hovered_link(shared);
        }
        shared.bind_keyboard(&seat);
    }
}

impl Shared {
    /// Starts using the keyboard of `seat`.
    fn bind_keyboard(&mut self, seat: &WlSeat) {
        let keyboard = self.seat_state.get_keyboard_with_repeat(
            &self.qh,
            seat,
            None,
            self.loop_handle.clone(),
            // A released keyboard's repeat timer may still fire.
            Box::new(|app, keyboard, event| {
                if app.shared.is_current_keyboard(keyboard) {
                    app.key(event, KeyAction::Repeat);
                }
            }),
        );
        match keyboard {
            Ok(keyboard) => self.keyboard = Some(keyboard),
            Err(e) => log::warn!("cannot use keyboard: {e}"),
        }
    }

    /// The seat of the pointer, or else of the keyboard.
    fn seat(&self) -> Option<WlSeat> {
        let pointer = self
            .pointer
            .as_ref()
            .and_then(|p| p.pointer().data::<PointerData<()>>())
            .map(|data| data.seat().clone());
        pointer.or_else(|| {
            self.keyboard
                .as_ref()
                .and_then(|k| k.data::<KeyboardData<App, ()>>())
                .map(|data| data.seat().clone())
        })
    }

    /// Whether events of `keyboard` are to be handled: not those of a
    /// keyboard released by `renew_keyboard`, still queued.
    fn is_current_keyboard(&self, keyboard: &WlKeyboard) -> bool {
        self.keyboard.as_ref() == Some(keyboard)
    }
}

/// What a dragged file or directory is offered as.
const URI_LIST_MIME: &str = "text/uri-list";
const DRAG_MIMES: [&str; 4] = [
    URI_LIST_MIME,
    PASTE_MIMES[0],
    PASTE_MIMES[1],
    PASTE_MIMES[2],
];

/// What a drag of `paths` gives for `mime`: a URI list, or the paths one
/// per line as text. `None` for a type that wasn't offered.
fn drag_data(paths: &[PathBuf], mime: &str) -> Option<String> {
    match mime {
        URI_LIST_MIME => Some(
            paths
                .iter()
                .map(|p| format!("{}\r\n", file_uri(p)))
                .collect(),
        ),
        m if PASTE_MIMES.contains(&m) => Some(
            paths
                .iter()
                .map(|p| p.to_string_lossy())
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

/// What the icon of a drag of `count` marked files says, the first being
/// `first`.
fn marks_label(first: &Path, is_dir: bool, count: usize) -> String {
    let label = drag_label(first, is_dir);
    match count {
        0 | 1 => label,
        _ => format!("{label} + {} more", count - 1),
    }
}

/// `path`, which is absolute, as a `file://` URI.
fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut uri = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

/// `text` as a path, with a leading `~/` replaced by the home directory.
fn expand_home(text: &str) -> Option<PathBuf> {
    match text.strip_prefix("~/") {
        Some(rest) => Some(std::env::home_dir()?.join(rest)),
        None => Some(PathBuf::from(text)),
    }
}

impl DataSourceHandler for App {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: Option<String>,
    ) {
    }

    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &WlDataSource,
        mime: String,
        pipe: WritePipe,
    ) {
        if let Some((_, text)) = self
            .shared
            .copy_source
            .as_ref()
            .filter(|(s, _)| s.inner() == source)
        {
            write_in_background(pipe, text.clone());
        } else if let Some(DragOut { paths, .. }) = self
            .shared
            .drag_out
            .as_ref()
            .filter(|d| d.source.inner() == source)
            && let Some(data) = drag_data(paths, &mime)
        {
            write_in_background(pipe, data);
        }
    }

    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        self.end_drag(source, /* finished= */ false);
        if self
            .shared
            .copy_source
            .as_ref()
            .is_some_and(|(s, _)| s.inner() == source)
        {
            self.shared.copy_source = None;
        }
    }

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}

    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        self.end_drag(source, /* finished= */ true);
    }

    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: DndAction) {}
}

/// User data for the viewporter, the viewports and the fractional-scale
/// manager.
struct ScaleData;

/// User data for a window's fractional-scale object.
struct FractionalScaleData(WindowId);

impl Dispatch2<WpViewporter, App> for ScaleData {
    fn event(
        &self,
        _: &mut App,
        _: &WpViewporter,
        _: <WpViewporter as Proxy>::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch2<WpViewport, App> for ScaleData {
    fn event(
        &self,
        _: &mut App,
        _: &WpViewport,
        _: <WpViewport as Proxy>::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch2<WpFractionalScaleManagerV1, App> for ScaleData {
    fn event(
        &self,
        _: &mut App,
        _: &WpFractionalScaleManagerV1,
        _: <WpFractionalScaleManagerV1 as Proxy>::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch2<WpFractionalScaleV1, App> for FractionalScaleData {
    fn event(
        &self,
        app: &mut App,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            // In 120ths.
            if let Some(window) = app.window_mut(self.0) {
                window.set_scale(f64::from(scale) / 120.0);
            }
        }
    }
}

/// User data for the text-input manager global.
struct TextInputManagerData;

impl Dispatch2<ZwpTextInputManagerV3, App> for TextInputManagerData {
    fn event(
        &self,
        _: &mut App,
        _: &ZwpTextInputManagerV3,
        _: <ZwpTextInputManagerV3 as Proxy>::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        // The manager has no events.
    }
}

/// User data for a seat's text-input object.
struct TextInputData;

impl Dispatch2<ZwpTextInputV3, App> for TextInputData {
    fn event(
        &self,
        app: &mut App,
        text_input: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        app.text_input_event(text_input, event);
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.shared.registry_state
    }

    registry_handlers![OutputState, SeatState];
}

delegate_registry!(App);
delegate_dispatch2!(App);

/// Programs that live on when the terminal they run in closes.
const MULTIPLEXERS: [&str; 4] = ["ditto", "screen", "tmux", "zellij"];

/// Whether closing a window ends a program worth asking about first. A
/// shell that waits for a command isn't, nor is a multiplexer.
/// `runs_command` says that the pty's child isn't a shell.
fn ends_program(foreground: &Foreground, runs_command: bool) -> bool {
    let multiplexer = |name: &str| MULTIPLEXERS.contains(&name);
    (runs_command || !foreground.is_child) && !foreground.name.as_deref().is_some_and(multiplexer)
}

/// What a notice says about copying `text`: its lines when there are
/// several, else its characters.
fn copied_notice(text: &str) -> String {
    match text.lines().count() {
        0 | 1 => {
            let chars = text.chars().count();
            format!("Copied {chars} char{}", if chars == 1 { "" } else { "s" })
        }
        lines => format!("Copied {lines} lines"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_smallest_window_follows_the_cell_size_padding_and_scale() {
        assert_eq!(min_window_size(10, 20, 4, 1.0), (28, 28));
        assert_eq!(min_window_size(20, 40, 8, 2.0), (28, 28));
        assert_eq!(min_window_size(21, 40, 8, 2.0), (29, 28));
    }

    #[test]
    fn a_query_that_never_matched_isnt_searched_for_again() {
        let mut term = Terminal::new(10, 3, 100);
        term.feed(b"abc");
        let mut search = Search {
            query: "z".into(),
            found: None,
            failed: None,
            direction: Direction::Older,
            origin: Point { line: 2, col: 9 },
        };
        assert_eq!(
            search.step(term.screen(), Direction::Older, true),
            Some(None)
        );
        assert_eq!(search.failed.as_deref(), Some("z"));
        // Typing on doesn't search.
        search.query.push('z');
        assert_eq!(search.step(term.screen(), Direction::Older, true), None);
        // A query that matches again does.
        search.query = "b".into();
        let found = search.step(term.screen(), Direction::Older, true);
        assert_eq!(
            found,
            Some(Some((Point { line: 0, col: 1 }, Point { line: 0, col: 1 })))
        );
    }

    /// A search at `origin` with the match `found` over a screen of rows
    /// "row0" to "row5" whose region over `keys` scrolls by `scroll`,
    /// followed over that.
    fn followed(
        keys: &str,
        scroll: &str,
        origin: Point,
        found: (Point, Point),
    ) -> (Point, Option<(Point, Point)>) {
        let mut term = Terminal::new(6, 6, 100);
        for row in 0..6 {
            term.feed(format!("\x1b[{};1Hrow{row}", row + 1).as_bytes());
        }
        term.feed(format!("\x1b]2254;a=d:i=1:{keys}\x1b\\").as_bytes());
        let scrolled = term.screen().grid().scrolled;
        term.feed(format!("\x1b]2254;a=s:i=1:{scroll}\x1b\\").as_bytes());
        let mut moves = Vec::new();
        term.screen_mut().take_region_moves(&mut moves);
        let mut search = Search {
            query: "row".into(),
            found: Some(found),
            failed: None,
            direction: Direction::Older,
            origin,
        };
        let steps = FollowSteps::new(&moves, scrolled, term.screen().grid().scrolled);
        search.follow_output(steps, term.screen());
        (search.origin, search.found)
    }

    #[test]
    fn a_search_follows_the_text_a_region_moves() {
        let at = |line, col| Point { line, col };
        // A match in the region goes up a row with it, one outside stays.
        let (origin, found) = followed("y=3:h=3", "d=20", at(5, 5), (at(3, 0), at(3, 2)));
        assert_eq!((origin, found), (at(5, 5), Some((at(2, 0), at(2, 2)))));
        let (_, found) = followed("y=3:h=3", "d=20", at(5, 5), (at(0, 0), at(0, 2)));
        assert_eq!(found, Some((at(0, 0), at(0, 2))));
        // A match whose row went out of it is gone.
        let (_, found) = followed("y=3:h=3", "d=20", at(5, 5), (at(2, 0), at(2, 2)));
        assert_eq!(found, None);
    }

    #[test]
    fn a_search_match_a_region_cuts_is_dropped() {
        let at = |line, col| Point { line, col };
        // A match over two rows, the second of which the region takes along
        // while the first stays, is not kept as a shorter one.
        let (_, found) = followed("y=4:h=2", "d=20", at(5, 5), (at(2, 1), at(3, 1)));
        assert_eq!(found, None);
        let (_, found) = followed("y=3:h=2", "d=20", at(5, 5), (at(2, 1), at(3, 1)));
        assert_eq!(found, None);
        let (_, found) = followed("y=3:h=3", "d=20", at(5, 5), (at(1, 1), at(3, 1)));
        assert_eq!(found, None);
    }

    #[test]
    fn a_search_below_a_region_that_uses_the_scrollback_stays_on_its_text() {
        let at = |line, col| Point { line, col };
        // The region puts two rows into the history.
        let (origin, found) = followed("h=3:k=1", "d=40", at(5, 5), (at(4, 0), at(4, 2)));
        assert_eq!((origin, found), (at(5, 5), Some((at(4, 0), at(4, 2)))));
        let (origin, found) = followed("h=3:k=1", "d=40", at(1, 0), (at(0, 0), at(0, 2)));
        assert_eq!((origin, found), (at(-1, 0), Some((at(-2, 0), at(-2, 2)))));
    }

    #[test]
    fn closing_asks_about_programs_it_would_end() {
        let ends = |is_child, name: Option<&str>, runs_command| {
            let name = name.map(Into::into);
            ends_program(&Foreground { is_child, name }, runs_command)
        };
        // The shell, and what runs in it.
        assert!(!ends(true, Some("fish"), false));
        assert!(ends(false, Some("make"), false));
        assert!(ends(false, None, false));
        assert!(!ends(false, Some("ditto"), false));
        // A window that runs a command.
        assert!(ends(true, Some("nvim"), true));
        assert!(ends(false, Some("nvim"), true));
        assert!(!ends(true, Some("tmux"), true));
    }

    #[test]
    fn copied_notice_counts_lines_or_characters() {
        assert_eq!(copied_notice("x"), "Copied 1 char");
        assert_eq!(copied_notice("héllo"), "Copied 5 chars");
        assert_eq!(copied_notice("a\n"), "Copied 2 chars");
        assert_eq!(copied_notice("a\nb"), "Copied 2 lines");
        assert_eq!(copied_notice("a\nb\nc\n"), "Copied 3 lines");
    }

    #[test]
    fn durations_are_shown_in_their_largest_units() {
        let secs = Duration::from_secs;
        assert_eq!(format_duration(Duration::from_millis(10_900)), "10s");
        assert_eq!(format_duration(secs(245)), "4m 05s");
        assert_eq!(format_duration(secs(3600 + 3 * 60 + 59)), "1h 03m");
        assert_eq!(format_duration(secs(30 * 3600)), "30h 00m");
    }

    #[test]
    fn a_reader_that_never_reads_times_the_write_out() {
        let (_reader, mut writer) = io::pipe().unwrap();
        let data = vec![0; 1 << 20];
        let result = write_with_timeout(&mut writer, &data, Duration::from_millis(50));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_reader_that_keeps_reading_gets_everything() {
        use std::io::Read;
        let (mut reader, mut writer) = io::pipe().unwrap();
        let data = vec![7; 1 << 20];
        let thread = std::thread::spawn(move || {
            let mut out = Vec::new();
            reader.read_to_end(&mut out).unwrap();
            out
        });
        write_with_timeout(&mut writer, &data, Duration::from_secs(10)).unwrap();
        drop(writer);
        assert_eq!(thread.join().unwrap(), data);
    }

    #[test]
    fn exit_codes_follow_the_shell() {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(exit_code(ExitStatus::from_raw(3 << 8)), 3);
        // Killed by SIGTERM.
        assert_eq!(exit_code(ExitStatus::from_raw(15)), 143);
    }

    #[test]
    fn file_uris_escape_reserved_bytes() {
        assert_eq!(
            file_uri(Path::new("/home/u/a b/café#1.png")),
            "file:///home/u/a%20b/caf%C3%A9%231.png"
        );
    }

    #[test]
    fn drag_labels_show_the_name_cut_to_fit() {
        let label = |path: &str, is_dir| drag_label(Path::new(path), is_dir);
        assert_eq!(label("/nowhere/a b.txt", false), "a b.txt");
        assert_eq!(label("/nowhere/src", true), "src/");
        assert_eq!(label("/", true), "/");
        assert_eq!(label("/nowhere/a\nb\x1b", false), "a?b?");
        let long = format!("/nowhere/{}.txt", "x".repeat(60));
        assert_eq!(
            label(&long, false),
            format!("{}…", "x".repeat(DRAG_LABEL_COLUMNS - 1))
        );
        let wide = format!("/nowhere/{}", "中".repeat(30));
        assert_eq!(label(&wide, false), format!("{}…", "中".repeat(19)));
    }

    #[test]
    fn drags_give_every_path() {
        let paths = [PathBuf::from("/a b"), PathBuf::from("/c")];
        assert_eq!(
            drag_data(&paths, "text/uri-list").as_deref(),
            Some("file:///a%20b\r\nfile:///c\r\n")
        );
        assert_eq!(drag_data(&paths, "text/plain").as_deref(), Some("/a b\n/c"));
        assert_eq!(drag_data(&paths, "image/png"), None);
    }

    #[test]
    fn marks_labels_count_the_others() {
        assert_eq!(marks_label(Path::new("/x/a.png"), false, 1), "a.png");
        assert_eq!(marks_label(Path::new("/x/src"), true, 3), "src/ + 2 more");
    }
}
