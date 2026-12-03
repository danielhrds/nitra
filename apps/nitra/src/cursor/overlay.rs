//! Cursors drawn on this PC's screen: one tiny window per cursor (a picture
//! or a colored arrow, and a name), click-through, never activated, left
//! out of every screen capture, moved as positions come in. Drawing happens
//! once per look; a movement only moves the window, smoothed between
//! positions at ~120 steps a second while it travels, then the thread sleeps.
//!
//! The windows belong to a thread of their own (a window needs its thread
//! to pump messages); the app hands it full states through [`Overlay::show`].

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CLEARTYPE_QUALITY, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen,
    CreateSolidBrush, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CALCRECT, DT_NOPREFIX, DT_SINGLELINE,
    DeleteDC, DeleteObject, DrawTextW, FW_SEMIBOLD, FillRect, GetDC, HGDIOBJ, OUT_DEFAULT_PRECIS,
    PS_SOLID, Polygon, ReleaseDC, RoundRect, ScreenToClient, SelectObject, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CWP_SKIPINVISIBLE, ChildWindowFromPointEx, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, GA_ROOT, GetAncestor, IsChild, MSG, MsgWaitForMultipleObjects,
    PM_REMOVE, PeekMessageW, PostThreadMessageW, QS_ALLINPUT, RegisterClassW, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowDisplayAffinity,
    SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE,
    WINDOW_EX_STYLE, WM_NULL, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WindowFromPoint,
};
use windows::core::{PCWSTR, w};

use super::{Image, MIN_ZOOM, Shown, color};

/// Where cursors go.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Target {
    /// The sharer's screen: `picture` is the shared area (screen pixels);
    /// with `window`, a cursor shows only where that window is what is under
    /// it (not over another window covering it). Never over a full-screen
    /// app (a game: a window over it can cost it frames).
    Desktop {
        picture: RECT,
        window: Option<isize>,
    },
    /// A viewer's video: `picture` is the picture inside the video window
    /// `video` (screen pixels); a cursor shows only where that window is
    /// visible, and its windows stay above the app's window, not above
    /// other apps. `zoom` is how much the picture is shrunk on screen (the
    /// sharer's cursor picture shrinks with it).
    Video {
        picture: RECT,
        video: isize,
        zoom: f64,
    },
}

enum Command {
    Show {
        target: Option<Target>,
        cursors: Vec<Shown>,
    },
    Name(u8, String),
    Image(Image),
}

/// The overlay thread and its windows; dropping it closes them.
pub struct Overlay {
    commands: Option<SyncSender<Command>>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

/// Commands waiting for the overlay thread (a full one drops the newest
/// position update; names and pictures are few).
const COMMANDS: usize = 64;
/// How long a cursor takes to travel to a new position: the time between
/// the last positions (so it moves at an even speed and arrives as the next
/// one comes), within these bounds.
const MIN_TRAVEL: Duration = Duration::from_millis(16);
const MAX_TRAVEL: Duration = Duration::from_millis(60);
/// Before two positions came: one every 1/RATE.
const FIRST_TRAVEL: Duration = Duration::from_millis(33);
/// Pictures kept; more drop the oldest (the sharer starts over at 64).
const MAX_IMAGES: usize = 96;
/// How often whether a full-screen app is in front is asked again.
const FULL_SCREEN_CHECK: Duration = Duration::from_millis(500);

impl Overlay {
    pub fn start() -> std::io::Result<Self> {
        let (commands, receiver) = mpsc::sync_channel(COMMANDS);
        let (ready, thread_id) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("cursor-overlay".into())
            .spawn(move || {
                // SAFETY: only reads the id of this thread.
                let _ = ready.send(unsafe { GetCurrentThreadId() });
                run(&receiver);
            })?;
        let thread_id = thread_id.recv().map_err(std::io::Error::other)?;
        Ok(Self {
            commands: Some(commands),
            thread_id,
            thread: Some(thread),
        })
    }

    /// Shows exactly `cursors` on `target` (None hides them all).
    pub fn show(&self, target: Option<Target>, cursors: Vec<Shown>) {
        self.send(Command::Show { target, cursors });
    }

