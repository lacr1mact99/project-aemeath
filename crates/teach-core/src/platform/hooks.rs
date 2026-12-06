//! Luồng input của lõi (research R-2, plan D-1/D-2): hook LL chuột/phím trên luồng nền có message loop và
//! cửa sổ message-only, phím tắt cấu hình được (nuốt tổ hợp khi khớp), khoá phiên / màn hình bảo mật, giám sát
//! hook (FR-053). Đường dừng khẩn cấp thứ hai là `RegisterHotKey` trên một luồng riêng.
//!
//! Chỉ một [`Hooks`] mỗi tiến trình: thủ tục hook của Windows không mang ngữ cảnh, nên trạng thái nằm ở biến tĩnh.
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering::SeqCst};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, OpenInputDesktop,
};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetLastInputInfo, HOT_KEY_MODIFIERS, LASTINPUTINFO, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow, GetMessageW,
    HC_ACTION, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, KillTimer, MSG, MSLLHOOKSTRUCT, PostMessageW, PostThreadMessageW,
    RegisterClassW, SetTimer, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_APP, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_TIMER,
    WM_WTSSESSION_CHANGE, WNDCLASSW,
};
use windows::core::w;

use super::input::{Gate, MouseButton, TEACH_MAGIC};
use super::keys::{self, Combo, Mods};

/// Lệch giữa `GetLastInputInfo` và sự kiện cuối hook thấy, quá ngưỡng này khi đang giám sát → [`Signal::InputGap`] (FR-053).
pub const GAP_LIMIT_MS: u32 = 1000;
const TICK_MS: u32 = 1000;
const WM_RELEASE_HELD: u32 = WM_APP + 1;
const WM_REREGISTER: u32 = WM_APP + 2;
const LLKHF_INJECTED: u32 = 0x10;
const LLMHF_INJECTED: u32 = 0x01;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    EmergencyStop,
    RecordPause,
    RecordStop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopSource {
    Hook,
    RegisterHotKey,
}

/// Sự kiện thô từ hook. `time` là mốc `GetTickCount` của Windows; `extra` là `dwExtraInfo`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawEvent {
    Key { vk: u16, scan: u16, flags: u32, extra: usize, down: bool, time: u32 },
    Button { button: MouseButton, down: bool, x: i32, y: i32, flags: u32, extra: usize, time: u32 },
    Wheel { delta: i32, horizontal: bool, x: i32, y: i32, flags: u32, extra: usize, time: u32 },
}

impl RawEvent {
    /// Do chính lõi phát qua [`Gate`] (`dwExtraInfo == TEACH_MAGIC`).
    pub fn from_core(&self) -> bool {
        let (RawEvent::Key { extra, .. } | RawEvent::Button { extra, .. } | RawEvent::Wheel { extra, .. }) = self;
        *extra == TEACH_MAGIC
    }

    /// Do một chương trình phát bằng `SendInput` (lõi, bộ gõ tiếng Việt, công cụ khác).
    pub fn injected(&self) -> bool {
        match *self {
            RawEvent::Key { flags, .. } => flags & LLKHF_INJECTED != 0,
            RawEvent::Button { flags, .. } | RawEvent::Wheel { flags, .. } => flags & LLMHF_INJECTED != 0,
        }
    }

