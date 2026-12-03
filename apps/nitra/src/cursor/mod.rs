//! Cursors over a shared screen, sent as small messages beside the video
//! (`transport::Lane`), never drawn into it:
//!
//! - the sharer's own cursor ("light" mode): its position and picture;
//! - the viewers' cursors (when the sharer turns them on): each viewer sends
//!   where its mouse is over the picture; the sharer shows them on its screen
//!   and passes them on, so every viewer sees the others (not itself).
//!
//! Positions are fractions of the encoded picture (0..=65535 on each axis),
//! so they survive any scaling: each side maps them through the black bars
//! of its own picture ([`present::letterbox`]) to its own screen.
//!
//! Wire format (little endian), first byte the kind:
//!
//! ```text
//! viewer -> sharer   POINTER  1, x u16, y u16                        live
//!                    GONE     2                                      live
//! sharer -> viewer   CURSORS  3, seq u32, n u8, n x (slot u8, x u16,
//!                             y u16, image u32)                      live
//!                    SETTINGS 10, flags u8 (bit 0: viewers' cursors) reliable
//!                    NAME     11, slot u8, UTF-8 name                reliable
//!                    IMAGE    12, id u32, hot x u16, hot y u16,
//!                             width u16, height u16, BGRA premultiplied reliable
//!                    END      20                                     reliable
//! ```
//!
//! END is not about cursors: it tells a viewer that the share ended on
//! purpose, so it stops at once instead of waiting out the room's grace
//! (`room::STOP_GRACE`). It shares the lanes and the kind byte with the
//! cursor messages; an older viewer ignores it as unknown.
//!
//! Slot 0 is the sharer; viewers get 1..=255. Image 0 is the plain arrow
//! (drawn in the slot's color).

pub mod host;
pub mod overlay;
pub mod shape;
pub mod viewer;

use std::time::{Duration, Instant};

use windows::Win32::Foundation::RECT;

/// At most this many position messages a second, each way.
pub const RATE: u32 = 30;
/// Positions are repeated this often while nothing moves (a lost one is
/// replaced; the other side forgets a cursor after [`FORGET_AFTER`]).
pub const KEEP_ALIVE: Duration = Duration::from_secs(1);
/// A cursor not heard of for this long is taken away.
pub const FORGET_AFTER: Duration = Duration::from_secs(3);
/// Largest cursor picture sent (a side; bigger ones fall back to the arrow).
pub const MAX_IMAGE_SIDE: u16 = 96;
/// Longest name sent, in bytes.
const MAX_NAME: usize = 48;

/// How the sharer's own cursor reaches viewers.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum OwnCursor {
    /// Not shown.
    Hidden,
    /// Sent as messages (position and picture): costs almost nothing.
    #[default]
    Light,
    /// Drawn into the video by the capture: exact (animated cursors too),
    /// but each movement makes a new frame to encode.
    Image,
}

impl OwnCursor {
    pub fn to_u8(self) -> u8 {
        match self {
            OwnCursor::Hidden => 0,
            OwnCursor::Light => 1,
            OwnCursor::Image => 2,
        }
    }

    pub fn from_u8(value: u8) -> Self {
        match value {
            0 => OwnCursor::Hidden,
            2 => OwnCursor::Image,
            _ => OwnCursor::Light,
        }
    }
}

/// A position on the picture: fractions of its width and height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub x: u16,
    pub y: u16,
}

impl Point {
    /// `(x, y)` inside `picture` (screen pixels), if it is inside.
    pub fn on(picture: RECT, x: i32, y: i32) -> Option<Self> {
        let (width, height) = (picture.right - picture.left, picture.bottom - picture.top);
        if width <= 0 || height <= 0 {
            return None;
        }
        let (dx, dy) = (x - picture.left, y - picture.top);
        if !(0..width).contains(&dx) || !(0..height).contains(&dy) {
            return None;
        }
        let scale = |d: i32, size: i32| ((d as f64 + 0.5) / size as f64 * 65535.0).round() as u16;
        Some(Self {
            x: scale(dx, width),
            y: scale(dy, height),
        })
    }

