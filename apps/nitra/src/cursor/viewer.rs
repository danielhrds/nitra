//! A viewer's side of the cursors, on a thread of its own started by the
//! first cursor message (a sharer on an older version sends none, so then
//! nothing runs): draws the cursors the sharer sends over the video
//! ([`Overlay`]) and, while the sharer has viewers' cursors on, sends where
//! this mouse is over the picture, ~30 times a second at most.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use transport::net::Waker;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetCursorPos, IsIconic, IsWindowVisible,
};

use super::overlay::{Overlay, Target};
use super::{FORGET_AFTER, Message, Pacer, Point, RATE, Shown, picture_rect};

/// The video window (an `HWND`) and the decoded picture's size, kept
/// current by the viewer.
pub type View = Arc<Mutex<Option<(isize, (u32, u32))>>>;

/// The cursor thread of one watched screen.
pub struct ViewerCursors {
    inputs: Option<Sender<Message>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ViewerCursors {
    /// Starts the thread; what it sends goes through `outbox` (waking
    /// `waker`, the network thread's).
    pub fn start(view: View, outbox: Sender<Message>, waker: Waker) -> std::io::Result<Self> {
        let (inputs, receiver) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("cursors".into())
                .spawn(move || {
                    let mut hub = Hub::new(view, outbox, waker);
                    hub.run(&receiver, &stop);
                })?
        };
        Ok(Self {
            inputs: Some(inputs),
            stop,
            thread: Some(thread),
        })
    }

    /// A message from the sharer.
    pub fn send(&self, message: Message) {
        if let Some(inputs) = &self.inputs {
            let _ = inputs.send(message);
        }
    }
}

impl Drop for ViewerCursors {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wakes the thread if it waits for a message.
        self.inputs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

const TICK: Duration = Duration::from_millis(1000 / RATE as u64);

struct Hub {
    view: View,
    outbox: Sender<Message>,
    waker: Waker,
    /// The sharer wants this mouse.
    viewers_on: bool,
    /// The latest cursors and when they came.
    cursors: Vec<Shown>,
    heard: Option<(u32, Instant)>,
    overlay: Option<Overlay>,
    pointer: Pacer<Point>,
    /// A position was sent since the mouse last left the picture.
    pointing: bool,
}

impl Hub {
    fn new(view: View, outbox: Sender<Message>, waker: Waker) -> Self {
        Self {
            view,
            outbox,
            waker,
            viewers_on: false,
            cursors: Vec::new(),
            heard: None,
            overlay: Overlay::start().ok(),
            pointer: Pacer::default(),
            pointing: false,
        }
    }