    pub fn time(&self) -> u32 {
        let (RawEvent::Key { time, .. } | RawEvent::Button { time, .. } | RawEvent::Wheel { time, .. }) = self;
        *time
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionChange {
    Locked,
    Unlocked,
    RemoteDisconnected,
    RemoteConnected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    /// Phím / nút / cuộn (không có di chuột thuần tuý), kèm cửa sổ foreground lúc sự kiện xảy ra.
    /// Tổ hợp phím tắt đã nuốt không đi qua đây.
    Input {
        event: RawEvent,
        foreground: isize,
    },
    Hotkey(HotkeyAction),
    /// Cổng đã dừng và phím đang giữ đã nhả trước khi tín hiệu này được gửi.
    EmergencyStop(StopSource),
    Session(SessionChange),
    /// Màn hình bảo mật (UAC, Ctrl+Alt+Del) bật / tắt khi phiên không khoá.
    SecureDesktop(bool),
    /// Đang giám sát mà hook thiếu input quá [`GAP_LIMIT_MS`]: runner tạm dừng `user_input` (FR-053).
    InputGap,
    /// Không cài lại được hook khi đang giám sát.
    InputGuardLost,
    /// `RegisterHotKey` cho tổ hợp dừng khẩn cấp thất bại: chỉ còn đường hook, hook nuốt tổ hợp (plan D-2).
    EmergencyHotkeyUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookError {
    AlreadyRunning,
    Install(String),
}

/// Quyết định cho một sự kiện phím. Không phụ thuộc Windows để kiểm thử được.
#[derive(Default)]
struct KeyFilter {
    mods: Mods,
    held: [u64; 4],
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Pass,
    Swallow,
    Fire { action: HotkeyAction, swallow: bool },
}

impl KeyFilter {
    fn held_bit(&mut self, vk: u16) -> (&mut u64, u64) {
        let i = usize::from(vk & 0xFF);
        (&mut self.held[i / 64], 1u64 << (i % 64))
    }

    /// `pressed`: phím bổ trợ đang giữ theo `GetAsyncKeyState`, bù cho sự kiện bổ trợ hook bỏ lỡ.
    /// `registered`: `RegisterHotKey` giữ tổ hợp dừng khẩn cấp → hook chỉ quan sát tổ hợp đó.
    fn on_key(
        &mut self,
        bindings: &[(Combo, HotkeyAction)],
        vk: u16,
        down: bool,
        pressed: Mods,
        registered: bool,
    ) -> Verdict {
        if let Some(m) = keys::modifier(vk) {
            self.mods = self.mods.with(m, down);
            return Verdict::Pass;
        }
        let swallow_of = |action: HotkeyAction| !(action == HotkeyAction::EmergencyStop && registered);
        let mods = self.mods.union(pressed);
        let (word, bit) = self.held_bit(vk);
        let was_held = *word & bit != 0;
        if !down {
            *word &= !bit;
            let action = bindings.iter().find(|(c, _)| c.vk == vk).map(|(_, a)| *a);
            return match action {
                Some(a) if was_held && swallow_of(a) => Verdict::Swallow,
                _ => Verdict::Pass,
            };
        }
        if was_held {
            let action = bindings.iter().find(|(c, _)| c.vk == vk).map(|(_, a)| *a);
            return if action.is_some_and(swallow_of) { Verdict::Swallow } else { Verdict::Pass };
        }
        match bindings.iter().find(|(c, _)| c.vk == vk && c.mods == mods) {
            Some((_, action)) => {
                *word |= bit;
                Verdict::Fire { action: *action, swallow: swallow_of(*action) }
            }
            None => Verdict::Pass,
        }
    }
}

struct Shared {
    tx: Option<Sender<Signal>>,
    gate: Option<Arc<Gate>>,
    bindings: Vec<(Combo, HotkeyAction)>,
    filter: KeyFilter,
    kb: isize,
    mouse: isize,
    locked: bool,
    secure: bool,
    gap: bool,
    guard_lost: bool,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    tx: None,
    gate: None,
    bindings: Vec::new(),
    filter: KeyFilter { mods: Mods::NONE, held: [0; 4] },
    kb: 0,
    mouse: 0,
    locked: false,
    secure: false,
    gap: false,
    guard_lost: false,
});
static ACTIVE: AtomicBool = AtomicBool::new(false);
static WATCHING: AtomicBool = AtomicBool::new(false);
static REGISTERED: AtomicBool = AtomicBool::new(false);
static LAST_HOOK_TICK: AtomicU32 = AtomicU32::new(0);
static HOOK_HWND: AtomicIsize = AtomicIsize::new(0);
static HOTKEY_HWND: AtomicIsize = AtomicIsize::new(0);

fn shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn emit(s: Signal) {
    let tx = shared().tx.clone();
    if let Some(tx) = tx {
        _ = tx.send(s);
    }
}

fn tick() -> u32 {
    // SAFETY: không có tham số.
    unsafe { GetTickCount() }
}

/// Mốc `GetTickCount` hiện tại — cùng thang với `RawEvent::time`.
pub fn now_tick() -> u32 {
    tick()
}

/// Thời gian từ lần nhập cuối của người dùng hoặc chương trình (`GetLastInputInfo`).
pub fn idle_for() -> Duration {
    Duration::from_millis(u64::from(tick().wrapping_sub(last_input_tick())))
}

fn last_input_tick() -> u32 {
    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: `info` có `cbSize` đúng.
    if unsafe { GetLastInputInfo(&mut info) }.as_bool() { info.dwTime } else { tick() }
}

fn pressed_mods() -> Mods {
    // SAFETY: chỉ đọc trạng thái phím.
    let down = |vk: u16| unsafe { GetAsyncKeyState(i32::from(vk)) } as u16 & 0x8000 != 0;
    Mods::default()
        .with(Mods::CTRL, down(keys::VK_CONTROL))
        .with(Mods::ALT, down(keys::VK_MENU))
        .with(Mods::SHIFT, down(keys::VK_SHIFT))
        .with(Mods::WIN, down(keys::VK_LWIN) || down(keys::VK_RWIN))
}

fn emergency_stop(source: StopSource, release_here: bool) {
    let gate = shared().gate.clone();
    if let Some(gate) = gate {
        gate.stop();
        if release_here {
            gate.release_all_held();
        } else {
            post(&HOOK_HWND, WM_RELEASE_HELD);
        }
    }
    emit(Signal::EmergencyStop(source));
}

fn post(hwnd: &AtomicIsize, msg: u32) {
    let h = hwnd.load(SeqCst);
    if h != 0 {
        // SAFETY: cửa sổ thuộc luồng của module này; gửi tới cửa sổ đã huỷ chỉ trả lỗi.
        _ = unsafe { PostMessageW(Some(HWND(h as *mut _)), msg, WPARAM(0), LPARAM(0)) };
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: với WH_KEYBOARD_LL và HC_ACTION, `lp` trỏ tới KBDLLHOOKSTRUCT hợp lệ trong lời gọi này.
        let k = unsafe { *(lp.0 as *const KBDLLHOOKSTRUCT) };
        LAST_HOOK_TICK.store(tick(), SeqCst);
        let vk = k.vkCode as u16;
        let down = matches!(wp.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        let verdict = if k.dwExtraInfo == TEACH_MAGIC {
            Verdict::Pass
        } else {
            let registered = REGISTERED.load(SeqCst);
            let pressed = pressed_mods();
            let mut s = shared();
            let Shared { bindings, filter, .. } = &mut *s;
            filter.on_key(bindings, vk, down, pressed, registered)
        };
        match verdict {
            Verdict::Pass => emit(Signal::Input {
                event: RawEvent::Key {
                    vk,
                    scan: k.scanCode as u16,
                    flags: k.flags.0,
                    extra: k.dwExtraInfo,
                    down,
                    time: k.time,
                },
                foreground: foreground(),
            }),
            Verdict::Swallow => return LRESULT(1),
            Verdict::Fire { action, swallow } => {
                match action {
                    HotkeyAction::EmergencyStop => emergency_stop(StopSource::Hook, false),
                    other => emit(Signal::Hotkey(other)),
                }
                if swallow {
                    return LRESULT(1);
                }
            }
        }
    }
    // SAFETY: chuyển tiếp nguyên tham số cho hook kế tiếp.
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

unsafe extern "system" fn mouse_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: với WH_MOUSE_LL và HC_ACTION, `lp` trỏ tới MSLLHOOKSTRUCT hợp lệ trong lời gọi này.
        let m = unsafe { *(lp.0 as *const MSLLHOOKSTRUCT) };
        LAST_HOOK_TICK.store(tick(), SeqCst);
        let (x, y, flags, extra, time) = (m.pt.x, m.pt.y, m.flags, m.dwExtraInfo, m.time);
        let button = |button, down| Some(RawEvent::Button { button, down, x, y, flags, extra, time });
        let wheel = |horizontal| {
            Some(RawEvent::Wheel { delta: i32::from((m.mouseData >> 16) as i16), horizontal, x, y, flags, extra, time })
        };
        let ev = match wp.0 as u32 {
            WM_LBUTTONDOWN => button(MouseButton::Left, true),
            WM_LBUTTONUP => button(MouseButton::Left, false),
            WM_RBUTTONDOWN => button(MouseButton::Right, true),
            WM_RBUTTONUP => button(MouseButton::Right, false),
            WM_MBUTTONDOWN => button(MouseButton::Middle, true),
            WM_MBUTTONUP => button(MouseButton::Middle, false),
            WM_MOUSEWHEEL => wheel(false),
            WM_MOUSEHWHEEL => wheel(true),
            _ => None,
        };
        if let Some(event) = ev {
            emit(Signal::Input { event, foreground: foreground() });
        }
    }
    // SAFETY: chuyển tiếp nguyên tham số cho hook kế tiếp.
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

fn foreground() -> isize {
    // SAFETY: không có tham số.
    unsafe { GetForegroundWindow() }.0 as isize
}

fn instance() -> Option<HINSTANCE> {
    // SAFETY: module của chính tiến trình.
    unsafe { GetModuleHandleW(None) }.ok().map(Into::into)
}

fn install() -> Result<(), String> {
    uninstall();
    let hinst = instance();
    // SAFETY: thủ tục hook là hàm `extern "system"` sống suốt tiến trình.
    let kb = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), hinst, 0) }.map_err(|e| e.to_string())?;
    // SAFETY: như trên.
    let mouse = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hinst, 0) } {
        Ok(h) => h,
        Err(e) => {
            // SAFETY: `kb` vừa được cài trên luồng này.
            _ = unsafe { UnhookWindowsHookEx(kb) };
            return Err(e.to_string());
        }
    };
    let mut s = shared();
    s.kb = kb.0 as isize;
    s.mouse = mouse.0 as isize;
    Ok(())
}

