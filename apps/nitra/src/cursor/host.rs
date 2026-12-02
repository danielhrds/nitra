//! The sharer's side of the cursors, on a thread of its own while any of
//! them is on (the sharer's own cursor in light mode, or the viewers'):
//! reads the own cursor ~30 times a second, keeps the viewers' pointers,
//! shows those on this screen ([`Overlay`]) and sends every viewer the
//! cursors it should see (the sharer's and the other viewers', never its
//! own). With both off the thread does not exist and nothing is sent.
//!
//! The network thread owns the connections: it hands this thread who joined
//! or left and what viewers sent ([`Input`]), and sends what this thread
//! puts in its outbox.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use transport::PeerId;
use transport::net::Waker;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, IsIconic, WindowFromPoint};

use super::overlay::{Overlay, Target};
use super::shape::CursorReader;
use super::{FORGET_AFTER, Message, OwnCursor, Pacer, Point, RATE, Shown};

/// What the sharer chose, shared with the app's window (changes apply
/// within a tick, during the share).
#[derive(Debug)]
pub struct Control {
    own: AtomicU8,
    viewers: AtomicBool,
}

impl Default for Control {
    fn default() -> Self {
        Self {
            own: AtomicU8::new(OwnCursor::default().to_u8()),
            viewers: AtomicBool::new(false),
        }
    }
}

impl Control {
    pub fn own(&self) -> OwnCursor {
        OwnCursor::from_u8(self.own.load(Ordering::Relaxed))
    }

    pub fn set_own(&self, own: OwnCursor) {
        self.own.store(own.to_u8(), Ordering::Relaxed);
    }

    pub fn viewers(&self) -> bool {
        self.viewers.load(Ordering::Relaxed)
    }

    pub fn set_viewers(&self, on: bool) {
        self.viewers.store(on, Ordering::Relaxed);
    }

    /// Whether the cursor thread has anything to do.
    pub fn needs_thread(&self) -> bool {
        self.own() == OwnCursor::Light || self.viewers()
    }
}

/// What is shared, for placing cursors: a monitor's desktop rectangle, or a
/// window (followed as it moves).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Area {
    Monitor(RECT),
    Window(isize),
}

/// From the network thread.
#[derive(Debug)]
pub enum Input {
    /// A viewer whose lanes are open (it can get messages now).
    Joined {
        peer: PeerId,
        name: String,
    },
    Left(PeerId),
    /// What a viewer sent.
    Message(PeerId, Message),
}

/// The shared area and the encoded picture's size, updated on a switch.
pub type Shared = Arc<Mutex<Option<(Area, (u32, u32))>>>;

/// The cursor thread; stopping it tells viewers the cursors are off.
pub struct HostCursors {
    inputs: Sender<Input>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HostCursors {
    /// Starts the thread; it sends through `outbox` (waking `waker`).
    /// `viewers` are the viewers already there with open lanes.
    pub fn start(
        control: Arc<Control>,
        shared: Shared,
        viewers: Vec<(PeerId, String)>,
        outbox: Sender<(PeerId, Message)>,
        waker: Waker,
    ) -> std::io::Result<Self> {
        let (inputs, receiver) = mpsc::channel();
        for (peer, name) in viewers {
            let _ = inputs.send(Input::Joined { peer, name });
        }
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("cursors".into())
                .spawn(move || {
                    let mut hub = Hub::new(control, shared, outbox, waker);
                    hub.run(&receiver, &stop);
                })?
        };
        Ok(Self {
            inputs,
            stop,
            thread: Some(thread),
        })
    }

    pub fn send(&self, input: Input) {
        let _ = self.inputs.send(input);
    }
}

impl Drop for HostCursors {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

const TICK: Duration = Duration::from_millis(1000 / RATE as u64);

struct Viewer {
    slot: u8,
    /// Where its mouse is over the picture, and when it said so.
    pointer: Option<(Point, Instant)>,
    /// The cursors last sent to it.
    pacer: Pacer<Vec<Shown>>,
}

struct Hub {
    control: Arc<Control>,
    shared: Shared,
    outbox: Sender<(PeerId, Message)>,
    waker: Waker,
    viewers: BTreeMap<PeerId, Viewer>,
    names: HashMap<u8, String>,
    reader: CursorReader,
    /// Viewers' cursors were on at the last tick (to tell viewers changes).
    viewers_on: bool,
    overlay: Option<Overlay>,
    seq: u32,
}

impl Hub {
    fn new(
        control: Arc<Control>,
        shared: Shared,
        outbox: Sender<(PeerId, Message)>,
        waker: Waker,
    ) -> Self {
        Self {
            control,
            shared,
            outbox,
            waker,
            viewers: BTreeMap::new(),
            names: HashMap::new(),
            reader: CursorReader::default(),
            viewers_on: false,
            overlay: None,
            seq: 0,
        }
    }

