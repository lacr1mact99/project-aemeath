use std::path::Path;

use image::{Rgba, RgbaImage, imageops::FilterType};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::BOOL;

use super::Rect;

pub const MAX_EDGE: u32 = 1920;
const BLACK: Rgba<u8> = Rgba([0, 0, 0, 255]);

struct Win {
    hwnd: HWND,
    pid: u32,
    rect: Rect,
}

pub fn intersect(a: &Rect, b: &Rect) -> Option<Rect> {
    let r = Rect {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    (r.right > r.left && r.bottom > r.top).then_some(r)
}

pub fn union(rects: &[Rect]) -> Option<Rect> {
    rects.iter().copied().reduce(|a, b| Rect {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    })
}

pub fn scaled_dims(w: u32, h: u32) -> (u32, u32) {
    let long = w.max(h);
    if long <= MAX_EDGE {
        return (w, h);
    }
    let s = |v: u32| ((v as u64 * MAX_EDGE as u64 + long as u64 / 2) / long as u64).max(1) as u32;
    (s(w), s(h))
}

pub fn masks_within(bounds: &Rect, rects: &[Rect]) -> Vec<Rect> {
    rects.iter().filter_map(|r| intersect(r, bounds)).collect()
}

fn paint(img: &mut RgbaImage, origin: (i32, i32), r: &Rect) {
    let (w, h) = (img.width() as i32, img.height() as i32);
    for y in r.top.max(origin.1)..r.bottom.min(origin.1 + h) {
        for x in r.left.max(origin.0)..r.right.min(origin.0 + w) {
            img.put_pixel((x - origin.0) as u32, (y - origin.1) as u32, BLACK);
        }
    }
}

fn compose(raw: &RgbaImage, origin: (i32, i32), regions: &[Rect], masks: &[Rect]) -> RgbaImage {
    let mut out = RgbaImage::from_pixel(raw.width(), raw.height(), BLACK);
    let bounds = Rect {
        left: origin.0,
        top: origin.1,
        right: origin.0 + raw.width() as i32,
        bottom: origin.1 + raw.height() as i32,
    };
    for r in masks_within(&bounds, regions) {
        for y in r.top..r.bottom {
            for x in r.left..r.right {
                let (px, py) = ((x - origin.0) as u32, (y - origin.1) as u32);
                out.put_pixel(px, py, *raw.get_pixel(px, py));
            }
        }
    }
    for m in masks {
        paint(&mut out, origin, m);
    }
    out
}

fn pid_of(h: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

fn info(h: HWND) -> Option<Win> {
    unsafe {
        if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
            return None;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut _, 4);
        let mut r = RECT::default();
        let framed =
            DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as *mut _, size_of::<RECT>() as u32);
        if framed.is_err() {
            GetWindowRect(h, &mut r).ok()?;
        }
        if cloaked != 0 || r.right <= r.left || r.bottom <= r.top {
            return None;
        }
        Some(Win { hwnd: h, pid: pid_of(h), rect: Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom } })
    }
}

fn windows_of(pid: u32) -> Vec<Win> {
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
        unsafe { (*(l.0 as *mut Vec<HWND>)).push(h) };
        BOOL(1)
    }
    let mut v: Vec<HWND> = Vec::new();
    unsafe { EnumWindows(Some(cb), LPARAM(&mut v as *mut _ as isize)).ok() };
    v.into_iter().filter_map(info).filter(|w| w.pid == pid).collect()
}

fn occluders(regions: &[Win], pid: u32) -> Vec<Rect> {
    let mut out = Vec::new();
    for w in regions {
        let mut h = w.hwnd;
        loop {
            h = unsafe { GetWindow(h, GW_HWNDPREV) }.unwrap_or_default();
            if h.0.is_null() {
                break;
            }
            if let Some(o) = info(h).filter(|o| o.pid != pid)
                && let Some(r) = intersect(&o.rect, &w.rect)
            {
                out.push(r);
            }
        }
    }
    out
}

const MAX_GRAB_EDGE: i64 = 32_767;

fn grab_dims(r: &Rect) -> Result<(u32, u32), String> {
    let (w, h) = (r.right as i64 - r.left as i64, r.bottom as i64 - r.top as i64);
    if w <= 0 || h <= 0 || w > MAX_GRAB_EDGE || h > MAX_GRAB_EDGE {
        return Err(format!("capture rect out of range: {w}x{h}"));
    }
    Ok((w as u32, h as u32))
}

fn grab_bgra(r: &Rect) -> Result<Vec<u8>, String> {
    let (w, h) = grab_dims(r)?;
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w as i32, h as i32);
        let old = SelectObject(mem, bmp.into());
        let ok = BitBlt(mem, 0, 0, w as i32, h as i32, Some(screen), r.left, r.top, SRCCOPY | CAPTUREBLT);
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; w as usize * h as usize * 4];
        let lines = GetDIBits(mem, bmp, 0, h, Some(buf.as_mut_ptr() as *mut _), &mut bi, DIB_RGB_COLORS);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        ok.map_err(|e| format!("BitBlt: {e}"))?;
        if lines == 0 {
            return Err("GetDIBits returned 0".into());
        }
        buf.as_chunks_mut::<4>().0.iter_mut().for_each(|px| px[3] = 255);
        Ok(buf)
    }
}