fn uninstall() {
    let (kb, mouse) = {
        let mut s = shared();
        (std::mem::take(&mut s.kb), std::mem::take(&mut s.mouse))
    };
    for h in [kb, mouse].into_iter().filter(|h| *h != 0) {
        // SAFETY: handle do `install` tạo; Windows đã tự gỡ thì lời gọi chỉ trả lỗi.
        _ = unsafe { UnhookWindowsHookEx(HHOOK(h as *mut _)) };
    }
}

fn secure_desktop_active() -> bool {
    // SAFETY: mở desktop nhập để đọc; đóng ngay.
    match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
        Ok(d) => {
            // SAFETY: `d` vừa mở thành công.
            _ = unsafe { CloseDesktop(d) };
            false
        }
        Err(_) => true,
    }
}

fn on_timer() {
    let locked = shared().locked;
    let secure = !locked && secure_desktop_active();
    let changed = {
        let mut s = shared();
        let changed = s.secure != secure;
        s.secure = secure;
        changed
    };
    if changed {
        emit(Signal::SecureDesktop(secure));
    }
    if !WATCHING.load(SeqCst) {
        return;
    }
    if install().is_err() {
        let first = !std::mem::replace(&mut shared().guard_lost, true);
        if first {
            emit(Signal::InputGuardLost);
        }
        return;
    }
    let behind = last_input_tick().wrapping_sub(LAST_HOOK_TICK.load(SeqCst)) as i32;
    let gap = !locked && !secure && behind > GAP_LIMIT_MS as i32;
    let first = {
        let mut s = shared();
        let first = gap && !s.gap;
        s.gap = gap;
        first
    };
    if first {
        emit(Signal::InputGap);
    }
}