    fn run(&mut self, inputs: &Receiver<Input>, stop: &AtomicBool) {
        let mut next = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            match inputs.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(input) => {
                    self.input(input);
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.tick(Instant::now());
            next += TICK;
            let now = Instant::now();
            if next < now {
                next = now + TICK;
            }
        }
        // Going away: viewers' cursors off, nothing shown any more.
        let peers: Vec<PeerId> = self.viewers.keys().copied().collect();
        for peer in peers {
            self.send(peer, Message::Settings { viewers: false });
            let empty = self.cursors_message(Vec::new());
            self.send(peer, empty);
        }
    }

    fn input(&mut self, input: Input) {
        match input {
            Input::Joined { peer, name } => {
                if self.viewers.contains_key(&peer) {
                    return;
                }
                let Some(slot) =
                    (1..=u8::MAX).find(|s| !self.viewers.values().any(|v| v.slot == *s))
                else {
                    return;
                };
                // What it needs first: the setting, everyone's names, the
                // pictures known so far.
                self.send(
                    peer,
                    Message::Settings {
                        viewers: self.viewers_on,
                    },
                );
                for (&other, name) in &self.names {
                    self.send(
                        peer,
                        Message::Name {
                            slot: other,
                            name: name.clone(),
                        },
                    );
                }
                for image in self.reader.images().to_vec() {
                    self.send(peer, Message::Image(image));
                }
                // Everyone else learns its name.
                let others: Vec<PeerId> = self.viewers.keys().copied().collect();
                for other in others {
                    self.send(
                        other,
                        Message::Name {
                            slot,
                            name: name.clone(),
                        },
                    );
                }
                if let Some(overlay) = &self.overlay {
                    overlay.set_name(slot, name.clone());
                }
                self.names.insert(slot, name);
                self.viewers.insert(
                    peer,
                    Viewer {
                        slot,
                        pointer: None,
                        pacer: Pacer::default(),
                    },
                );
            }
            Input::Left(peer) => {
                if let Some(viewer) = self.viewers.remove(&peer) {
                    self.names.remove(&viewer.slot);
                }
            }
            Input::Message(peer, message) => {
                let Some(viewer) = self.viewers.get_mut(&peer) else {
                    return;
                };
                match message {
                    Message::Pointer(point) if self.viewers_on => {
                        viewer.pointer = Some((point, Instant::now()));
                    }
                    Message::Gone => viewer.pointer = None,
                    _ => return,
                }
                // Shown as it comes, not at the next tick.
                let placement = self.placement();
                self.show_pointers(placement);
            }
        }
    }

    /// The viewers' cursors, on this screen.
    fn pointers(&self) -> Vec<Shown> {
        self.viewers
            .values()
            .filter_map(|v| {
                v.pointer.map(|(point, _)| Shown {
                    slot: v.slot,
                    point,
                    image: 0,
                })
            })
            .collect()
    }

    fn show_pointers(&self, placement: Option<(RECT, Option<isize>)>) {
        if let Some(overlay) = &self.overlay {
            let target = placement.map(|(picture, window)| Target::Desktop { picture, window });
            overlay.show(target, self.pointers());
        }
    }

    fn tick(&mut self, now: Instant) {
        let viewers_on = self.control.viewers();
        if viewers_on != self.viewers_on {
            self.viewers_on = viewers_on;
            let peers: Vec<PeerId> = self.viewers.keys().copied().collect();
            for peer in peers {
                self.send(
                    peer,
                    Message::Settings {
                        viewers: viewers_on,
                    },
                );
            }
            if viewers_on {
                self.overlay = Overlay::start().ok();
                if let Some(overlay) = &self.overlay {
                    for (&slot, name) in &self.names {
                        overlay.set_name(slot, name.clone());
                    }
                }
            } else {
                self.overlay = None;
                for viewer in self.viewers.values_mut() {
                    viewer.pointer = None;
                }
            }
        }
        for viewer in self.viewers.values_mut() {
            if viewer
                .pointer
                .is_some_and(|(_, at)| now.duration_since(at) >= FORGET_AFTER)
            {
                viewer.pointer = None;
            }
        }

        let placement = self.placement();
        // The sharer's own cursor, in light mode, where it is on the picture.
        let own = if self.control.own() == OwnCursor::Light {
            let seen = self.reader.read();
            for image in self.reader.take_new() {
                let peers: Vec<PeerId> = self.viewers.keys().copied().collect();
                for peer in peers {
                    self.send(peer, Message::Image(image.clone()));
                }
            }
            seen.zip(placement).and_then(|(seen, (picture, window))| {
                if let Some(window) = window
                    && !window_under(seen.x, seen.y, window)
                {
                    return None;
                }
                Point::on(picture, seen.x, seen.y).map(|point| Shown {
                    slot: 0,
                    point,
                    image: seen.image,
                })
            })
        } else {
            None
        };
        let pointers = self.pointers();
        self.show_pointers(placement);

        // Each viewer: the sharer's cursor and the others', not its own.
        let peers: Vec<(PeerId, u8)> = self.viewers.iter().map(|(p, v)| (*p, v.slot)).collect();
        for (peer, slot) in peers {
            let cursors: Vec<Shown> = own
                .iter()
                .chain(pointers.iter().filter(|c| c.slot != slot))
                .copied()
                .collect();
            let due = self
                .viewers
                .get_mut(&peer)
                .is_some_and(|v| v.pacer.due(&cursors, now));
            if due {
                let message = self.cursors_message(cursors);
                self.send(peer, message);
            }
        }
    }