    pub fn set_name(&self, slot: u8, name: String) {
        self.send(Command::Name(slot, name));
    }

    pub fn add_image(&self, image: Image) {
        self.send(Command::Image(image));
    }

    fn send(&self, command: Command) {
        let Some(commands) = &self.commands else {
            return;
        };
        match commands.try_send(command) {
            Ok(()) | Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => return,
        }
        self.wake();
    }

    fn wake(&self) {
        // SAFETY: posts to our own thread's queue; a failure (the thread
        // ended) is harmless.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_NULL, WPARAM(0), LPARAM(0)) };
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        // Closing the channel ends the thread's loop.
        self.commands = None;
        self.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One cursor's window.
struct CursorWindow {
    hwnd: HWND,
    /// What it shows: its picture id and name (drawn again if they change).
    image: u32,
    name: Option<String>,
    /// The size its picture was drawn at (see [`Target::Video`]).
    zoom: f64,
    /// The pixel of the window that points.
    hotspot: (i32, i32),
    /// Where the hotspot is and where it is going (screen pixels).
    at: (f64, f64),
    to: (f64, f64),
    /// The travel to `to`: from where, since when, how long it takes.
    from: (f64, f64),
    started: Instant,
    travel: Duration,
    visible: bool,
}

impl CursorWindow {
    /// A new position: travel there from where it is now, taking as long
    /// as positions have been apart lately.
    fn go_to(&mut self, to: (f64, f64), now: Instant) {
        if to == self.to {
            return;
        }
        let since = now.saturating_duration_since(self.started);
        // Smoothed, so one late position does not slow the next travel.
        self.travel = ((self.travel * 3 + since.clamp(MIN_TRAVEL, MAX_TRAVEL)) / 4)
            .clamp(MIN_TRAVEL, MAX_TRAVEL);
        self.from = self.at;
        self.to = to;
        self.started = now;
    }

    /// Where it is along its travel at `now`.
    fn position(&self, now: Instant) -> (f64, f64) {
        let t = (now.saturating_duration_since(self.started).as_secs_f64()
            / self.travel.as_secs_f64())
        .min(1.0);
        (
            self.from.0 + (self.to.0 - self.from.0) * t,
            self.from.1 + (self.to.1 - self.from.1) * t,
        )
    }
}

struct State {
    windows: HashMap<u8, CursorWindow>,
    names: HashMap<u8, String>,
    images: Vec<Image>,
    target: Option<Target>,
    /// The owner the windows were made for (a viewer's top-level window).
    owner: Option<isize>,
    full_screen: (bool, Option<Instant>),
    scale: f64,
}

fn run(commands: &Receiver<Command>) {
    register_class();
    let mut state = State {
        windows: HashMap::new(),
        names: HashMap::new(),
        images: Vec::new(),
        target: None,
        owner: None,
        full_screen: (false, None),
        // SAFETY: no arguments; reads the system DPI.
        scale: f64::from(unsafe { GetDpiForSystem() }.max(96)) / 96.0,
    };
    'run: loop {
        loop {
            match commands.try_recv() {
                Ok(command) => state.apply(command),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => break 'run,
            }
        }
        let moving = state.step();
        if moving {
            // One step per frame the screen shows: waits for the desktop's
            // next composition (a fixed timer would step unevenly against
            // the monitor's rate). Commands wait at most that frame.
            // SAFETY: no arguments; a failure (composition off) returns at
            // once, so fall back to a short sleep.
            if unsafe { DwmFlush() }.is_err() {
                std::thread::sleep(Duration::from_millis(8));
            }
        } else {
            // Still: wait for a command (posted WM_NULL).
            // SAFETY: no handles; waits on this thread's message queue.
            unsafe { MsgWaitForMultipleObjects(None, false, u32::MAX, QS_ALLINPUT) };
        }
        let mut msg = MSG::default();
        // SAFETY: pumps this thread's queue (the cursor windows').
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            // SAFETY: a message just taken from our queue.
            unsafe { DispatchMessageW(&msg) };
        }
    }
    for (_, window) in state.windows.drain() {
        destroy(window.hwnd);
    }
}

impl State {
    fn apply(&mut self, command: Command) {
        match command {
            Command::Name(slot, name) => {
                self.names.insert(slot, name);
            }
            Command::Image(image) => {
                if self.images.len() >= MAX_IMAGES {
                    self.images.remove(0);
                }
                self.images.push(image);
            }
            Command::Show { target, cursors } => self.show(target, &cursors),
        }
    }