unsafe extern "system" fn hook_window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_WTSSESSION_CHANGE => {
            let change = match wp.0 as u32 {
                3 => Some(SessionChange::RemoteConnected),
                4 => Some(SessionChange::RemoteDisconnected),
                7 => Some(SessionChange::Locked),
                8 => Some(SessionChange::Unlocked),
                _ => None,
            };
            if let Some(c) = change {
                match c {
                    SessionChange::Locked => shared().locked = true,
                    SessionChange::Unlocked => shared().locked = false,
                    _ => {}
                }
                emit(Signal::Session(c));
            }
            LRESULT(0)
        }
        WM_TIMER => {
            on_timer();
            LRESULT(0)
        }
        WM_RELEASE_HELD => {
            let gate = shared().gate.clone();
            if let Some(g) = gate {
                g.release_all_held();
            }
            LRESULT(0)
        }
        // SAFETY: xử lý mặc định cho thông điệp khác.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn hotkey_mods(m: Mods) -> HOT_KEY_MODIFIERS {
    let mut out = MOD_NOREPEAT;
    for (k, flag) in [(Mods::CTRL, MOD_CONTROL), (Mods::ALT, MOD_ALT), (Mods::SHIFT, MOD_SHIFT), (Mods::WIN, MOD_WIN)] {
        if m.contains(k) {
            out |= flag;
        }
    }
    out
}

