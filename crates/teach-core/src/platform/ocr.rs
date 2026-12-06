use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::HSTRING;

use super::Rect;
use super::capture::{masked, union};
use crate::fold;

const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OcrError {
    OcrTimeout,
    Failed(String),
}

pub fn choose_language(available: &[String]) -> &'static str {
    if available.iter().any(|t| t.eq_ignore_ascii_case("vi-VN")) { "vi-VN" } else { "en-US" }
}

fn levenshtein(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i];
        for j in 1..=b.len() {
            let sub = prev[j - 1] + (a[i - 1] != b[j - 1]) as usize;
            cur.push(sub.min(prev[j] + 1).min(cur[j - 1] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Best OCR word/line for `label`: equal after `fold`, else the closest within one edit per
/// 4 characters of the folded label (the rule measured in M0 0.6b). Ties keep the first item.
pub fn find_label<'a>(items: &'a [(String, Rect)], label: &str) -> Option<&'a (String, Rect)> {
    let f = fold(label);
    let allow = f.chars().count().div_ceil(4);
    items
        .iter()
        .map(|it| (levenshtein(&fold(&it.0), &f), it))
        .filter(|(d, _)| *d <= allow)
        .min_by_key(|(d, _)| *d)
        .map(|(_, it)| it)
}

fn engine() -> Result<OcrEngine, String> {
    let tags: Vec<String> = OcrEngine::AvailableRecognizerLanguages()
        .map_err(|e| e.message())?
        .into_iter()
        .filter_map(|l| l.LanguageTag().ok())
        .map(|t| t.to_string())
        .collect();
    let tag = choose_language(&tags);
    let lang = Language::CreateLanguage(&HSTRING::from(tag)).map_err(|e| e.message())?;
    OcrEngine::TryCreateFromLanguage(&lang).map_err(|_| format!("no OCR engine for {tag}"))
}

fn recognize(target: isize, point: (i32, i32), radius: i32, masks: &[Rect]) -> Result<Vec<(String, Rect)>, String> {
    let engine = engine()?;
    let max = OcrEngine::MaxImageDimension().unwrap_or(0) as i32;
    let radius = if max > 0 { radius.min(max / 2) } else { radius };
    let square = Rect {
        left: point.0.saturating_sub(radius),
        top: point.1.saturating_sub(radius),
        right: point.0.saturating_add(radius),
        bottom: point.1.saturating_add(radius),
    };
    let (img, region) = masked(target, Some(square), masks)?;
    let (width, height) = (img.width() as i32, img.height() as i32);
    let mut pix = img.into_raw();
    pix.as_chunks_mut::<4>().0.iter_mut().for_each(|px| px.swap(0, 2));
    let ocr = || -> windows::core::Result<Vec<(String, Rect)>> {
        let dw = DataWriter::new()?;
        dw.WriteBytes(&pix)?;
        let bmp = SoftwareBitmap::Create(BitmapPixelFormat::Bgra8, width, height)?;
        bmp.CopyFromBuffer(&dw.DetachBuffer()?)?;
        let res = engine.RecognizeAsync(&bmp)?.join()?;
        let mut out = Vec::new();
        for line in res.Lines()? {
            let mut words = Vec::new();
            for word in line.Words()? {
                let b = word.BoundingRect()?;
                let r = Rect {
                    left: region.left + b.X as i32,
                    top: region.top + b.Y as i32,
                    right: region.left + (b.X + b.Width) as i32,
                    bottom: region.top + (b.Y + b.Height) as i32,
                };
                out.push((word.Text()?.to_string(), r));
                words.push(r);
            }
            if let Some(r) = union(&words) {
                out.push((line.Text()?.to_string(), r));
            }
        }
        Ok(out)
    };
    ocr().map_err(|e| e.message())
}

/// OCR of the square region of half-size `radius` px around screen point `point`, restricted to the
/// windows of `target`'s process with other processes' windows and `masks` blacked out (same rules as
/// `capture_window`). Returns every recognized word and line with its screen-coordinate rect. Language is
/// vi-VN when installed, else en-US. Gives up after 5 s with `OcrError::OcrTimeout` (FR-004).
pub fn ocr_around(
    target: isize,
    point: (i32, i32),
    radius: i32,
    masks: &[Rect],
) -> Result<Vec<(String, Rect)>, OcrError> {
    if radius <= 0 {
        return Err(OcrError::Failed("radius must be positive".into()));
    }
    let (tx, rx) = mpsc::channel();
    // ponytail: WinRT calls cannot be cancelled; a timed-out worker thread is left to finish and its result dropped.
    let masks = masks.to_vec();
    std::thread::spawn(move || {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let _ = tx.send(recognize(target, point, radius, &masks));
    });
    match rx.recv_timeout(TIMEOUT) {
        Ok(r) => r.map_err(OcrError::Failed),
        Err(RecvTimeoutError::Timeout) => Err(OcrError::OcrTimeout),
        Err(RecvTimeoutError::Disconnected) => Err(OcrError::Failed("ocr worker panicked".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(t: &str) -> (String, Rect) {
        (t.to_string(), Rect { left: 0, top: 0, right: 1, bottom: 1 })
    }

    #[test]
    fn language_choice() {
        let tags = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(choose_language(&tags(&["en-US", "zh-Hans-CN"])), "en-US");
        assert_eq!(choose_language(&tags(&["en-US", "vi-VN"])), "vi-VN");
        assert_eq!(choose_language(&tags(&["VI-vn"])), "vi-VN");
        assert_eq!(choose_language(&[]), "en-US");
    }

    #[test]
    fn find_label_folds_diacritics_and_case() {
        let items = [item("Hủy"), item("Xoa don hang"), item("Luu")];
        assert_eq!(find_label(&items, "Xoá đơn hàng").unwrap().0, "Xoa don hang");
        assert_eq!(find_label(&items, "LƯU").unwrap().0, "Luu");
    }

    #[test]
    fn find_label_allows_one_edit_per_four_chars_and_prefers_closest() {
        let items = [item("Thanh toan"), item("Thanh toán")];
        assert_eq!(find_label(&items, "thanh toán").unwrap().0, "Thanh toan");
        assert!(find_label(&[item("Thanh t0an")], "Thanh toán").is_some());
        assert!(find_label(&[item("Txxxx xxxx")], "Thanh toán").is_none());
    }

    #[test]
    fn find_label_none() {
        assert!(find_label(&[], "Lưu").is_none());
        assert!(find_label(&[item("Đóng chương trình")], "Lưu").is_none());
    }
}