    /// Where this point is on `picture` (screen pixels, fractional).
    pub fn at(self, picture: RECT) -> (f64, f64) {
        let (width, height) = (picture.right - picture.left, picture.bottom - picture.top);
        (
            picture.left as f64 + f64::from(self.x) / 65535.0 * width as f64,
            picture.top as f64 + f64::from(self.y) / 65535.0 * height as f64,
        )
    }
}

/// Where the picture is on screen: the content of `content_size` drawn
/// letterboxed into `target` (screen pixels), as both the encoder (a
/// window that changed shape gets black bars) and the viewer do.
pub fn picture_rect(target: RECT, content_size: (u32, u32)) -> RECT {
    let size = (
        (target.right - target.left).max(0) as u32,
        (target.bottom - target.top).max(0) as u32,
    );
    let inner = present::letterbox(content_size, size);
    RECT {
        left: target.left + inner.left,
        top: target.top + inner.top,
        right: target.left + inner.right,
        bottom: target.top + inner.bottom,
    }
}

/// One cursor to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    pub slot: u8,
    pub point: Point,
    /// A picture sent with [`Message::Image`], or 0 for the arrow.
    pub image: u32,
}

/// A cursor picture: premultiplied BGRA, `hotspot` the pixel that points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub id: u32,
    pub hotspot: (u16, u16),
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u8>,
}

/// A shrunk cursor picture is never smaller than this share of its size
/// (it must stay visible over a small video).
pub const MIN_ZOOM: f64 = 0.4;