fn emergency_combo() -> Option<Combo> {
    shared().bindings.iter().find(|(_, a)| *a == HotkeyAction::EmergencyStop).map(|(c, _)| *c)
}

fn register_emergency(hwnd: HWND) {
    // SAFETY: id 1 thuộc cửa sổ của luồng này; gỡ khi chưa đăng ký chỉ trả lỗi.
    _ = unsafe { UnregisterHotKey(Some(hwnd), 1) };
    // SAFETY: như trên.
    let ok = emergency_combo()
        .is_some_and(|c| unsafe { RegisterHotKey(Some(hwnd), 1, hotkey_mods(c.mods), u32::from(c.vk)) }.is_ok());
    REGISTERED.store(ok, SeqCst);
    if !ok {
        emit(Signal::EmergencyHotkeyUnavailable);
    }
}

unsafe extern "system" fn hotkey_window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            emergency_stop(StopSource::RegisterHotKey, true);
            LRESULT(0)
        }
        WM_REREGISTER => {
            register_emergency(hwnd);
            LRESULT(0)
        }
        // SAFETY: xử lý mặc định cho thông điệp khác.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn message_window(
    class: windows::core::PCWSTR,
    proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
) -> Result<HWND, String> {
    let hinst = instance();
    let wc = WNDCLASSW {
        lpfnWndProc: Some(proc),
        hInstance: hinst.unwrap_or_default(),
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: lớp đăng ký lại trả 0 (đã có) — vẫn dùng được.
    _ = unsafe { RegisterClassW(&wc) };
    // SAFETY: cửa sổ message-only, không hiển thị.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            hinst,
            None,
        )
    }
    .map_err(|e| e.to_string())
}

fn pump() {
    let mut msg = MSG::default();
    // SAFETY: vòng thông điệp chuẩn của luồng hiện tại.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        // SAFETY: như trên.
        unsafe { DispatchMessageW(&msg) };
    }
}

fn hook_thread(ready: mpsc::SyncSender<Result<u32, String>>) {
    let hwnd = match message_window(w!("teach_core_hooks"), hook_window_proc) {
        Ok(h) => h,
        Err(e) => return drop(ready.send(Err(e))),
    };
    if let Err(e) = install() {
        // SAFETY: cửa sổ vừa tạo trên luồng này.
        _ = unsafe { DestroyWindow(hwnd) };
        return drop(ready.send(Err(e)));
    }
    HOOK_HWND.store(hwnd.0 as isize, SeqCst);
    LAST_HOOK_TICK.store(tick(), SeqCst);
    // SAFETY: cửa sổ của luồng này; thất bại chỉ mất thông báo khoá phiên (lớp `is_locked` còn poll WTS).
    _ = unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) };
    // SAFETY: bộ định thời của cửa sổ này.
    _ = unsafe { SetTimer(Some(hwnd), 1, TICK_MS, None) };
    // SAFETY: không có tham số.
    _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
    pump();
    uninstall();
    HOOK_HWND.store(0, SeqCst);
    // SAFETY: tài nguyên của cửa sổ này, tạo ở trên.
    unsafe {
        _ = KillTimer(Some(hwnd), 1);
        _ = WTSUnRegisterSessionNotification(hwnd);
        _ = DestroyWindow(hwnd);
    }
}