/// Pixels of `area` (screen coordinates; the bounding box of the target's process windows when `None`)
/// with everything outside those windows, areas covered by windows of other processes, and every rect in
/// `masks` painted black. Returns the image and its screen origin.
pub(super) fn masked(target: isize, area: Option<Rect>, masks: &[Rect]) -> Result<(RgbaImage, Rect), String> {
    let hwnd = HWND(target as *mut _);
    let pid = pid_of(hwnd);
    let regions = windows_of(pid);
    if !regions.iter().any(|w| w.hwnd == hwnd) {
        return Err("target window not visible".into());
    }
    let rects: Vec<Rect> = regions.iter().map(|w| w.rect).collect();
    let bbox = union(&rects).ok_or("no window rect")?;
    let area = match area {
        Some(a) => intersect(&a, &bbox).ok_or("area outside target windows")?,
        None => bbox,
    };
    let mut rgba = grab_bgra(&area)?;
    rgba.as_chunks_mut::<4>().0.iter_mut().for_each(|px| px.swap(0, 2));
    let (w, h) = grab_dims(&area)?;
    let raw = RgbaImage::from_raw(w, h, rgba).ok_or("bad buffer")?;
    let hidden: Vec<Rect> = occluders(&regions, pid).into_iter().chain(masks.iter().copied()).collect();
    Ok((compose(&raw, (area.left, area.top), &rects, &hidden), area))
}

/// Captures the target window plus the other visible windows of its process (screen coordinates,
/// physical px), blacks out everything outside those windows, areas covered by windows of other
/// processes, and every rect in `masks` (screen coordinates). Writes a PNG to `out` right away,
/// downscaled so the long edge is at most 1920 px. Never captures outside the process windows'
/// bounding box. Returns the PNG dimensions.
pub fn capture_window(target: isize, masks: &[Rect], out: &Path) -> Result<(u32, u32), String> {
    let (img, _) = masked(target, None, masks)?;
    let (w, h) = img.dimensions();
    let (tw, th) = scaled_dims(w, h);
    let img = if (tw, th) == (w, h) { img } else { image::imageops::resize(&img, tw, th, FilterType::Triangle) };
    img.save(out).map_err(|e| format!("save PNG: {e}"))?;
    Ok((tw, th))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(l: i32, t: i32, rt: i32, b: i32) -> Rect {
        Rect { left: l, top: t, right: rt, bottom: b }
    }

    #[test]
    fn intersect_cases() {
        assert_eq!(intersect(&r(0, 0, 10, 10), &r(5, 5, 20, 20)), Some(r(5, 5, 10, 10)));
        assert_eq!(intersect(&r(0, 0, 10, 10), &r(10, 0, 20, 10)), None);
        assert_eq!(intersect(&r(0, 0, 10, 10), &r(2, 2, 3, 3)), Some(r(2, 2, 3, 3)));
    }

    #[test]
    fn union_cases() {
        assert_eq!(union(&[]), None);
        assert_eq!(union(&[r(0, 0, 10, 10), r(-5, 3, 4, 40)]), Some(r(-5, 0, 10, 40)));
    }

    #[test]
    fn scaled_dims_cases() {
        assert_eq!(scaled_dims(1920, 1080), (1920, 1080));
        assert_eq!(scaled_dims(3840, 2160), (1920, 1080));
        assert_eq!(scaled_dims(1000, 3840), (500, 1920));
        assert_eq!(scaled_dims(1, 100_000), (1, 1920));
    }

    #[test]
    fn grab_dims_rejects_empty_inverted_and_huge() {
        assert_eq!(grab_dims(&r(0, 0, 10, 20)), Ok((10, 20)));
        assert!(grab_dims(&r(0, 0, 0, 20)).is_err());
        assert!(grab_dims(&r(10, 0, 0, 20)).is_err());
        assert!(grab_dims(&r(i32::MIN, 0, i32::MAX, 20)).is_err());
    }

    #[test]
    fn masks_within_clips_and_drops() {
        let b = r(100, 100, 200, 200);
        let got = masks_within(&b, &[r(150, 150, 300, 300), r(0, 0, 50, 50)]);
        assert_eq!(got, vec![r(150, 150, 200, 200)]);
    }

    #[test]
    fn compose_keeps_regions_hides_rest_and_masks() {
        let white = Rgba([255, 255, 255, 255]);
        let raw = RgbaImage::from_pixel(10, 10, white);
        let out = compose(&raw, (100, 100), &[r(100, 100, 106, 110)], &[r(102, 102, 104, 104)]);
        assert_eq!(*out.get_pixel(0, 0), white);
        assert_eq!(*out.get_pixel(2, 2), BLACK);
        assert_eq!(*out.get_pixel(3, 3), BLACK);
        assert_eq!(*out.get_pixel(4, 4), white);
        assert_eq!(*out.get_pixel(7, 0), BLACK);
    }
}