impl Image {
    /// This picture at `zoom` of its size (kept within `MIN_ZOOM..=1`:
    /// never larger than the sharer's), each pixel the average of those it
    /// covers (right for premultiplied alpha), the hotspot moved with it.
    pub fn shrunk(&self, zoom: f64) -> Image {
        let zoom = zoom.clamp(MIN_ZOOM, 1.0);
        let (w, h) = (usize::from(self.width), usize::from(self.height));
        let side = |v: usize| ((v as f64 * zoom).round() as usize).clamp(1, v);
        let (tw, th) = (side(w), side(h));
        if (tw, th) == (w, h) {
            return self.clone();
        }
        let mut pixels = vec![0; tw * th * 4];
        for ty in 0..th {
            let (y0, y1) = (ty * h / th, ((ty + 1) * h).div_ceil(th));
            for tx in 0..tw {
                let (x0, x1) = (tx * w / tw, ((tx + 1) * w).div_ceil(tw));
                let mut sum = [0u32; 4];
                for y in y0..y1 {
                    for x in x0..x1 {
                        let p = &self.pixels[(y * w + x) * 4..][..4];
                        for (s, &v) in sum.iter_mut().zip(p) {
                            *s += u32::from(v);
                        }
                    }
                }
                let count = ((y1 - y0) * (x1 - x0)) as u32;
                let out = &mut pixels[(ty * tw + tx) * 4..][..4];
                for (o, s) in out.iter_mut().zip(sum) {
                    *o = ((s + count / 2) / count) as u8;
                }
            }
        }
        let at = |v: u16, from: usize, to: usize| ((usize::from(v) * to / from).min(to - 1)) as u16;
        Image {
            id: self.id,
            hotspot: (at(self.hotspot.0, w, tw), at(self.hotspot.1, h, th)),
            width: tw as u16,
            height: th as u16,
            pixels,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    Pointer(Point),
    Gone,
    Cursors {
        seq: u32,
        cursors: Vec<Shown>,
    },
    Settings {
        viewers: bool,
    },
    Name {
        slot: u8,
        name: String,
    },
    Image(Image),
    /// The share ended on purpose (see the module docs).
    End,
}

const POINTER: u8 = 1;
const GONE: u8 = 2;
const CURSORS: u8 = 3;
const SETTINGS: u8 = 10;
const NAME: u8 = 11;
const IMAGE: u8 = 12;
const END: u8 = 20;

impl Message {
    /// Which lane it travels on.
    pub fn lane(&self) -> transport::Lane {
        match self {
            Message::Pointer(_) | Message::Gone | Message::Cursors { .. } => transport::Lane::Live,
            _ => transport::Lane::Reliable,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Message::Pointer(point) => {
                out.push(POINTER);
                put_point(&mut out, *point);
            }
            Message::Gone => out.push(GONE),
            Message::Cursors { seq, cursors } => {
                out.push(CURSORS);
                out.extend_from_slice(&seq.to_le_bytes());
                let cursors = &cursors[..cursors.len().min(255)];
                out.push(cursors.len() as u8);
                for c in cursors {
                    out.push(c.slot);
                    put_point(&mut out, c.point);
                    out.extend_from_slice(&c.image.to_le_bytes());
                }
            }
            Message::Settings { viewers } => {
                out.push(SETTINGS);
                out.push(u8::from(*viewers));
            }
            Message::Name { slot, name } => {
                out.push(NAME);
                out.push(*slot);
                out.extend_from_slice(truncate(name, MAX_NAME).as_bytes());
            }
            Message::Image(image) => {
                out.push(IMAGE);
                out.extend_from_slice(&image.id.to_le_bytes());
                for value in [image.hotspot.0, image.hotspot.1, image.width, image.height] {
                    out.extend_from_slice(&value.to_le_bytes());
                }
                out.extend_from_slice(&image.pixels);
            }
            Message::End => out.push(END),
        }
        out
    }

    /// Reads a message; anything malformed (or from a newer app) is None.
    pub fn decode(data: &[u8]) -> Option<Self> {
        let (&kind, rest) = data.split_first()?;
        let mut r = Reader(rest);
        let message = match kind {
            POINTER => Message::Pointer(r.point()?),
            GONE => Message::Gone,
            END => Message::End,
            CURSORS => {
                let seq = r.u32()?;
                let n = r.u8()?;
                let mut cursors = Vec::with_capacity(usize::from(n));
                for _ in 0..n {
                    cursors.push(Shown {
                        slot: r.u8()?,
                        point: r.point()?,
                        image: r.u32()?,
                    });
                }
                Message::Cursors { seq, cursors }
            }
            SETTINGS => Message::Settings {
                viewers: r.u8()? & 1 == 1,
            },
            NAME => {
                let slot = r.u8()?;
                let name = std::str::from_utf8(r.rest()).ok()?;
                Message::Name {
                    slot,
                    name: truncate(name, MAX_NAME).to_owned(),
                }
            }
            IMAGE => {
                let id = r.u32()?;
                let hotspot = (r.u16()?, r.u16()?);
                let (width, height) = (r.u16()?, r.u16()?);
                if id == 0
                    || width == 0
                    || height == 0
                    || width > MAX_IMAGE_SIDE
                    || height > MAX_IMAGE_SIDE
                    || hotspot.0 >= width
                    || hotspot.1 >= height
                {
                    return None;
                }
                let pixels = r.rest();
                if pixels.len() != usize::from(width) * usize::from(height) * 4 {
                    return None;
                }
                Message::Image(Image {
                    id,
                    hotspot,
                    width,
                    height,
                    pixels: pixels.to_vec(),
                })
            }
            _ => return None,
        };
        Some(message)
    }
}

fn put_point(out: &mut Vec<u8>, point: Point) {
    out.extend_from_slice(&point.x.to_le_bytes());
    out.extend_from_slice(&point.y.to_le_bytes());
}

/// `text` cut to at most `max` bytes on a character boundary.
fn truncate(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*head)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take::<1>().map(|[b]| b)
    }

    fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }

    fn point(&mut self) -> Option<Point> {
        Some(Point {
            x: self.u16()?,
            y: self.u16()?,
        })
    }

    fn rest(&mut self) -> &[u8] {
        std::mem::take(&mut self.0)
    }
}