fn hotkey_thread(ready: mpsc::SyncSender<u32>) {
    let hwnd = message_window(w!("teach_core_hotkey"), hotkey_window_proc).ok();
    match hwnd {
        Some(h) => {
            HOTKEY_HWND.store(h.0 as isize, SeqCst);
            register_emergency(h);
        }
        None => emit(Signal::EmergencyHotkeyUnavailable),
    }
    // SAFETY: không có tham số.
    _ = ready.send(unsafe { GetCurrentThreadId() });
    pump();
    HOTKEY_HWND.store(0, SeqCst);
    REGISTERED.store(false, SeqCst);
    if let Some(h) = hwnd {
        // SAFETY: tài nguyên của cửa sổ này, tạo ở trên.
        unsafe {
            _ = UnregisterHotKey(Some(h), 1);
            _ = DestroyWindow(h);
        }
    }
}

/// Luồng hook + luồng `RegisterHotKey`. Drop gỡ hook, huỷ đăng ký và dừng cả hai luồng.
pub struct Hooks {
    hook_tid: u32,
    hotkey_tid: u32,
    threads: Vec<JoinHandle<()>>,
}

impl Hooks {
    /// `bindings`: tổ hợp đã phân tích từ settings; tổ hợp `EmergencyStop` được đăng ký thêm qua `RegisterHotKey`.
    pub fn start(
        gate: Arc<Gate>,
        bindings: Vec<(Combo, HotkeyAction)>,
    ) -> Result<(Hooks, Receiver<Signal>), HookError> {
        if ACTIVE.swap(true, SeqCst) {
            return Err(HookError::AlreadyRunning);
        }
        let (tx, rx) = mpsc::channel();
        {
            let mut s = shared();
            s.tx = Some(tx);
            s.gate = Some(gate);
            s.bindings = bindings;
            s.filter = KeyFilter::default();
            (s.locked, s.secure, s.gap, s.guard_lost) = (false, false, false, false);
        }
        WATCHING.store(false, SeqCst);
        let (hk_tx, hk_rx) = mpsc::sync_channel(1);
        let hotkey = thread::Builder::new().name("teach-hotkey".into()).spawn(move || hotkey_thread(hk_tx));
        let (tx, ready) = mpsc::sync_channel(1);
        let hook = thread::Builder::new().name("teach-hooks".into()).spawn(move || hook_thread(tx));
        let mut threads = Vec::new();
        let hotkey_tid = match hotkey {
            Ok(t) => {
                threads.push(t);
                hk_rx.recv().unwrap_or(0)
            }
            Err(_) => 0,
        };
        let result = match hook {
            Ok(t) => {
                threads.push(t);
                ready.recv().unwrap_or_else(|_| Err("hook thread exited".into()))
            }
            Err(e) => Err(e.to_string()),
        };
        let mut hooks = Hooks { hook_tid: 0, hotkey_tid, threads };
        match result {
            Ok(hook_tid) => {
                hooks.hook_tid = hook_tid;
                Ok((hooks, rx))
            }
            Err(e) => Err(HookError::Install(e)),
        }
    }

    /// Đổi tổ hợp phím tắt; tổ hợp dừng khẩn cấp đổi thì đăng ký lại `RegisterHotKey`.
    pub fn set_bindings(&self, bindings: Vec<(Combo, HotkeyAction)>) {
        let before = emergency_combo();
        shared().bindings = bindings;
        if emergency_combo() != before {
            post(&HOTKEY_HWND, WM_REREGISTER);
        }
    }

    /// Bật khi đang ghi hoặc chạy: cài lại hook mỗi 1 s và theo dõi lệch input (FR-053).
    pub fn set_watching(&self, on: bool) {
        LAST_HOOK_TICK.store(tick(), SeqCst);
        {
            let mut s = shared();
            s.gap = false;
            s.guard_lost = false;
        }
        WATCHING.store(on, SeqCst);
    }