    fn run(&mut self, inputs: &Receiver<Message>, stop: &AtomicBool) {
        let mut next = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            // Nothing to follow: sleep until the sharer says something.
            let message = if self.idle() {
                inputs.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                inputs.recv_timeout(next.saturating_duration_since(Instant::now()))
            };
            match message {
                Ok(message) => {
                    self.message(message);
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
        if self.pointing {
            self.send(Message::Gone);
        }
    }

    fn idle(&self) -> bool {
        !self.viewers_on && self.cursors.is_empty()
    }

    fn message(&mut self, message: Message) {
        match message {
            Message::Settings { viewers } => {
                self.viewers_on = viewers;
                if !viewers {
                    self.pointing = false;
                    self.pointer.reset();
                }
            }
            Message::Cursors { seq, cursors } => {
                // The live lane is unordered: an older batch is dropped.
                let newer = self
                    .heard
                    .is_none_or(|(last, _)| seq.wrapping_sub(last) as i32 > 0);
                if newer {
                    self.heard = Some((seq, Instant::now()));
                    self.cursors = cursors;
                    // Shown as it comes, not at the next tick (that would
                    // add up to a tick of uneven delay to every position).
                    self.draw();
                }
            }
            Message::Name { slot, name } => {
                if let Some(overlay) = &self.overlay {
                    overlay.set_name(slot, name);
                }
            }
            Message::Image(image) => {
                if let Some(overlay) = &self.overlay {
                    overlay.add_image(image);
                }
            }
            // Not for a viewer, or not about cursors (the network loop
            // reads the end itself).
            Message::Pointer(_) | Message::Gone | Message::End => {}
        }
    }

    fn tick(&mut self, now: Instant) {
        if self
            .heard
            .is_some_and(|(_, at)| now.duration_since(at) >= FORGET_AFTER)
        {
            self.cursors.clear();
        }
        self.draw();
        if self.viewers_on {
            self.point(now);
        }
    }

    /// Where the picture is and what is on it, to the overlay (followed as
    /// the window moves or resizes).
    fn draw(&self) {
        let Some(overlay) = &self.overlay else {
            return;
        };
        let target = self.placement().map(|(picture, video)| {
            // The sharer's cursor shrinks with the picture (its pixels are
            // the stream's, about the sharer's screen's).
            let stream_width = self.view.lock().unwrap().map_or(0, |(_, size)| size.0);
            let shown = f64::from(picture.right - picture.left);
            let zoom = if stream_width > 0 {
                shown / f64::from(stream_width)
            } else {
                1.0
            };
            Target::Video {
                picture,
                video,
                zoom,
            }
        });
        overlay.show(target, self.cursors.clone());
    }

    /// Sends this mouse's place on the picture (or that it left).
    fn point(&mut self, now: Instant) {
        let point = self.placement().and_then(|(picture, video)| {
            let mut at = POINT::default();
            // SAFETY: fills `at`.
            unsafe { GetCursorPos(&mut at) }.ok()?;
            if !over(video, at) {
                return None;
            }
            Point::on(picture, at.x, at.y)
        });
        match point {
            Some(point) => {
                if self.pointer.due(&point, now) {
                    self.pointing = true;
                    self.send(Message::Pointer(point));
                }
            }
            None if self.pointing => {
                self.pointing = false;
                self.pointer.reset();
                self.send(Message::Gone);
            }
            None => {}
        }
    }

    /// The picture inside the video window (screen pixels) and the window,
    /// while it is showing.
    fn placement(&self) -> Option<(RECT, isize)> {
        let (video, size) = (*self.view.lock().unwrap())?;
        let hwnd = HWND(video as *mut _);
        // SAFETY: queries only; a stale handle answers false or fails.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return None;
            }
            let mut client = RECT::default();
            GetClientRect(hwnd, &mut client).ok()?;
            let mut origin = POINT::default();
            if !ClientToScreen(hwnd, &mut origin).as_bool() {
                return None;
            }
            let area = RECT {
                left: origin.x,
                top: origin.y,
                right: origin.x + client.right,
                bottom: origin.y + client.bottom,
            };
            Some((picture_rect(area, size), video))
        }
    }

    fn send(&self, message: Message) {
        if self.outbox.send(message).is_ok() {
            self.waker.wake();
        }
    }
}

/// Whether `at` is on the video window (not on something covering it).
fn over(video: isize, at: POINT) -> bool {
    super::overlay::on_video(video, at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::UpdateWindow;
    use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, SW_SHOWNOACTIVATE, ShowWindow, WINDOW_EX_STYLE, WS_CHILD,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
    };
    use windows::core::w;

    /// The app embeds the video as a disabled child (its clicks go to the
    /// app), and a disabled window is skipped by `WindowFromPoint`: a point
    /// on it must still count as over the video. Own windows only (a small
    /// topmost one, gone at the end); needs a desktop.
    #[test]
    #[ignore = "creates windows on the desktop"]
    fn a_disabled_embedded_video_still_counts() {
        // SAFETY: plain window calls on windows this test creates and destroys.
        unsafe {
            let app = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("BUTTON"),
                w!("nitra cursor test"),
                WS_POPUP | WS_VISIBLE,
                100,
                100,
                300,
                200,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let video = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!(""),
                WS_CHILD | WS_VISIBLE,
                50,
                40,
                200,
                120,
                Some(app),
                None,
                None,
                None,
            )
            .unwrap();
            let _ = ShowWindow(app, SW_SHOWNOACTIVATE);
            let _ = UpdateWindow(app);
            let middle = POINT { x: 250, y: 200 };
            let outside = POINT { x: 110, y: 110 };
            let enabled = over(video.0 as isize, middle);
            let _ = EnableWindow(video, false);
            let disabled = over(video.0 as isize, middle);
            let beside = over(video.0 as isize, outside);
            let _ = DestroyWindow(app);
            assert!(enabled, "enabled video");
            assert!(disabled, "disabled video");
            assert!(!beside, "beside the video, on the app");
        }
    }
}