    fn show(&mut self, target: Option<Target>, cursors: &[Shown]) {
        self.target = target;
        let owner = match target {
            // SAFETY: any window handle is accepted; a stale one gives null.
            Some(Target::Video { video, .. }) => {
                Some(unsafe { GetAncestor(HWND(video as *mut _), GA_ROOT) }.0 as isize)
            }
            _ => None,
        };
        if owner != self.owner {
            // A viewer's video moved to another window (floating): new owner.
            for (_, window) in self.windows.drain() {
                destroy(window.hwnd);
            }
            self.owner = owner;
        }
        let hidden_everywhere = match target {
            None => true,
            Some(Target::Desktop { .. }) => self.full_screen_in_front(),
            Some(Target::Video { .. }) => false,
        };
        let wanted: Vec<u8> = cursors.iter().map(|c| c.slot).collect();
        // Cursors gone: their windows go.
        self.windows.retain(|slot, window| {
            let keep = wanted.contains(slot);
            if !keep {
                destroy(window.hwnd);
            }
            keep
        });
        let Some(target) = target else {
            return;
        };
        let (picture, zoom) = match target {
            Target::Desktop { picture, .. } => (picture, 1.0),
            // Whole steps of MIN_ZOOM..=1 only: a window being resized does
            // not draw the cursor again at every pixel.
            Target::Video { picture, zoom, .. } => {
                (picture, (zoom.clamp(MIN_ZOOM, 1.0) * 20.0).round() / 20.0)
            }
        };
        for cursor in cursors {
            let (x, y) = cursor.point.at(picture);
            let visible = !hidden_everywhere && shows_at(target, x, y);
            let name = (cursor.slot != 0)
                .then(|| self.names.get(&cursor.slot).cloned())
                .flatten();
            let look_changed = self
                .windows
                .get(&cursor.slot)
                .is_none_or(|w| w.image != cursor.image || w.name != name || w.zoom != zoom);
            if look_changed {
                let image = self
                    .images
                    .iter()
                    .find(|i| i.id == cursor.image)
                    .map(|i| i.shrunk(zoom));
                let Some(drawn) = draw(cursor.slot, image.as_ref(), name.as_deref(), self.scale)
                else {
                    continue;
                };
                let window = match self.windows.remove(&cursor.slot) {
                    Some(window) => window,
                    None => match create(owner) {
                        Some(hwnd) => CursorWindow {
                            hwnd,
                            image: 0,
                            name: None,
                            zoom: 1.0,
                            hotspot: (0, 0),
                            at: (x, y),
                            to: (x, y),
                            from: (x, y),
                            started: Instant::now(),
                            travel: FIRST_TRAVEL,
                            visible: false,
                        },
                        None => continue,
                    },
                };
                let window = CursorWindow {
                    image: cursor.image,
                    name: name.clone(),
                    zoom,
                    hotspot: drawn.hotspot,
                    ..window
                };
                drawn.upload(window.hwnd, place(&window, window.at));
                self.windows.insert(cursor.slot, window);
            }
            let Some(window) = self.windows.get_mut(&cursor.slot) else {
                continue;
            };
            window.go_to((x, y), Instant::now());
            if visible != window.visible {
                if visible {
                    // Appearing: no travel from where it was last seen.
                    window.at = (x, y);
                    window.from = (x, y);
                    move_to(window.hwnd, place(window, window.at));
                }
                // SAFETY: our own window.
                let _ = unsafe {
                    ShowWindow(
                        window.hwnd,
                        if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
                    )
                };
                window.visible = visible;
            }
        }
    }