/// When to send the next position: at most [`RATE`] a second, right away
/// after a pause, and a repeat every [`KEEP_ALIVE`] while unchanged.
#[derive(Debug)]
pub struct Pacer<T> {
    last: Option<T>,
    sent_at: Option<Instant>,
}

impl<T> Default for Pacer<T> {
    fn default() -> Self {
        Self {
            last: None,
            sent_at: None,
        }
    }
}

impl<T: PartialEq + Clone> Pacer<T> {
    /// Whether `value` should go out now (it is then remembered as sent).
    pub fn due(&mut self, value: &T, now: Instant) -> bool {
        let since = self.sent_at.map(|t| now.saturating_duration_since(t));
        let changed = self.last.as_ref() != Some(value);
        let due = match since {
            None => true,
            // A quarter of slack: the threads tick every whole millisecond
            // (33 ms), just under 1/RATE, and must not skip every other tick.
            Some(since) if changed => since >= Duration::from_secs(1) / RATE * 3 / 4,
            Some(since) => since >= KEEP_ALIVE,
        };
        if due {
            self.last = Some(value.clone());
            self.sent_at = Some(now);
        }
        due
    }

    /// Forgets what was sent (the next value goes out at once).
    pub fn reset(&mut self) {
        self.last = None;
        self.sent_at = None;
    }
}

