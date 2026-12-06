pub mod capture;
pub mod hooks;
pub mod input;
pub mod keys;
pub mod ocr;
pub mod system;
pub mod uia;
pub mod window;

use std::any::Any;
use std::path::Path;
use std::time::Duration;

pub use system::SystemDesktop;

use input::{Dispatch, Gate, InputBlocked, Op};
use ocr::OcrError;
use uia::{Condition, ElementInfo, UiaError};
use window::{FindResult, WindowInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn from_xywh([x, y, w, h]: [i32; 4]) -> Rect {
        Rect { left: x, top: y, right: x.saturating_add(w), bottom: y.saturating_add(h) }
    }

    /// `[x, y, w, h]`, the form stored in traces and skills.
    pub fn to_xywh(self) -> [i32; 4] {
        [self.left, self.top, self.right - self.left, self.bottom - self.top]
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

/// Opaque handle to a UI element, valid only for the [`Desktop`] that returned it.
pub struct ElementRef(Box<dyn Any>);

impl ElementRef {
    pub fn new<T: Any>(inner: T) -> ElementRef {
        ElementRef(Box::new(inner))
    }

    pub fn downcast_ref<T: Any>(&self) -> Option<&T> {
        self.0.downcast_ref()
    }
}

/// Everything the runner and recorder need from the desktop. Input and side-effecting UIA calls go through
/// the [`Gate`] (plan D-1): once the gate is stopped they return `Dispatch::NotSent`.
pub trait Desktop {
    fn gate(&self) -> &Gate;

    fn element_at(&self, x: i32, y: i32) -> Result<ElementRef, UiaError>;
    fn focused_element(&self) -> Result<ElementRef, UiaError>;
    /// Descendants of `window` matching `condition`; an empty condition lists the whole tree.
    fn find_all(&self, window: isize, condition: &Condition) -> Result<Vec<ElementRef>, UiaError>;
    fn element_info(&self, element: &ElementRef) -> Result<ElementInfo, UiaError>;
    /// `None` when the property cannot be read; callers must treat that as a possible password field.
    fn is_password(&self, element: &ElementRef) -> Option<bool>;
    fn value(&self, element: &ElementRef) -> Result<String, UiaError>;
    fn set_value(&self, element: &ElementRef, text: String) -> Dispatch<Result<(), UiaError>>;
    fn invoke(&self, element: &ElementRef) -> Dispatch<Result<(), UiaError>>;

    fn send_input(&self, op: &Op) -> Dispatch<Result<(), InputBlocked>>;

    fn find_window(&self, process: &str, title_contains: Option<&str>) -> FindResult;
    fn foreground(&self) -> Option<WindowInfo>;
    /// Visible top-level window `hwnd`, or `None` when it is gone or hidden.
    fn window_info(&self, hwnd: isize) -> Option<WindowInfo>;
    fn bring_to_foreground(&self, hwnd: isize) -> Result<(), String>;
    fn launch(&self, path: &str, args: &[String]) -> Result<u32, String>;
    fn is_elevated(&self, hwnd: isize) -> bool;

    fn capture(&self, hwnd: isize, masks: &[Rect], out: &Path) -> Result<(u32, u32), String>;
    fn ocr_around(
        &self,
        hwnd: isize,
        point: (i32, i32),
        radius: i32,
        masks: &[Rect],
    ) -> Result<Vec<(String, Rect)>, OcrError>;

    fn is_locked(&self) -> bool;
    fn idle(&self) -> Duration;
}