    /// Moves every visible cursor a step closer to where it is going; true
    /// while any still travels.
    fn step(&mut self) -> bool {
        let now = Instant::now();
        let mut moving = false;
        for window in self.windows.values_mut().filter(|w| w.visible) {
            if window.at == window.to {
                continue;
            }
            // An even speed along the travel (slowing at each position
            // would show as a pulse 30 times a second).
            let next = window.position(now);
            if place(window, next) != place(window, window.at) {
                move_to(window.hwnd, place(window, next));
            }
            window.at = next;
            moving |= window.at != window.to;
        }
        moving
    }

    fn full_screen_in_front(&mut self) -> bool {
        let now = Instant::now();
        if self
            .full_screen
            .1
            .is_none_or(|at| now.duration_since(at) >= FULL_SCREEN_CHECK)
        {
            // SAFETY: no arguments; asks the shell about the foreground app.
            let state = unsafe { SHQueryUserNotificationState() };
            let full = state.is_ok_and(|s| {
                s == QUNS_BUSY || s == QUNS_RUNNING_D3D_FULL_SCREEN || s == QUNS_PRESENTATION_MODE
            });
            self.full_screen = (full, Some(now));
        }
        self.full_screen.0
    }
}

/// Whether a cursor at `(x, y)` is on what `target` shows there.
fn shows_at(target: Target, x: f64, y: f64) -> bool {
    let point = POINT {
        x: x.round() as i32,
        y: y.round() as i32,
    };
    // SAFETY: only queries the window under a point; our cursor windows are
    // transparent to it.
    let under = unsafe { WindowFromPoint(point) };
    if under.is_invalid() {
        return false;
    }
    match target {
        Target::Desktop { window: None, .. } => true,
        Target::Desktop {
            window: Some(window),
            ..
        } => {
            // SAFETY: queries only.
            unsafe { GetAncestor(under, GA_ROOT) }.0 as isize == window
        }
        Target::Video { video, .. } => on_video(video, point),
    }
}

/// Whether the screen point `at` is on the video window `video` (nothing
/// covers it there). `WindowFromPoint` passes over a disabled window, and
/// the app embeds the video as a disabled child (its clicks go to the app):
/// landing on the window that holds it, the video is looked for among that
/// window's children, disabled ones included. A floating video is enabled
/// and found directly.
pub(super) fn on_video(video: isize, at: POINT) -> bool {
    let video = HWND(video as *mut _);
    // SAFETY: queries only, on any window handles (a stale one gives null or
    // false); our cursor windows are transparent to them.
    unsafe {
        let under = WindowFromPoint(at);
        if under.is_invalid() {
            return false;
        }
        if under == video || IsChild(video, under).as_bool() {
            return true;
        }
        if !IsChild(under, video).as_bool() {
            return false;
        }
        let mut client = at;
        if !ScreenToClient(under, &mut client).as_bool() {
            return false;
        }
        let child = ChildWindowFromPointEx(under, client, CWP_SKIPINVISIBLE);
        child == video || IsChild(video, child).as_bool()
    }
}

/// Window position for the hotspot at `at`.
fn place(window: &CursorWindow, at: (f64, f64)) -> (i32, i32) {
    (
        at.0.round() as i32 - window.hotspot.0,
        at.1.round() as i32 - window.hotspot.1,
    )
}

fn move_to(hwnd: HWND, (x, y): (i32, i32)) {
    // SAFETY: our own window; position only.
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
}

const CLASS: PCWSTR = w!("nitra-cursor");

/// The cursor windows do nothing of their own.
extern "system" fn window_procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    // SAFETY: passes the arguments Windows gave us on, unchanged.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn register_class() {
    // SAFETY: registers a class with the default window procedure; a second
    // registration (another overlay) fails harmlessly.
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let class = WNDCLASSW {
            style: CS_HREDRAW,
            lpfnWndProc: Some(window_procedure),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
    }
}

