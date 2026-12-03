use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::POINT;
use windows::Win32::System::RemoteDesktop::{
    WTS_SESSIONSTATE_LOCK, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows::core::PWSTR;

use super::input::{Dispatch, Gate, InputBlocked, Op};
use super::ocr::{self, OcrError};
use super::uia::{self, Condition, Element, ElementInfo, Uia, UiaError};
use super::window::{self, FindResult, WindowInfo};
use super::{Desktop, ElementRef, Rect, capture};

const CURRENT_SESSION: u32 = u32::MAX;

pub struct SystemDesktop {
    gate: Arc<Gate>,
    uia: Uia,
    hook_locked: Arc<AtomicBool>,
}

impl SystemDesktop {
    /// Initialises COM on the calling thread; use the returned value on that thread only.
    pub fn new(gate: Arc<Gate>) -> Result<SystemDesktop, UiaError> {
        Ok(SystemDesktop { gate, uia: Uia::new()?, hook_locked: Arc::new(AtomicBool::new(false)) })
    }

    /// Flag the session-change hook sets on lock and clears on unlock; it supplements the polled lock state.
    pub fn lock_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.hook_locked)
    }

    fn element<'a>(&self, e: &'a ElementRef) -> Result<&'a Element, UiaError> {
        e.downcast_ref::<Element>().ok_or_else(|| UiaError::Failed("foreign_element".into()))
    }
}

fn session_locked() -> bool {
    unsafe {
        let mut buf = PWSTR::null();
        let mut len = 0u32;
        if WTSQuerySessionInformationW(None, CURRENT_SESSION, WTSSessionInfoEx, &mut buf, &mut len).is_err() {
            return false;
        }
        let locked = len as usize >= size_of::<WTSINFOEXW>() && {
            let info = &*buf.0.cast::<WTSINFOEXW>();
            info.Level == 1 && info.Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_LOCK as i32
        };
        WTSFreeMemory(buf.0.cast());
        locked
    }
}

impl Desktop for SystemDesktop {
    fn gate(&self) -> &Gate {
        &self.gate
    }

    fn element_at(&self, x: i32, y: i32) -> Result<ElementRef, UiaError> {
        self.uia.element_at(x, y).map(ElementRef::new)
    }

    fn focused_element(&self) -> Result<ElementRef, UiaError> {
        self.uia.focused_element().map(ElementRef::new)
    }

    fn find_all(&self, window: isize, condition: &Condition) -> Result<Vec<ElementRef>, UiaError> {
        Ok(self.uia.find_all(window, condition)?.into_iter().map(ElementRef::new).collect())
    }

    fn element_info(&self, element: &ElementRef) -> Result<ElementInfo, UiaError> {
        self.element(element)?.info()
    }

    fn is_password(&self, element: &ElementRef) -> Option<bool> {
        self.element(element).ok()?.is_password()
    }

    fn value(&self, element: &ElementRef) -> Result<String, UiaError> {
        self.element(element)?.value()
    }

    fn set_value(&self, element: &ElementRef, text: String) -> Dispatch<Result<(), UiaError>> {
        match self.element(element) {
            Ok(e) => self.gate.dispatch_effect(uia::set_value_op(e, text)),
            Err(err) => Dispatch::Sent(Err(err)),
        }
    }

    fn invoke(&self, element: &ElementRef) -> Dispatch<Result<(), UiaError>> {
        match self.element(element) {
            Ok(e) => self.gate.dispatch_effect(uia::invoke_op(e)),
            Err(err) => Dispatch::Sent(Err(err)),
        }
    }

    fn send_input(&self, op: &Op) -> Dispatch<Result<(), InputBlocked>> {
        self.gate.dispatch(op)
    }

    fn find_window(&self, process: &str, title_contains: Option<&str>) -> FindResult {
        window::find(process, title_contains)
    }

    fn foreground(&self) -> Option<WindowInfo> {
        window::foreground()
    }

    fn bring_to_foreground(&self, hwnd: isize) -> Result<(), String> {
        let mut cursor = POINT::default();
        unsafe { GetCursorPos(&mut cursor) }.map_err(|e| e.to_string())?;
        if let Dispatch::NotSent = self.gate.dispatch(&Op::MouseMove { x: cursor.x, y: cursor.y }) {
            return Err("stopped".into());
        }
        match self.gate.dispatch_effect(|| window::bring_to_foreground(hwnd)) {
            Dispatch::Sent(result) => result,
            Dispatch::NotSent => Err("stopped".into()),
        }
    }

    fn launch(&self, path: &str, args: &[String]) -> Result<u32, String> {
        match self.gate.dispatch_effect(|| window::launch(path, args)) {
            Dispatch::Sent(result) => result,
            Dispatch::NotSent => Err("stopped".into()),
        }
    }

    fn is_elevated(&self, hwnd: isize) -> bool {
        uia::is_elevated(hwnd)
    }

    fn capture(&self, hwnd: isize, masks: &[Rect], out: &Path) -> Result<(u32, u32), String> {
        capture::capture_window(hwnd, masks, out)
    }

    fn ocr_around(
        &self,
        hwnd: isize,
        point: (i32, i32),
        radius: i32,
        masks: &[Rect],
    ) -> Result<Vec<(String, Rect)>, OcrError> {
        ocr::ocr_around(hwnd, point, radius, masks)
    }

    fn is_locked(&self) -> bool {
        self.hook_locked.load(Ordering::Relaxed) || session_locked()
    }

    fn idle(&self) -> Duration {
        let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
            return Duration::ZERO;
        }
        Duration::from_millis(u64::from(unsafe { GetTickCount() }.wrapping_sub(info.dwTime)))
    }
}