/// The color of slot `slot` (RGB), the same on every PC.
pub fn color(slot: u8) -> (u8, u8, u8) {
    const PALETTE: [(u8, u8, u8); 8] = [
        (0x3b, 0x82, 0xf6), // blue
        (0xef, 0x44, 0x44), // red
        (0x22, 0xc5, 0x5e), // green
        (0xf5, 0x9e, 0x0b), // amber
        (0xa8, 0x55, 0xf7), // purple
        (0xec, 0x48, 0x99), // pink
        (0x14, 0xb8, 0xa6), // teal
        (0xf9, 0x73, 0x16), // orange
    ];
    PALETTE[usize::from(slot) % PALETTE.len()]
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
    fn cursor_pictures_shrink_with_the_video() {
        // 4x4: the left half white (opaque), the right half clear.
        let mut pixels = Vec::new();
        for _ in 0..4 {
            pixels.extend_from_slice(&[255; 8]);
            pixels.extend_from_slice(&[0; 8]);
        }
        let image = Image {
            id: 5,
            hotspot: (3, 2),
            width: 4,
            height: 4,
            pixels,
        };
        let half = image.shrunk(0.5);
        assert_eq!((half.width, half.height, half.id), (2, 2, 5));
        assert_eq!(half.hotspot, (1, 1));
        assert_eq!(half.pixels, [[255; 4], [0; 4], [255; 4], [0; 4]].concat());
        // Never larger, never below MIN_ZOOM.
        assert_eq!(image.shrunk(1.7), image);
        assert_eq!(image.shrunk(0.01).width, 2);
        // An odd size: pixels averaged over what each covers.
        let three = image.shrunk(0.75);
        assert_eq!((three.width, three.height), (3, 3));
        assert_eq!(&three.pixels[..4], &[255; 4]);
        assert_eq!(&three.pixels[4..8], &[128; 4]);
        assert_eq!(&three.pixels[8..12], &[0; 4]);
    }

    #[test]
    fn messages_survive_the_wire() {
        let messages = [
            Message::Pointer(Point { x: 1, y: 65535 }),
            Message::Gone,
            Message::Cursors {
                seq: 7,
                cursors: vec![
                    Shown {
                        slot: 0,
                        point: Point { x: 10, y: 20 },
                        image: 3,
                    },
                    Shown {
                        slot: 2,
                        point: Point { x: 30, y: 40 },
                        image: 0,
                    },
                ],
            },
            Message::Settings { viewers: true },
            Message::Name {
                slot: 4,
                name: "Ark".into(),
            },
            Message::Image(Image {
                id: 9,
                hotspot: (1, 2),
                width: 2,
                height: 3,
                pixels: vec![5; 24],
            }),
            Message::End,
        ];
        assert_eq!(Message::End.lane(), transport::Lane::Reliable);
        for message in messages {
            assert_eq!(Message::decode(&message.encode()), Some(message.clone()));
        }
    }

    #[test]
    fn malformed_messages_are_refused() {
        assert_eq!(Message::decode(&[]), None);
        assert_eq!(Message::decode(&[99]), None);
        assert_eq!(Message::decode(&[POINTER, 1]), None);
        assert_eq!(Message::decode(&[CURSORS, 0, 0, 0, 0, 2, 1]), None);
        // An image whose pixels do not match its size, or too large.
        let mut image = Message::Image(Image {
            id: 1,
            hotspot: (0, 0),
            width: 2,
            height: 2,
            pixels: vec![0; 16],
        })
        .encode();
        image.pop();
        assert_eq!(Message::decode(&image), None);
        let big = Message::Image(Image {
            id: 1,
            hotspot: (0, 0),
            width: MAX_IMAGE_SIDE + 1,
            height: 1,
            pixels: vec![0; usize::from(MAX_IMAGE_SIDE + 1) * 4],
        })
        .encode();
        assert_eq!(Message::decode(&big), None);
    }

    #[test]
    fn names_are_cut_on_a_character_boundary() {
        let long = "é".repeat(40);
        let Some(Message::Name { name, .. }) = Message::decode(
            &Message::Name {
                slot: 1,
                name: long,
            }
            .encode(),
        ) else {
            panic!("not a name");
        };
        assert!(name.len() <= MAX_NAME && name.chars().all(|c| c == 'é'));
    }

    #[test]
    fn points_map_both_ways_through_any_picture() {
        let picture = rect(100, 50, 1380, 770); // 1280x720 at (100, 50)
        let point = Point::on(picture, 740, 410).unwrap();
        let (x, y) = point.at(picture);
        assert!(
            (x - 740.5).abs() < 0.6 && (y - 410.5).abs() < 0.6,
            "{x}, {y}"
        );
        // The same fractions on a picture of another size.
        let (x, y) = point.at(rect(0, 0, 1920, 1080));
        assert!(
            (x - 960.0).abs() < 1.6 && (y - 540.0).abs() < 1.6,
            "{x}, {y}"
        );
        assert_eq!(Point::on(picture, 99, 410), None);
        assert_eq!(Point::on(picture, 1380, 410), None);
        assert_eq!(Point::on(rect(0, 0, 0, 0), 0, 0), None);
    }

    #[test]
    fn the_picture_sits_inside_its_black_bars() {
        // A 4:3 window shown in a 16:9 area: bars left and right.
        let picture = picture_rect(rect(10, 20, 1930, 1100), (1440, 1080));
        assert_eq!((picture.left, picture.right), (10 + 240, 10 + 240 + 1440));
        assert_eq!((picture.top, picture.bottom), (20, 1100));
    }

    #[test]
    fn the_pacer_limits_the_rate_and_repeats_while_still() {
        let start = Instant::now();
        let mut pacer = Pacer::default();
        assert!(pacer.due(&1, start));
        // A change sooner than 1/RATE waits.
        assert!(!pacer.due(&2, start + Duration::from_millis(10)));
        // A tick of 33 ms is enough (just under 1/RATE).
        assert!(pacer.due(&2, start + Duration::from_millis(33)));
        // Unchanged: only the keep-alive.
        assert!(!pacer.due(&2, start + Duration::from_millis(500)));
        assert!(pacer.due(&2, start + Duration::from_millis(1100)));
        pacer.reset();
        assert!(pacer.due(&2, start + Duration::from_millis(1101)));
    }

    #[test]
    fn own_cursor_modes_round_trip() {
        for mode in [OwnCursor::Hidden, OwnCursor::Light, OwnCursor::Image] {
            assert_eq!(OwnCursor::from_u8(mode.to_u8()), mode);
        }
    }
}
