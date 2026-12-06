//! Thứ tự thử selector (data-model §Selector, FR-009, FR-027).
use std::collections::HashMap;

use crate::platform::ocr::{self, OcrError};
use crate::platform::uia::{Condition, ElementInfo, UiaError};
use crate::platform::window::WindowInfo;
use crate::platform::{Desktop, ElementRef, Rect};
use crate::skill::{self, Selector, SelectorForm};

pub struct Resolved {
    pub element: Option<ElementRef>,
    pub info: Option<ElementInfo>,
    pub point: (i32, i32),
    /// `orig:<i>` | `patch:<id>`
    pub selector: String,
    /// Khớp theo vị trí không có `at`: không có phần tử đích để so (FR-049 chỉ kiểm cửa sổ).
    pub position_only: bool,
}

pub enum Resolve {
    Found(Resolved),
    NotFound,
    Ambiguous,
}

pub fn substitute_selector(sel: &Selector, inputs: &HashMap<String, String>) -> Selector {
    let sub = |o: &Option<String>| o.as_ref().map(|s| skill::substitute(s, inputs));
    Selector {
        automation_id: sub(&sel.automation_id),
        role: sub(&sel.role),
        name: sub(&sel.name),
        ocr_text: sub(&sel.ocr_text),
        ..sel.clone()
    }
}

fn center(r: &Rect) -> (i32, i32) {
    ((r.left + r.right) / 2, (r.top + r.bottom) / 2)
}

fn uia_condition(sel: &Selector) -> Condition {
    Condition { automation_id: sel.automation_id.clone(), role: sel.role.clone(), name: sel.name.clone() }
}

/// OCR cả cửa sổ; quá hạn/lỗi → `None` (FR-004: coi như không khớp).
fn ocr_find(d: &dyn Desktop, w: &WindowInfo, label: &str) -> Option<Rect> {
    let r = w.rect;
    let radius = (r.right - r.left).max(r.bottom - r.top);
    match d.ocr_around(w.hwnd, center(&r), radius, &[]) {
        Ok(items) => ocr::find_label(&items, label).map(|(_, rect)| *rect),
        Err(OcrError::OcrTimeout | OcrError::Failed(_)) => None,
    }
}

/// Số phần tử khớp selector không phải vị trí (dùng cho `element_exists`/`element_absent`). OCR lỗi → `None`.
pub fn count_matches(d: &dyn Desktop, w: &WindowInfo, sel: &Selector) -> Result<Option<usize>, UiaError> {
    match sel.form() {
        Some(SelectorForm::AutomationId | SelectorForm::RoleName) => {
            Ok(Some(d.find_all(w.hwnd, &uia_condition(sel))?.len()))
        }
        Some(SelectorForm::OcrText) => {
            let r = w.rect;
            let radius = (r.right - r.left).max(r.bottom - r.top);
            match d.ocr_around(w.hwnd, center(&r), radius, &[]) {
                Ok(items) => {
                    Ok(Some(usize::from(ocr::find_label(&items, sel.ocr_text.as_deref().unwrap_or("")).is_some())))
                }
                Err(_) => Ok(None),
            }
        }
        Some(SelectorForm::Xy) | None => Ok(None),
    }
}

enum One {
    Hit(Resolved),
    Miss,
    Many,
}

