use std::path::Path;
use std::process::Command;

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, SW_RESTORE, SetForegroundWindow, ShowWindow,
};
use windows::core::{BOOL, PWSTR};

use super::Rect;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    /// Exe file name, e.g. `EXCEL.EXE`.
    pub process: String,
    pub process_path: String,
    pub title: String,
    /// Physical pixels; convert with [`Rect::to_xywh`] for the `[x, y, w, h]` of `trace::WindowInfo`.
    pub rect: Rect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindResult {
    NotFound,
    One(WindowInfo),
    Ambiguous(Vec<WindowInfo>),
}

pub fn matches(window: &WindowInfo, process: &str, title_contains: Option<&str>) -> bool {
    window.process.eq_ignore_ascii_case(process)
        && title_contains.is_none_or(|t| window.title.to_lowercase().contains(&t.to_lowercase()))
}

pub fn select(windows: Vec<WindowInfo>, process: &str, title_contains: Option<&str>) -> FindResult {
    let mut hits: Vec<WindowInfo> = windows.into_iter().filter(|w| matches(w, process, title_contains)).collect();
    match hits.len() {
        0 => FindResult::NotFound,
        1 => FindResult::One(hits.remove(0)),
        _ => FindResult::Ambiguous(hits),
    }
}

pub fn find(process: &str, title_contains: Option<&str>) -> FindResult {
    select(all_windows(), process, title_contains)
}

/// Màn hình chính: `(rộng, cao)` pixel vật lý và tỉ lệ DPI hệ thống (1.0 = 96 dpi).
pub fn screen() -> (u32, u32, f64) {
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    // SAFETY: chỉ đọc thông số hệ thống.
    let (w, h, dpi) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN), GetDpiForSystem()) };
    (w.max(0) as u32, h.max(0) as u32, f64::from(dpi.max(1)) / 96.0)
}

/// Cửa sổ console của tiến trình và cửa sổ gốc sở hữu nó (Windows Terminal), nếu có.
pub fn console_windows() -> Vec<isize> {
    use windows::Win32::System::Console::GetConsoleWindow;
    use windows::Win32::UI::WindowsAndMessaging::{GA_ROOTOWNER, GetAncestor};
    // SAFETY: chỉ đọc handle cửa sổ.
    let console = unsafe { GetConsoleWindow() };
    if console.is_invalid() {
        return Vec::new();
    }
    // SAFETY: như trên.
    let root = unsafe { GetAncestor(console, GA_ROOTOWNER) };
    let mut out = vec![console.0 as isize];
    if !root.is_invalid() && root != console {
        out.push(root.0 as isize);
    }
    out
}

pub fn foreground() -> Option<WindowInfo> {
    let h = unsafe { GetForegroundWindow() };
    (!h.is_invalid()).then(|| info(h)).flatten()
}

/// Restores the window if minimised and makes it the foreground window; `Err` when Windows refuses.
/// Windows refuses unless this process sent the latest input: `SystemDesktop` sends one through the `Gate` first.
pub fn bring_to_foreground(hwnd: isize) -> Result<(), String> {
    let h = HWND(hwnd as _);
    unsafe {
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
        let current = GetForegroundWindow();
        let fg_thread = GetWindowThreadProcessId(current, None);
        let me = GetCurrentThreadId();
        let attached = fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, true).as_bool();
        let _ = SetForegroundWindow(h);
        if attached {
            let _ = AttachThreadInput(me, fg_thread, false);
        }
        if GetForegroundWindow() == h { Ok(()) } else { Err("set_foreground_refused".into()) }
    }
}

/// Starts `path` with `args` without waiting for it; returns the new process id.
pub fn launch(path: &str, args: &[String]) -> Result<u32, String> {
    Command::new(path).args(args).spawn().map(|c| c.id()).map_err(|e| e.to_string())
}

fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let r = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n);
        let _ = CloseHandle(p);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..n as usize]))
    }
}

fn frame_rect(h: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe {
        let dwm = DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut r as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        );
        if dwm.is_err() {
            GetWindowRect(h, &mut r).ok()?;
        }
    }
    Some(r)
}

pub fn info_of(hwnd: isize) -> Option<WindowInfo> {
    info(HWND(hwnd as *mut _))
}

fn info(h: HWND) -> Option<WindowInfo> {
    unsafe {
        if !IsWindowVisible(h).as_bool() {
            return None;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4);
        let mut t = [0u16; 512];
        let n = GetWindowTextW(h, &mut t) as usize;
        if cloaked != 0 || n == 0 {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let process_path = process_path(pid).unwrap_or_default();
        let process =
            Path::new(&process_path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let r = frame_rect(h)?;
        Some(WindowInfo {
            hwnd: h.0 as isize,
            pid,
            process,
            process_path,
            title: String::from_utf16_lossy(&t[..n]),
            rect: Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom },
        })
    }
}

fn all_windows() -> Vec<WindowInfo> {
    unsafe extern "system" fn collect(h: HWND, l: LPARAM) -> BOOL {
        unsafe { (*(l.0 as *mut Vec<HWND>)).push(h) };
        BOOL(1)
    }
    let mut handles: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM((&mut handles as *mut Vec<HWND>) as isize));
    }
    handles.into_iter().filter_map(info).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(hwnd: isize, process: &str, title: &str) -> WindowInfo {
        WindowInfo {
            hwnd,
            pid: 1,
            process: process.into(),
            process_path: format!(r"C:\x\{process}"),
            title: title.into(),
            rect: Rect { left: 0, top: 0, right: 10, bottom: 10 },
        }
    }

    fn list() -> Vec<WindowInfo> {
        vec![
            win(1, "EXCEL.EXE", "Hoá đơn - Excel"),
            win(2, "EXCEL.EXE", "Báo cáo - Excel"),
            win(3, "notepad.exe", "Untitled - Notepad"),
        ]
    }

    #[test]
    fn process_is_case_insensitive() {
        assert!(matches(&list()[0], "excel.exe", None));
        assert!(matches(&list()[2], "NOTEPAD.EXE", None));
        assert!(!matches(&list()[2], "excel.exe", None));
    }

    #[test]
    fn process_must_match_whole_name() {
        assert!(!matches(&list()[0], "excel", None));
    }

    #[test]
    fn title_is_case_insensitive_substring() {
        assert!(matches(&list()[0], "EXCEL.EXE", Some("hoá ĐƠN")));
        assert!(!matches(&list()[0], "EXCEL.EXE", Some("Báo cáo")));
    }

    #[test]
    fn select_zero_one_many() {
        assert_eq!(select(list(), "winword.exe", None), FindResult::NotFound);
        assert_eq!(select(list(), "excel.exe", Some("báo")), FindResult::One(list()[1].clone()));
        assert_eq!(select(list(), "notepad.exe", None), FindResult::One(list()[2].clone()));
        assert_eq!(
            select(list(), "EXCEL.exe", None),
            FindResult::Ambiguous(vec![list()[0].clone(), list()[1].clone()])
        );
    }

    #[test]
    fn title_filter_that_matches_nothing_is_not_found() {
        assert_eq!(select(list(), "excel.exe", Some("zzz")), FindResult::NotFound);
    }
}