    fn cursors_message(&mut self, cursors: Vec<Shown>) -> Message {
        self.seq = self.seq.wrapping_add(1);
        Message::Cursors {
            seq: self.seq,
            cursors,
        }
    }

    /// The whole encoded picture on this screen (bars included) and the
    /// shared window, if a window is shared; None while it cannot show
    /// (minimized, or nothing to place).
    fn placement(&self) -> Option<(RECT, Option<isize>)> {
        let (area, output) = (*self.shared.lock().unwrap())?;
        match area {
            Area::Monitor(rect) => Some((full_picture(rect, rect_size(rect), output), None)),
            Area::Window(window) => {
                let hwnd = HWND(window as *mut _);
                // SAFETY: queries only; a stale handle answers false.
                if unsafe { IsIconic(hwnd) }.as_bool() {
                    return None;
                }
                let bounds = window_bounds(hwnd)?;
                Some((
                    full_picture(bounds, rect_size(bounds), output),
                    Some(window),
                ))
            }
        }
    }

    fn send(&self, peer: PeerId, message: Message) {
        if self.outbox.send((peer, message)).is_ok() {
            self.waker.wake();
        }
    }
}

fn rect_size(rect: RECT) -> (u32, u32) {
    (
        (rect.right - rect.left).max(0) as u32,
        (rect.bottom - rect.top).max(0) as u32,
    )
}

/// The encoded picture (`output` pixels, the content of `content_size`
/// letterboxed in it) placed on this screen so that its content lands on
/// `content` (screen pixels): `content` grown by the bars, at its scale.
pub fn full_picture(content: RECT, content_size: (u32, u32), output: (u32, u32)) -> RECT {
    let inner = present::letterbox(content_size, output);
    let (inner_w, inner_h) = (
        f64::from((inner.right - inner.left).max(1)),
        f64::from((inner.bottom - inner.top).max(1)),
    );
    let scale_x = f64::from((content.right - content.left).max(1)) / inner_w;
    let scale_y = f64::from((content.bottom - content.top).max(1)) / inner_h;
    let left = f64::from(content.left) - f64::from(inner.left) * scale_x;
    let top = f64::from(content.top) - f64::from(inner.top) * scale_y;
    RECT {
        left: left.round() as i32,
        top: top.round() as i32,
        right: (left + f64::from(output.0) * scale_x).round() as i32,
        bottom: (top + f64::from(output.1) * scale_y).round() as i32,
    }
}

/// A window's visible bounds without its shadow: what WGC captures.
fn window_bounds(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is the RECT this attribute fills; its size is passed.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
    }
    .ok()?;
    (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

/// Whether `window` is what is under `(x, y)` (not covered there).
fn window_under(x: i32, y: i32, window: isize) -> bool {
    // SAFETY: queries only.
    unsafe {
        let under = WindowFromPoint(POINT { x, y });
        !under.is_invalid() && GetAncestor(under, GA_ROOT).0 as isize == window
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn a_monitor_maps_onto_itself() {
        let monitor = rect(-1920, 0, 0, 1080);
        // Encoded smaller, same shape.
        assert_eq!(full_picture(monitor, (1920, 1080), (1280, 720)), monitor);
    }

    #[test]
    fn a_window_that_changed_shape_gets_its_bars_back() {
        // Picked at 16:9 (1280x720 encoded), now 4:3 on screen: bars left
        // and right in the picture, so the picture is wider than the window.
        let window = rect(100, 100, 900, 700); // 800x600
        let picture = full_picture(window, (800, 600), (1280, 720));
        assert_eq!((picture.top, picture.bottom), (100, 700));
        // 600 high -> 1066.7 wide, centered on the window (each edge rounded:
        // -33.3 and 1033.3).
        assert_eq!(picture.right - picture.left, 1066);
        assert_eq!(picture.left, 100 - 133);
        // The picture's center is the window's center.
        let center = Point { x: 32768, y: 32768 }.at(picture);
        assert!((center.0 - 500.0).abs() < 1.0 && (center.1 - 400.0).abs() < 1.0);
    }

    #[test]
    fn the_control_says_when_the_thread_is_needed() {
        let control = Control::default();
        assert_eq!(control.own(), OwnCursor::Light);
        assert!(control.needs_thread());
        control.set_own(OwnCursor::Image);
        assert!(!control.needs_thread());
        control.set_viewers(true);
        assert!(control.needs_thread());
        control.set_own(OwnCursor::Hidden);
        control.set_viewers(false);
        assert!(!control.needs_thread());
    }
}
