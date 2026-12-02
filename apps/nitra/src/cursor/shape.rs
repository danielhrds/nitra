//! The sharer's own cursor: where it is and what it looks like. The
//! picture is read once per cursor handle (the system shares one handle per
//! shape, so this is once per shape in practice) and sent once; positions
//! then name it by id.

use std::collections::HashMap;

use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HBITMAP, HDC, HGDIOBJ, ReleaseDC,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetIconInfo, HCURSOR, HICON, ICONINFO,
};

use super::{Image, MAX_IMAGE_SIDE};

/// Pictures kept (and remembered by viewers); more start over.
const MAX_IMAGES: usize = 64;

/// The cursor right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
    /// Screen pixels (physical; the app is per-monitor DPI aware).
    pub x: i32,
    pub y: i32,
    /// Its picture's id (0: the arrow, when the picture could not be read).
    pub image: u32,
}

#[derive(Debug, Default)]
pub struct CursorReader {
    /// Handle -> picture id (0 when unreadable).
    ids: HashMap<isize, u32>,
    /// Every picture read so far (sent to viewers who join later).
    images: Vec<Image>,
    /// Read since the last `take_new`.
    new: Vec<Image>,
    next_id: u32,
}

impl CursorReader {
    /// The cursor, if it is showing (games often hide it).
    pub fn read(&mut self) -> Option<Seen> {
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` has its size set, as the call requires.
        unsafe { GetCursorInfo(&mut info) }.ok()?;
        if info.flags.0 & CURSOR_SHOWING.0 == 0 || info.hCursor.is_invalid() {
            return None;
        }
        let POINT { x, y } = info.ptScreenPos;
        Some(Seen {
            x,
            y,
            image: self.id_of(info.hCursor),
        })
    }

    /// Pictures read since the last call (to send to every viewer).
    pub fn take_new(&mut self) -> Vec<Image> {
        std::mem::take(&mut self.new)
    }

    /// Every picture known (for a viewer who just joined).
    pub fn images(&self) -> &[Image] {
        &self.images
    }

    fn id_of(&mut self, cursor: HCURSOR) -> u32 {
        let key = cursor.0 as isize;
        if let Some(&id) = self.ids.get(&key) {
            return id;
        }
        if self.images.len() >= MAX_IMAGES {
            // Ids keep growing, so a viewer never confuses an old picture
            // with a new one; it drops the oldest it holds the same way.
            self.ids.clear();
            self.images.clear();
        }
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = match read_image(cursor, self.next_id) {
            Some(image) => {
                self.images.push(image.clone());
                self.new.push(image);
                self.next_id
            }
            None => 0,
        };
        self.ids.insert(key, id);
        id
    }
}

/// The picture of `cursor` as premultiplied BGRA, if it can be read and is
/// small enough.
fn read_image(cursor: HCURSOR, id: u32) -> Option<Image> {
    let mut info = ICONINFO::default();
    // SAFETY: a cursor handle is an icon handle; `info` receives two
    // bitmaps that this function deletes below.
    unsafe { GetIconInfo(HICON(cursor.0), &mut info) }.ok()?;
    let result = picture(&info, id);
    // SAFETY: the bitmaps GetIconInfo made for us (a null color one is fine).
    unsafe {
        let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
        }
    }
    result
}

fn picture(info: &ICONINFO, id: u32) -> Option<Image> {
    let mask_size = bitmap_size(info.hbmMask)?;
    let color = !info.hbmColor.is_invalid();
    // A monochrome cursor's mask is twice as tall: AND mask over XOR mask.
    let (width, height) = if color {
        bitmap_size(info.hbmColor)?
    } else {
        (mask_size.0, mask_size.1 / 2)
    };
    if width <= 0
        || height <= 0
        || width > i32::from(MAX_IMAGE_SIDE)
        || height > i32::from(MAX_IMAGE_SIDE)
    {
        return None;
    }
    // SAFETY: the screen DC, released below.
    let dc = unsafe { GetDC(None) };
    let mask = pixels(dc, info.hbmMask, mask_size.0, mask_size.1);
    let colors = color.then(|| pixels(dc, info.hbmColor, width, height));
    // SAFETY: the DC from GetDC above.
    unsafe { ReleaseDC(None, dc) };
    let mask = mask?;
    let pixels = match colors {
        Some(colors) => from_color(&colors?, &mask),
        None => from_monochrome(&mask, (width * height) as usize),
    };
    let hotspot = (
        (info.xHotspot as u16).min(width as u16 - 1),
        (info.yHotspot as u16).min(height as u16 - 1),
    );
    Some(Image {
        id,
        hotspot,
        width: width as u16,
        height: height as u16,
        pixels,
    })
}

fn bitmap_size(bitmap: HBITMAP) -> Option<(i32, i32)> {
    let mut bm = BITMAP::default();
    // SAFETY: `bm` is a BITMAP and its size is passed.
    let read = unsafe {
        GetObjectW(
            HGDIOBJ(bitmap.0),
            size_of::<BITMAP>() as i32,
            Some((&raw mut bm).cast()),
        )
    };
    (read != 0).then_some((bm.bmWidth, bm.bmHeight))
}

/// `bitmap` as top-down 32-bit BGRA (a monochrome one comes out as black
/// and white).
fn pixels(dc: HDC, bitmap: HBITMAP, width: i32, height: i32) -> Option<Vec<u8>> {
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut out = vec![0u8; (width * height * 4) as usize];
    // SAFETY: `out` holds `height` rows of `width` 32-bit pixels, as
    // described by `info`.
    let lines = unsafe {
        GetDIBits(
            dc,
            bitmap,
            0,
            height as u32,
            Some(out.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        )
    };
    (lines == height).then_some(out)
}

/// A color cursor: its own alpha if it has one, else opaque where the AND
/// mask is black.
fn from_color(colors: &[u8], mask: &[u8]) -> Vec<u8> {
    let has_alpha = colors.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
    let mut out = Vec::with_capacity(colors.len());
    for (i, p) in colors.as_chunks::<4>().0.iter().enumerate() {
        let alpha = if has_alpha {
            p[3]
        } else if mask.get(i * 4).is_some_and(|&m| m == 0) {
            255
        } else {
            0
        };
        let premultiply = |c: u8| (u16::from(c) * u16::from(alpha) / 255) as u8;
        out.extend_from_slice(&[
            premultiply(p[0]),
            premultiply(p[1]),
            premultiply(p[2]),
            alpha,
        ]);
    }
    out
}

/// A monochrome cursor from its AND and XOR masks (`count` pixels each):
/// AND white is transparent (or inverting, drawn black here, since a
/// picture cannot invert what is under it); otherwise XOR picks white or
/// black.
fn from_monochrome(mask: &[u8], count: usize) -> Vec<u8> {
    let (and, xor) = mask.split_at((count * 4).min(mask.len()));
    let mut out = Vec::with_capacity(count * 4);
    for i in 0..count {
        let and_white = and.get(i * 4).is_some_and(|&v| v != 0);
        let xor_white = xor.get(i * 4).is_some_and(|&v| v != 0);
        let pixel = match (and_white, xor_white) {
            (true, false) => [0, 0, 0, 0],
            (false, true) => [255, 255, 255, 255],
            _ => [0, 0, 0, 255],
        };
        out.extend_from_slice(&pixel);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monochrome_masks_become_pixels() {
        // Four pixels: transparent, white, black, inverting.
        let white = [255u8, 255, 255, 0];
        let black = [0u8, 0, 0, 0];
        let and = [white, black, black, white].concat();
        let xor = [black, white, black, white].concat();
        let out = from_monochrome(&[and, xor].concat(), 4);
        assert_eq!(
            out,
            [
                [0, 0, 0, 0],
                [255, 255, 255, 255],
                [0, 0, 0, 255],
                [0, 0, 0, 255]
            ]
            .concat()
        );
    }

    #[test]
    fn color_cursors_keep_and_premultiply_their_alpha() {
        let colors = [[200u8, 100, 50, 128], [10, 20, 30, 0]].concat();
        let out = from_color(&colors, &[0; 8]);
        assert_eq!(out, [[100, 50, 25, 128], [0, 0, 0, 0]].concat());
        // Without alpha: the AND mask decides.
        let opaque = [[1u8, 2, 3, 0], [4, 5, 6, 0]].concat();
        let mask = [[0u8, 0, 0, 0], [255, 255, 255, 0]].concat();
        assert_eq!(
            from_color(&opaque, &mask),
            [[1, 2, 3, 255], [0, 0, 0, 0]].concat()
        );
    }

    #[test]
    fn the_system_arrow_can_be_read() {
        use windows::Win32::UI::WindowsAndMessaging::{IDC_ARROW, LoadCursorW};
        // SAFETY: a shared system cursor; nothing to free.
        let arrow = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap();
        let image = read_image(arrow, 1).expect("the arrow's picture");
        assert!(image.width >= 16 && image.height >= 16);
        assert_eq!(
            image.pixels.len(),
            usize::from(image.width) * usize::from(image.height) * 4
        );
        assert!(image.pixels.as_chunks::<4>().0.iter().any(|p| p[3] == 255));
    }
}