    /// `RegisterHotKey` đang giữ tổ hợp dừng khẩn cấp (đường thứ hai, plan D-2).
    pub fn emergency_hotkey_registered(&self) -> bool {
        REGISTERED.load(SeqCst)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for tid in [self.hook_tid, self.hotkey_tid].into_iter().filter(|t| *t != 0) {
            // SAFETY: luồng của chính module này; luồng đã thoát chỉ trả lỗi.
            _ = unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
        for t in self.threads.drain(..) {
            _ = t.join();
        }
        WATCHING.store(false, SeqCst);
        {
            let mut s = shared();
            s.tx = None;
            s.gate = None;
        }
        ACTIVE.store(false, SeqCst);
    }
}

/// Tổ hợp từ chuỗi settings; chuỗi không phân tích được bị bỏ qua (settings đã kiểm khi lưu).
pub fn bindings_from(emergency_stop: &str, record_pause: &str, record_stop: &str) -> Vec<(Combo, HotkeyAction)> {
    [
        (emergency_stop, HotkeyAction::EmergencyStop),
        (record_pause, HotkeyAction::RecordPause),
        (record_stop, HotkeyAction::RecordStop),
    ]
    .into_iter()
    .filter_map(|(s, a)| Combo::parse(s).map(|c| (c, a)))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b() -> Vec<(Combo, HotkeyAction)> {
        bindings_from("Ctrl+Alt+Esc", "Ctrl+Alt+P", "Ctrl+Alt+S")
    }

    const CTRL: u16 = 0xA2;
    const ALT: u16 = 0xA4;
    const P: u16 = 0x50;
    const ESC: u16 = 0x1B;

    #[test]
    fn swallows_matched_combo_down_repeat_and_up() {
        let mut f = KeyFilter::default();
        let none = Mods::default();
        assert_eq!(f.on_key(&b(), CTRL, true, none, true), Verdict::Pass);
        assert_eq!(f.on_key(&b(), ALT, true, none, true), Verdict::Pass);
        assert_eq!(
            f.on_key(&b(), P, true, none, true),
            Verdict::Fire { action: HotkeyAction::RecordPause, swallow: true }
        );
        assert_eq!(f.on_key(&b(), P, true, none, true), Verdict::Swallow, "auto-repeat");
        assert_eq!(f.on_key(&b(), ALT, false, none, true), Verdict::Pass);
        assert_eq!(f.on_key(&b(), P, false, none, true), Verdict::Swallow, "up after a modifier was released");
        assert_eq!(f.on_key(&b(), P, true, none, true), Verdict::Pass, "Ctrl+P alone is not the combo");
        assert_eq!(f.on_key(&b(), P, false, none, true), Verdict::Pass);
    }

    #[test]
    fn emergency_combo_is_observed_when_registered_and_swallowed_otherwise() {
        for (registered, swallow) in [(true, false), (false, true)] {
            let mut f = KeyFilter::default();
            f.on_key(&b(), CTRL, true, Mods::default(), registered);
            f.on_key(&b(), ALT, true, Mods::default(), registered);
            assert_eq!(
                f.on_key(&b(), ESC, true, Mods::default(), registered),
                Verdict::Fire { action: HotkeyAction::EmergencyStop, swallow }
            );
            let up = f.on_key(&b(), ESC, false, Mods::default(), registered);
            assert_eq!(up, if swallow { Verdict::Swallow } else { Verdict::Pass });
        }
    }

    #[test]
    fn missed_modifier_events_are_covered_by_async_state_and_extra_modifiers_do_not_match() {
        let mut f = KeyFilter::default();
        let ctrl_alt = Mods::CTRL.with(Mods::ALT, true);
        assert_eq!(
            f.on_key(&b(), P, true, ctrl_alt, true),
            Verdict::Fire { action: HotkeyAction::RecordPause, swallow: true }
        );
        f.on_key(&b(), P, false, ctrl_alt, true);
        assert_eq!(f.on_key(&b(), P, true, ctrl_alt.with(Mods::SHIFT, true), true), Verdict::Pass);
    }

    #[test]
    fn raw_event_origin() {
        let k = RawEvent::Key { vk: 0x41, scan: 0, flags: LLKHF_INJECTED, extra: TEACH_MAGIC, down: true, time: 5 };
        assert!(k.from_core() && k.injected() && k.time() == 5);
        let m = RawEvent::Button { button: MouseButton::Left, down: true, x: 0, y: 0, flags: 0, extra: 0, time: 0 };
        assert!(!m.from_core() && !m.injected());
    }
}