/// A cursor window: click-through, never active, left out of captures;
/// topmost on the sharer's desktop, owned by the app's window on a viewer.
fn create(owner: Option<isize>) -> Option<HWND> {
    let mut style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
    if owner.is_none() {
        style |= WS_EX_TOPMOST;
    }
    // SAFETY: our registered class; the owner (if any) is a live top-level
    // window of this process; the window is destroyed on this thread.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(style.0),
            CLASS,
            w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            owner.map(|o| HWND(o as *mut _)),
            None,
            GetModuleHandleW(None).ok().map(Into::into),
            None,
        )
    }
    .ok()?;
    // SAFETY: our window. Older Windows lack the setting: the cursors would
    // then also show in captures of this screen, nothing worse.
    let _ = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) };
    Some(hwnd)
}

fn destroy(hwnd: HWND) {
    // SAFETY: our window, on the thread that made it.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// A cursor's look, drawn: premultiplied BGRA rows.
struct Drawn {
    width: i32,
    height: i32,
    pixels: Vec<u8>,
    hotspot: (i32, i32),
}

/// The classic arrow, in 96-DPI pixels (tip at the origin).
const ARROW: [(i32, i32); 7] = [
    (0, 0),
    (0, 17),
    (4, 13),
    (7, 20),
    (10, 19),
    (7, 12),
    (12, 12),
];

/// Draws slot `slot`'s cursor: `image` if given (else a colored arrow) and,
/// for a viewer, its name in a label of its color.
fn draw(slot: u8, image: Option<&Image>, name: Option<&str>, scale: f64) -> Option<Drawn> {
    let s = |v: i32| (f64::from(v) * scale).round() as i32;
    let (pointer_w, pointer_h, hotspot) = match image {
        Some(image) => (
            i32::from(image.width),
            i32::from(image.height),
            (i32::from(image.hotspot.0), i32::from(image.hotspot.1)),
        ),
        None => (s(13) + 2, s(21) + 2, (1, 1)),
    };
    let label: Option<Vec<u16>> = name
        .filter(|n| !n.is_empty())
        .map(|n| n.encode_utf16().collect());
    let font_height = s(12);
    let (pad_x, pad_y) = (s(5), s(2));
    let label_at = (pointer_w.min(s(12)), pointer_h.min(s(18)));

    // SAFETY: a memory DC and a DIB section owned by this function, freed
    // at the end; GDI calls only draw into them.
    unsafe {
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        ReleaseDC(None, screen);
        let font = CreateFontW(
            -font_height,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            Default::default(),
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let old_font = SelectObject(dc, HGDIOBJ(font.0));
        // Measure the label.
        let mut text_rect = RECT::default();
        let label_size = label.as_ref().map(|text| {
            let mut text = text.clone();
            DrawTextW(
                dc,
                &mut text,
                &mut text_rect,
                DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
            );
            (
                text_rect.right - text_rect.left + 2 * pad_x,
                text_rect.bottom - text_rect.top + 2 * pad_y,
            )
        });
        let width = label_size.map_or(pointer_w, |(w, _)| pointer_w.max(label_at.0 + w)) + 1;
        let height = label_size.map_or(pointer_h, |(_, h)| pointer_h.max(label_at.1 + h)) + 1;

        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            SelectObject(dc, old_font);
            let _ = DeleteObject(HGDIOBJ(font.0));
            let _ = DeleteDC(dc);
            return None;
        };
        let old_bitmap = SelectObject(dc, HGDIOBJ(bitmap.0));
        // Background in a key color, made transparent below (GDI does not
        // write alpha).
        let key = COLORREF(0x00FF_00FF);
        let key_brush = CreateSolidBrush(key);
        FillRect(
            dc,
            &RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            },
            key_brush,
        );
        let _ = DeleteObject(HGDIOBJ(key_brush.0));

        let (r, g, b) = color(slot);
        let fill = COLORREF(u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16);
        let white = COLORREF(0x00FF_FFFF);
        if image.is_none() {
            let points: Vec<POINT> = ARROW
                .iter()
                .map(|&(x, y)| POINT {
                    x: s(x) + 1,
                    y: s(y) + 1,
                })
                .collect();
            let pen = CreatePen(PS_SOLID, s(1).max(1), white);
            let brush = CreateSolidBrush(fill);
            let old_pen = SelectObject(dc, HGDIOBJ(pen.0));
            let old_brush = SelectObject(dc, HGDIOBJ(brush.0));
            let _ = Polygon(dc, &points);
            SelectObject(dc, old_pen);
            SelectObject(dc, old_brush);
            let _ = DeleteObject(HGDIOBJ(pen.0));
            let _ = DeleteObject(HGDIOBJ(brush.0));
        }
        if let (Some(text), Some((w, h))) = (&label, label_size) {
            let brush = CreateSolidBrush(fill);
            let pen = CreatePen(PS_SOLID, 1, fill);
            let old_pen = SelectObject(dc, HGDIOBJ(pen.0));
            let old_brush = SelectObject(dc, HGDIOBJ(brush.0));
            let _ = RoundRect(
                dc,
                label_at.0,
                label_at.1,
                label_at.0 + w,
                label_at.1 + h,
                s(8),
                s(8),
            );
            SelectObject(dc, old_pen);
            SelectObject(dc, old_brush);
            let _ = DeleteObject(HGDIOBJ(pen.0));
            let _ = DeleteObject(HGDIOBJ(brush.0));
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, white);
            let mut text = text.clone();
            let mut rect = RECT {
                left: label_at.0 + pad_x,
                top: label_at.1 + pad_y,
                right: label_at.0 + w - pad_x,
                bottom: label_at.1 + h - pad_y,
            };
            DrawTextW(dc, &mut text, &mut rect, DT_SINGLELINE | DT_NOPREFIX);
        }

        // Key color -> transparent; everything GDI drew -> opaque.
        let count = (width * height) as usize;
        let mut pixels = std::slice::from_raw_parts(bits.cast::<u8>(), count * 4).to_vec();
        for p in pixels.as_chunks_mut::<4>().0 {
            if p[0] == 0xFF && p[1] == 0x00 && p[2] == 0xFF {
                p.copy_from_slice(&[0, 0, 0, 0]);
            } else {
                p[3] = 0xFF;
            }
        }
        // The sharer's cursor picture over the transparent corner.
        if let Some(image) = image {
            let (iw, ih) = (usize::from(image.width), usize::from(image.height));
            for y in 0..ih.min(height as usize) {
                for x in 0..iw.min(width as usize) {
                    let src = (y * iw + x) * 4;
                    let dst = (y * width as usize + x) * 4;
                    pixels[dst..dst + 4].copy_from_slice(&image.pixels[src..src + 4]);
                }
            }
        }

        SelectObject(dc, old_bitmap);
        SelectObject(dc, old_font);
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteObject(HGDIOBJ(font.0));
        let _ = DeleteDC(dc);
        Some(Drawn {
            width,
            height,
            pixels,
            hotspot,
        })
    }
}

impl Drawn {
    /// Gives `hwnd` this look, at `(x, y)`.
    fn upload(&self, hwnd: HWND, (x, y): (i32, i32)) {
        // SAFETY: a memory DC and DIB section made and freed here, holding
        // our pixels; `hwnd` is our layered window.
        unsafe {
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: self.width,
                    biHeight: -self.height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            if let Ok(bitmap) =
                CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            {
                std::ptr::copy_nonoverlapping(
                    self.pixels.as_ptr(),
                    bits.cast::<u8>(),
                    self.pixels.len(),
                );
                let old = SelectObject(dc, HGDIOBJ(bitmap.0));
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let _ = UpdateLayeredWindow(
                    hwnd,
                    Some(screen),
                    Some(&POINT { x, y }),
                    Some(&SIZE {
                        cx: self.width,
                        cy: self.height,
                    }),
                    Some(dc),
                    Some(&POINT { x: 0, y: 0 }),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );
                SelectObject(dc, old);
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
            }
            let _ = DeleteDC(dc);
            ReleaseDC(None, screen);
        }
    }
}