fn try_one(d: &dyn Desktop, w: &WindowInfo, sel: &Selector, id: String) -> Result<One, UiaError> {
    match sel.form() {
        Some(SelectorForm::AutomationId | SelectorForm::RoleName) => {
            let mut found = d.find_all(w.hwnd, &uia_condition(sel))?;
            if found.len() > 1 {
                return Ok(One::Many);
            }
            let Some(el) = found.pop() else { return Ok(One::Miss) };
            let info = d.element_info(&el)?;
            let Some(rect) = info.rect else { return Ok(One::Miss) };
            Ok(One::Hit(Resolved {
                point: center(&rect),
                element: Some(el),
                info: Some(info),
                selector: id,
                position_only: false,
            }))
        }
        Some(SelectorForm::OcrText) => {
            let Some(rect) = ocr_find(d, w, sel.ocr_text.as_deref().unwrap_or("")) else { return Ok(One::Miss) };
            let point = center(&rect);
            let (element, info) = element_at(d, point)?;
            Ok(One::Hit(Resolved { point, element, info, selector: id, position_only: false }))
        }
        Some(SelectorForm::Xy) => {
            let [fx, fy] = sel.xy_in_window.unwrap_or_default();
            let r = w.rect;
            let point = (
                r.left + (f64::from(r.right - r.left) * fx).round() as i32,
                r.top + (f64::from(r.bottom - r.top) * fy).round() as i32,
            );
            let (element, info) = element_at(d, point)?;
            match &sel.at {
                None => Ok(One::Hit(Resolved { point, element, info, selector: id, position_only: true })),
                Some(at) => {
                    let same = info.as_ref().is_some_and(|i| {
                        i.role.eq_ignore_ascii_case(&at.role)
                            && at.name.as_ref().is_none_or(|n| crate::fold(n) == crate::fold(&i.name))
                    });
                    if same {
                        Ok(One::Hit(Resolved { point, element, info, selector: id, position_only: false }))
                    } else {
                        Ok(One::Miss)
                    }
                }
            }
        }
        None => Ok(One::Miss),
    }
}

fn element_at(d: &dyn Desktop, (x, y): (i32, i32)) -> Result<(Option<ElementRef>, Option<ElementInfo>), UiaError> {
    match d.element_at(x, y) {
        Ok(el) => {
            let info = d.element_info(&el)?;
            Ok((Some(el), Some(info)))
        }
        Err(UiaError::TargetUnresponsive) => Err(UiaError::TargetUnresponsive),
        Err(UiaError::Failed(_)) => Ok((None, None)),
    }
}

/// Thứ tự thử: selector gốc không phải vị trí (theo thứ tự file) → selector có `patch` (cũ trước, chỉ khi
/// `allow_patch`) → `xy_in_window`. Thành công khi một selector khớp đúng một phần tử.
pub fn resolve(
    d: &dyn Desktop,
    w: &WindowInfo,
    target: &[Selector],
    inputs: &HashMap<String, String>,
    allow_patch: bool,
) -> Result<Resolve, UiaError> {
    let is_xy = |s: &Selector| s.form() == Some(SelectorForm::Xy);
    let originals = target.iter().enumerate().filter(|(_, s)| s.patch.is_none() && !is_xy(s));
    let patches = target.iter().enumerate().filter(|(_, s)| allow_patch && s.patch.is_some());
    let positions = target.iter().enumerate().filter(|(_, s)| s.patch.is_none() && is_xy(s));
    let mut many = false;
    for (i, sel) in originals.chain(patches).chain(positions) {
        let id = match &sel.patch {
            Some(p) => format!("patch:{}", p.id),
            None => format!("orig:{i}"),
        };
        match try_one(d, w, &substitute_selector(sel, inputs), id)? {
            One::Hit(r) => return Ok(Resolve::Found(r)),
            One::Many => many = true,
            One::Miss => {}
        }
    }
    Ok(if many { Resolve::Ambiguous } else { Resolve::NotFound })
}

/// FR-049: `hit` là chính `target` hoặc nằm trong nó.
// ponytail: so bằng role/name/automation_id/khung + tiền tố đường dẫn vai trò, không dùng RuntimeId; thêm RuntimeId vào ElementInfo nếu gặp hai phần tử trùng hết các trường này.
pub fn same_or_within(target: &ElementInfo, hit: &ElementInfo) -> bool {
    let same = hit.role == target.role
        && hit.name == target.name
        && hit.automation_id == target.automation_id
        && hit.rect == target.rect;
    let inside = match (target.rect, hit.rect) {
        (Some(t), Some(h)) => h.left >= t.left && h.top >= t.top && h.right <= t.right && h.bottom <= t.bottom,
        _ => false,
    };
    same || (inside && hit.path.len() > target.path.len() && hit.path.starts_with(&target.path))
}
