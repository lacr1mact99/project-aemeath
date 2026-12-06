//! Recorder (FR-001…FR-006, FR-051…FR-053, contracts/trace-format.md): sự kiện thô từ hook → `events.jsonl`,
//! ảnh `shots\`, `meta.yaml`. Chạy trên luồng riêng, đọc mọi thứ qua [`Desktop`]; hàng đợi không giới hạn,
//! không bỏ sự kiện nào.
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::platform::hooks::{self, HotkeyAction, RawEvent, SessionChange, Signal};
use crate::platform::input::MouseButton;
use crate::platform::keys::{self, Combo, Mods};
use crate::platform::ocr::OcrError;
use crate::platform::uia::{Condition, UiaError};
use crate::platform::window::WindowInfo as PlatformWindow;
use crate::platform::{Desktop, Rect};
use crate::trace::{
    self, ClipOp, ClipSource, Common, ElementInfo, Event, EventKind, Meta, NewElement, Screen, StopReason, Uncertain,
    WindowInfo,
};

/// research.md §`RECORD_LAG_LIMIT_MS` (tạm 1000, đo lại với recorder thật).
pub const RECORD_LAG_LIMIT_MS: u64 = 1000;
/// FR-005: tự dừng khi thời gian ghi thực (không tính tạm dừng) đạt 10 phút.
pub const MAX_RECORDED: Duration = Duration::from_secs(600);
const STABLE_FOR: Duration = Duration::from_millis(300);
const STABLE_MAX: Duration = Duration::from_millis(1500);
const POLL: Duration = Duration::from_millis(100);
const OCR_RADIUS: i32 = 120;
const SCROLL_MERGE_MS: u32 = 400;
const DOUBLE_CLICK_MS: u32 = 500;
const DOUBLE_CLICK_PX: i32 = 4;
const DISK_CHECK: Duration = Duration::from_secs(5);
const VK_BACK: u16 = 0x08;
const VK_PACKET: u16 = 0xE7;
const WHEEL_DELTA: i32 = 120;

pub enum Msg {
    Signal(Signal),
    Pause,
    Resume,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseReason {
    User,
    /// Khoá phiên, màn hình bảo mật (UAC) hoặc Remote Desktop ngắt (FR-001).
    SessionLocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warning {
    CoordinatesOnly,
    TextNotRecorded,
    TargetElevated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
    Recording { recorded_ms: u64 },
    Paused { reason: PauseReason, recorded_ms: u64 },
    Warning { kind: Warning, t_ms: u64 },
}

pub struct Setup<'a> {
    /// Thư mục trace (tạo nếu chưa có); `events.jsonl`, `shots\`, `meta.yaml` nằm trong đó.
    pub dir: PathBuf,
    pub id: String,
    pub goal: String,
    pub screen: Screen,
    pub free_space_ok: &'a dyn Fn() -> bool,
    pub notify: &'a dyn Fn(Note),
    /// Cửa sổ không ghi ngoài cửa sổ của chính tiến trình (cửa sổ console của CLI thuộc tiến trình khác).
    pub ignore_windows: Vec<isize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub stop_reason: StopReason,
    pub events: usize,
    pub paused_ms: u64,
    /// Thời gian ghi thực, không tính lúc tạm dừng.
    pub recorded_ms: u64,
}

/// Ghi tới khi nhận `Stop`, `RecordStop`, hết 10 phút, đầy đĩa hoặc mất hook. Trả lỗi chỉ khi không tạo được trace.
pub fn record(desktop: &dyn Desktop, setup: Setup, rx: &Receiver<Msg>) -> io::Result<Outcome> {
    fs::create_dir_all(setup.dir.join("shots"))?;
    let out = File::create(setup.dir.join("events.jsonl"))?;
    let started_at = chrono::Local::now().to_rfc3339();
    let mut r = Recorder {
        d: desktop,
        rx,
        out,
        shots: setup.dir.join("shots"),
        start_tick: hooks::now_tick(),
        paused_ms: 0,
        paused: None,
        pending: VecDeque::new(),
        seq: 0,
        events: 0,
        last_window: None,
        typing: None,
        scroll: None,
        last_click: None,
        keystate: [0; 256],
        trees: HashMap::new(),
        elevated: HashMap::new(),
        warned_elevated: HashSet::new(),
        stop: None,
        last_disk_check: Instant::now(),
        setup: &setup,
    };
    (setup.notify)(Note::Recording { recorded_ms: 0 });
    r.run();
    let recorded_ms = r.recorded().as_millis() as u64;
    let outcome = Outcome {
        stop_reason: r.stop.unwrap_or(StopReason::User),
        events: r.events,
        paused_ms: r.paused_ms,
        recorded_ms,
    };
    let meta = Meta {
        id: setup.id.clone(),
        goal: setup.goal.clone(),
        started_at,
        ended_at: chrono::Local::now().to_rfc3339(),
        paused_ms: outcome.paused_ms,
        stop_reason: outcome.stop_reason,
        screen: setup.screen.clone(),
    };
    let yaml = serde_saphyr::to_string(&meta).map_err(io::Error::other)?;
    fs::write(setup.dir.join("meta.yaml"), yaml)?;
    Ok(outcome)
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct TreeKey {
    role: String,
    name: String,
    automation_id: String,
}

struct Typing {
    t_ms: u64,
    fg: isize,
    window: Option<WindowInfo>,
    element: Option<ElementInfo>,
    text: String,
    secret: bool,
    mask: Option<Rect>,
    shot_before: Option<String>,
    lag: u64,
    uncertain: Vec<Uncertain>,
    seq: u32,
}

struct Scroll {
    t_ms: u64,
    time: u32,
    fg: isize,
    window: Option<WindowInfo>,
    element: Option<ElementInfo>,
    dx: i32,
    dy: i32,
    x: i32,
    y: i32,
    lag: u64,
    uncertain: Vec<Uncertain>,
}

/// Thời điểm và nơi của một sự kiện thô: `t_ms` của trace, mốc `GetTickCount`, cửa sổ foreground, độ trễ xử lý.
struct At {
    t_ms: u64,
    time: u32,
    fg: isize,
    window: Option<WindowInfo>,
    lag: u64,
}

struct Lookup {
    element: Option<ElementInfo>,
    password_rect: Option<Rect>,
    uncertain: Vec<Uncertain>,
}

struct Recorder<'a> {
    d: &'a dyn Desktop,
    rx: &'a Receiver<Msg>,
    out: File,
    shots: PathBuf,
    start_tick: u32,
    paused_ms: u64,
    paused: Option<(u32, PauseReason)>,
    pending: VecDeque<Msg>,
    seq: u32,
    events: usize,
    last_window: Option<isize>,
    typing: Option<Typing>,
    scroll: Option<Scroll>,
    last_click: Option<(MouseButton, i32, i32, u32)>,
    keystate: [u8; 256],
    trees: HashMap<isize, HashSet<TreeKey>>,
    elevated: HashMap<isize, bool>,
    warned_elevated: HashSet<isize>,
    stop: Option<StopReason>,
    last_disk_check: Instant,
    setup: &'a Setup<'a>,
}

fn is_action(ev: &RawEvent) -> bool {
    match *ev {
        RawEvent::Key { vk, down, .. } => down && keys::modifier(vk).is_none(),
        RawEvent::Button { down, .. } => down,
        RawEvent::Wheel { .. } => true,
    }
}

fn trace_window(w: &PlatformWindow) -> WindowInfo {
    WindowInfo {
        title: w.title.clone(),
        process: w.process.clone(),
        process_path: w.process_path.clone(),
        rect: w.rect.to_xywh(),
    }
}

fn clip_op_of_keys(c: Combo) -> Option<ClipOp> {
    if c.mods != Mods::CTRL {
        return None;
    }
    match c.vk {
        0x43 => Some(ClipOp::Copy),
        0x56 => Some(ClipOp::Paste),
        0x58 => Some(ClipOp::Cut),
        _ => None,
    }
}

// ponytail: nhận diện mục menu sao chép/dán/cắt theo tên tiếng Anh/Việt; thêm tên khi gặp ứng dụng đặt tên khác.
fn clip_op_of_menu(e: &ElementInfo) -> Option<ClipOp> {
    if !matches!(e.role.as_str(), "MenuItem" | "Button" | "SplitButton") {
        return None;
    }
    let name = crate::fold(&e.name);
    let name = name.trim_end_matches(['.', '…']).trim();
    match name {
        "copy" | "sao chep" => Some(ClipOp::Copy),
        "paste" | "dan" => Some(ClipOp::Paste),
        "cut" | "cat" => Some(ClipOp::Cut),
        _ => None,
    }
}

fn nearest_text(items: &[(String, Rect)], (x, y): (i32, i32)) -> Option<String> {
    let dist = |r: &Rect| {
        let (cx, cy) = (i64::from(r.left + r.right) / 2, i64::from(r.top + r.bottom) / 2);
        (cx - i64::from(x)).pow(2) + (cy - i64::from(y)).pow(2)
    };
    items.iter().filter(|(t, _)| !t.trim().is_empty()).min_by_key(|(_, r)| dist(r)).map(|(t, _)| t.trim().to_owned())
}

impl Recorder<'_> {
    fn run(&mut self) {
        while self.stop.is_none() {
            if self.recorded() >= MAX_RECORDED {
                self.finish(StopReason::TimeLimit);
                break;
            }
            if self.last_disk_check.elapsed() >= DISK_CHECK {
                self.last_disk_check = Instant::now();
                if !(self.setup.free_space_ok)() {
                    self.finish(StopReason::DiskFull);
                    break;
                }
            }
            match self.next(POLL) {
                None => self.flush_stale_scroll(),
                Some(msg) => self.handle(msg),
            }
        }
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Stop | Msg::Signal(Signal::Hotkey(HotkeyAction::RecordStop)) => self.finish(StopReason::User),
            Msg::Pause => self.pause(PauseReason::User),
            Msg::Resume => self.resume(),
            Msg::Signal(Signal::Hotkey(HotkeyAction::RecordPause)) => {
                if self.paused.is_some() {
                    self.resume();
                } else {
                    self.pause(PauseReason::User);
                }
            }
            Msg::Signal(
                Signal::Session(SessionChange::Locked | SessionChange::RemoteDisconnected)
                | Signal::SecureDesktop(true),
            ) => self.pause(PauseReason::SessionLocked),
            Msg::Signal(Signal::InputGuardLost) => self.finish(StopReason::InputGuardLost),
            Msg::Signal(Signal::Input { event, foreground }) => self.on_input(event, foreground),
            Msg::Signal(_) => {}
        }
    }

    fn next(&mut self, timeout: Duration) -> Option<Msg> {
        if let Some(m) = self.pending.pop_front() {
            return Some(m);
        }
        match self.rx.recv_timeout(timeout) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(Msg::Stop),
        }
    }

    /// Hành động kế tiếp (hoặc lệnh dừng/tạm dừng) đã nằm trong hàng đợi — dừng chờ ổn định ngay (FR-003).
    fn interrupted(&mut self) -> bool {
        while let Ok(m) = self.rx.try_recv() {
            self.pending.push_back(m);
        }
        self.pending.iter().any(|m| match m {
            Msg::Signal(Signal::Input { event, .. }) => is_action(event),
            Msg::Signal(
                Signal::Hotkey(_) | Signal::Session(_) | Signal::SecureDesktop(true) | Signal::InputGuardLost,
            ) => true,
            Msg::Signal(_) => false,
            Msg::Pause | Msg::Resume | Msg::Stop => true,
        })
    }

    /// Có input đã xếp hàng có thể đã chuyển focus (bấm chuột, Tab/Enter/Esc, phím bổ trợ lệnh): phần tử đang
    /// focus lúc xử lý có thể không phải nơi nhận phím đã gõ.
    fn focus_may_have_moved(&mut self) -> bool {
        while let Ok(m) = self.rx.try_recv() {
            self.pending.push_back(m);
        }
        self.pending.iter().any(|m| match m {
            Msg::Signal(Signal::Input { event: RawEvent::Button { down: true, .. }, .. }) => true,
            Msg::Signal(Signal::Input { event: RawEvent::Key { vk, down: true, .. }, .. }) => {
                matches!(vk, 0x09 | 0x0D | 0x1B | 0x5B | 0x5C)
                    || matches!(keys::modifier(*vk), Some(m) if m != Mods::SHIFT)
            }
            _ => false,
        })
    }

    fn recorded(&self) -> Duration {
        let total = u64::from(hooks::now_tick().wrapping_sub(self.start_tick));
        let paused_now = self.paused.map_or(0, |(since, _)| u64::from(hooks::now_tick().wrapping_sub(since)));
        Duration::from_millis(total.saturating_sub(self.paused_ms + paused_now))
    }

    fn t_ms(&self, time: u32) -> u64 {
        u64::from(time.wrapping_sub(self.start_tick)).saturating_sub(self.paused_ms)
    }

    fn now_t_ms(&self) -> u64 {
        self.t_ms(hooks::now_tick())
    }

    fn pause(&mut self, reason: PauseReason) {
        if self.paused.is_some() {
            return;
        }
        let capture = reason == PauseReason::User;
        self.flush_typing(capture);
        self.flush_scroll();
        let recorded_ms = self.recorded().as_millis() as u64;
        self.paused = Some((hooks::now_tick(), reason));
        self.keystate = [0; 256];
        (self.setup.notify)(Note::Paused { reason, recorded_ms });
    }

    fn resume(&mut self) {
        if let Some((since, _)) = self.paused.take() {
            self.paused_ms += u64::from(hooks::now_tick().wrapping_sub(since));
            self.last_click = None;
            (self.setup.notify)(Note::Recording { recorded_ms: self.recorded().as_millis() as u64 });
        }
    }

    fn finish(&mut self, reason: StopReason) {
        if self.stop.is_none() {
            self.flush_typing(self.paused.is_none());
            self.flush_scroll();
            self.resume_silently();
            self.stop = Some(reason);
        }
    }

    fn resume_silently(&mut self) {
        if let Some((since, _)) = self.paused.take() {
            self.paused_ms += u64::from(hooks::now_tick().wrapping_sub(since));
        }
    }

    fn write(&mut self, ev: Event) {
        if self.stop.is_some() {
            return;
        }
        match trace::append_event(&mut self.out, &ev) {
            Ok(()) => self.events += 1,
            Err(_) => self.stop = Some(StopReason::DiskFull),
        }
    }

    fn warn(&self, kind: Warning, t_ms: u64) {
        (self.setup.notify)(Note::Warning { kind, t_ms });
    }

    /// Bảng trạng thái phím cho `ToUnicodeEx`; phím bổ trợ chung (0x10–0x12) = OR của bản trái/phải.
    fn update_keystate(&mut self, vk: u16, down: bool) {
        let vk = match vk {
            0x10 => 0xA0,
            0x11 => 0xA2,
            0x12 => 0xA4,
            v => v,
        };
        let i = usize::from(vk & 0xFF);
        let toggle = (self.keystate[i] & 1) ^ u8::from(vk == 0x14 && down);
        self.keystate[i] = if down { 0x80 | toggle } else { toggle };
        for (generic, left, right) in [(0x10, 0xA0, 0xA1), (0x11, 0xA2, 0xA3), (0x12, 0xA4, 0xA5)] {
            self.keystate[generic] = (self.keystate[left] | self.keystate[right]) & 0x80;
        }
    }

    fn mods(&self) -> Mods {
        let down = |vk: usize| self.keystate[vk] & 0x80 != 0;
        Mods::default()
            .with(Mods::CTRL, down(0x11))
            .with(Mods::ALT, down(0x12))
            .with(Mods::SHIFT, down(0x10))
            .with(Mods::WIN, down(0x5B) || down(0x5C))
    }

    fn on_input(&mut self, ev: RawEvent, fg: isize) {
        if let RawEvent::Key { vk, down, .. } = ev {
            self.update_keystate(vk, down);
        }
        if self.paused.is_some() || ev.from_core() || !is_action(&ev) {
            return;
        }
        if self.d.is_locked() {
            self.pause(PauseReason::SessionLocked);
            return;
        }
        let window = self.d.window_info(fg);
        if self.setup.ignore_windows.contains(&fg) || window.as_ref().is_some_and(|w| w.pid == std::process::id()) {
            return;
        }
        let t_ms = self.t_ms(ev.time());
        if *self.elevated.entry(fg).or_insert_with(|| self.d.is_elevated(fg)) {
            if self.warned_elevated.insert(fg) {
                self.warn(Warning::TargetElevated, t_ms);
            }
            return;
        }
        let at = At {
            t_ms,
            time: ev.time(),
            fg,
            window: window.as_ref().map(trace_window),
            lag: u64::from(hooks::now_tick().wrapping_sub(ev.time())),
        };
        match ev {
            RawEvent::Key { vk, scan, .. } => self.on_key(vk, scan, at),
            RawEvent::Button { button, x, y, .. } => self.on_click(button, x, y, at),
            RawEvent::Wheel { delta, horizontal, x, y, .. } => self.on_wheel(delta, horizontal, x, y, at),
        }
    }

    fn uncertain(&self, fg: isize, lag: u64) -> Vec<Uncertain> {
        let focus_moved = self.d.foreground().map(|w| w.hwnd) != Some(fg);
        if lag > RECORD_LAG_LIMIT_MS || focus_moved {
            vec![Uncertain::Element, Uncertain::ShotBefore]
        } else {
            Vec::new()
        }
    }

    fn focus_event(&mut self, fg: isize, t_ms: u64, window: &Option<WindowInfo>) {
        if self.last_window != Some(fg) {
            self.last_window = Some(fg);
            self.write(Event { t_ms, window: window.clone(), lag_ms: None, kind: EventKind::WindowFocus {} });
        }
    }

    fn lookup(&self, element: Result<crate::platform::ElementRef, UiaError>, fg: isize, lag: u64) -> Lookup {
        let uncertain = self.uncertain(fg, lag);
        let Ok(el) = element else { return Lookup { element: None, password_rect: None, uncertain } };
        let Ok(info) = self.d.element_info(&el) else {
            return Lookup { element: None, password_rect: None, uncertain };
        };
        let is_password = self.d.is_password(&el);
        let password_rect = if is_password != Some(false) { info.rect } else { None };
        let element = ElementInfo {
            name: info.name,
            role: info.role,
            automation_id: info.automation_id,
            class_name: info.class_name,
            path: info.path,
            rect: info.rect.map(Rect::to_xywh),
            is_password,
        };
        Lookup { element: Some(element), password_rect, uncertain }
    }

    fn shot(&mut self, fg: isize, seq: u32, suffix: char, masks: &[Rect]) -> Option<String> {
        if self.paused.is_some() || self.d.is_locked() {
            return None;
        }
        let name = format!("{seq:04}{suffix}.png");
        self.d.capture(fg, masks, &self.shots.join(&name)).ok().map(|_| name)
    }

    fn on_key(&mut self, vk: u16, scan: u16, at: At) {
        let fg = at.fg;
        let mods = self.mods();
        let alt_gr = mods.contains(Mods::CTRL) && mods.contains(Mods::ALT) && !mods.contains(Mods::WIN);
        let text = if vk == VK_PACKET {
            char::from_u32(u32::from(scan)).map(String::from)
        } else if mods.is_command() && !alt_gr {
            None
        } else {
            translate(&self.keystate, vk, scan, fg).filter(|t| !t.chars().any(char::is_control))
        };
        if vk == VK_BACK
            && !mods.is_command()
            && self.typing.as_ref().is_some_and(|t| t.fg == fg && (t.secret || !t.text.is_empty()))
        {
            if let Some(t) = self.typing.as_mut().filter(|t| !t.secret) {
                t.text.pop();
            }
            return;
        }
        match text {
            Some(text) => {
                if self.typing.as_ref().is_some_and(|t| t.fg != fg) {
                    self.flush_typing(true);
                }
                self.flush_scroll();
                if self.typing.is_none() {
                    self.start_typing(at);
                }
                if let Some(t) = self.typing.as_mut().filter(|t| !t.secret) {
                    t.text.push_str(&text);
                }
            }
            None => self.on_hotkey(Combo { mods, vk }, at),
        }
    }

    fn start_typing(&mut self, at: At) {
        let At { t_ms, fg, window, lag, .. } = at;
        self.focus_event(fg, t_ms, &window);
        let mut found = self.lookup(self.d.focused_element(), fg, lag);
        let unsure = self.focus_may_have_moved() || found.uncertain.contains(&Uncertain::Element);
        if unsure && !found.uncertain.contains(&Uncertain::Element) {
            found.uncertain.extend([Uncertain::Element, Uncertain::ShotBefore]);
        }
        let secret = unsure || found.element.as_ref().and_then(|e| e.is_password) != Some(false);
        let mask = if secret { found.password_rect } else { None };
        self.seq += 1;
        let seq = self.seq;
        let shot_before = if secret && mask.is_none() { None } else { self.shot(fg, seq, 'a', mask.as_slice()) };
        self.typing = Some(Typing {
            t_ms,
            fg,
            window,
            element: found.element,
            text: String::new(),
            secret,
            mask,
            shot_before,
            lag,
            uncertain: found.uncertain,
            seq,
        });
    }

    fn flush_typing(&mut self, capture_after: bool) {
        let Some(t) = self.typing.take() else { return };
        if !t.secret && t.text.is_empty() {
            return;
        }
        let state = if capture_after { Some(self.wait_stable(t.fg)) } else { None };
        let shot_after = match (capture_after, t.secret && t.mask.is_none()) {
            (true, false) => self.shot(t.fg, t.seq, 'b', t.mask.as_slice()),
            _ => None,
        };
        let c = Common {
            element: t.element,
            ocr_text: None,
            shot_before: t.shot_before,
            shot_after,
            uncertain: t.uncertain,
        };
        let kind = if t.secret {
            EventKind::Type { text: None, secret: true, length: None, c }
        } else {
            EventKind::Type { text: Some(t.text), secret: false, length: None, c }
        };
        self.write(Event { t_ms: t.t_ms, window: t.window, lag_ms: Some(t.lag), kind });
        if t.secret {
            self.warn(Warning::TextNotRecorded, t.t_ms);
        }
        if let Some(s) = state {
            self.write_state(t.t_ms, s);
        }
    }

    fn on_hotkey(&mut self, combo: Combo, at: At) {
        let At { t_ms, fg, window, lag, .. } = at;
        self.flush_typing(true);
        self.flush_scroll();
        self.focus_event(fg, t_ms, &window);
        self.write(Event {
            t_ms,
            window: window.clone(),
            lag_ms: Some(lag),
            kind: EventKind::Hotkey { keys: combo.to_string(), c: Common::default() },
        });
        if let Some(op) = clip_op_of_keys(combo) {
            self.write(Event {
                t_ms,
                window: window.clone(),
                lag_ms: None,
                kind: EventKind::Clipboard { op, source: ClipSource::Hotkey, cause_t_ms: t_ms },
            });
        }
        let state = self.wait_stable(fg);
        self.write_state(t_ms, state);
    }

    fn on_click(&mut self, button: MouseButton, x: i32, y: i32, at: At) {
        let At { t_ms, time, fg, window, lag } = at;
        self.flush_typing(true);
        self.flush_scroll();
        self.focus_event(fg, t_ms, &window);
        let double = self.last_click.is_some_and(|(b, px, py, pt)| {
            b == button
                && time.wrapping_sub(pt) <= DOUBLE_CLICK_MS
                && (x - px).abs() <= DOUBLE_CLICK_PX
                && (y - py).abs() <= DOUBLE_CLICK_PX
        });
        self.last_click = if double { None } else { Some((button, x, y, time)) };
        let found = self.lookup(self.d.element_at(x, y), fg, lag);
        let useful = found.element.as_ref().is_some_and(|e| !e.name.is_empty() || !e.automation_id.is_empty());
        let masks: Vec<Rect> = found.password_rect.into_iter().collect();
        let ocr_text = if useful {
            None
        } else {
            match self.d.ocr_around(fg, (x, y), OCR_RADIUS, &masks) {
                Ok(items) => nearest_text(&items, (x, y)),
                Err(OcrError::OcrTimeout | OcrError::Failed(_)) => None,
            }
        };
        if !useful && ocr_text.is_none() {
            self.warn(Warning::CoordinatesOnly, t_ms);
        }
        self.seq += 1;
        let seq = self.seq;
        let shot_before = self.shot(fg, seq, 'a', &masks);
        let state = self.wait_stable(fg);
        let shot_after = self.shot(fg, seq, 'b', &masks);
        let menu_op = found.element.as_ref().and_then(clip_op_of_menu);
        let button_name = match button {
            MouseButton::Left => "left",
            MouseButton::Right => "right",
            MouseButton::Middle => "middle",
        };
        let c = Common { element: found.element, ocr_text, shot_before, shot_after, uncertain: found.uncertain };
        self.write(Event {
            t_ms,
            window: window.clone(),
            lag_ms: Some(lag),
            kind: EventKind::Click { button: button_name.into(), x, y, double, c },
        });
        if let Some(op) = menu_op {
            self.write(Event {
                t_ms,
                window,
                lag_ms: None,
                kind: EventKind::Clipboard { op, source: ClipSource::Menu, cause_t_ms: t_ms },
            });
        }
        self.write_state(t_ms, state);
    }

    fn on_wheel(&mut self, delta: i32, horizontal: bool, x: i32, y: i32, at: At) {
        let At { t_ms, time, fg, window, lag } = at;
        self.flush_typing(true);
        let merge = self
            .scroll
            .as_ref()
            .is_some_and(|s| s.fg == fg && time.wrapping_sub(s.time) <= SCROLL_MERGE_MS && (s.dx != 0) == horizontal);
        if !merge {
            self.flush_scroll();
            self.focus_event(fg, t_ms, &window);
            let found = self.lookup(self.d.element_at(x, y), fg, lag);
            self.scroll = Some(Scroll {
                t_ms,
                time,
                fg,
                window,
                element: found.element,
                dx: 0,
                dy: 0,
                x,
                y,
                lag,
                uncertain: found.uncertain,
            });
        }
        if let Some(s) = self.scroll.as_mut() {
            s.time = time;
            let notches = if delta.abs() < WHEEL_DELTA { delta.signum() } else { delta / WHEEL_DELTA };
            if horizontal {
                s.dx += notches;
            } else {
                s.dy += notches;
            }
        }
    }

    fn flush_stale_scroll(&mut self) {
        if self.scroll.as_ref().is_some_and(|s| hooks::now_tick().wrapping_sub(s.time) > SCROLL_MERGE_MS) {
            self.flush_scroll();
        }
    }

    fn flush_scroll(&mut self) {
        let Some(s) = self.scroll.take() else { return };
        let c = Common { element: s.element, uncertain: s.uncertain, ..Common::default() };
        self.write(Event {
            t_ms: s.t_ms,
            window: s.window,
            lag_ms: Some(s.lag),
            kind: EventKind::Scroll { dx: s.dx, dy: s.dy, x: s.x, y: s.y, c },
        });
    }

    fn tree(&self, hwnd: isize) -> Option<HashSet<TreeKey>> {
        let all = self.d.find_all(hwnd, &Condition::default()).ok()?;
        Some(
            all.iter()
                .filter_map(|e| self.d.element_info(e).ok())
                .map(|i| TreeKey { role: i.role, name: i.name, automation_id: i.automation_id })
                .collect(),
        )
    }

    /// Chờ cây phần tử + tiêu đề cửa sổ focus không đổi trong 300 ms (tối đa 1,5 s); dừng sớm khi hành động
    /// kế tiếp đã tới (khi đó `state` không chắc chắn).
    // ponytail: so cả cây phần tử mỗi 100 ms; ứng dụng có cây rất lớn có thể chỉ kịp đọc 1 lần trong 1,5 s —
    // chuyển sang sự kiện UIA StructureChanged nếu đo thấy chậm.
    fn wait_stable(&mut self, fg_before: isize) -> StateRead {
        let before = match self.trees.get(&fg_before) {
            Some(t) => t.clone(),
            None => self.tree(fg_before).unwrap_or_default(),
        };
        let started = Instant::now();
        let read = |r: &Self| {
            let fg = r.d.foreground();
            let hwnd = fg.as_ref().map_or(fg_before, |w| w.hwnd);
            (hwnd, fg.map(|w| w.title).unwrap_or_default(), r.tree(hwnd).unwrap_or_default())
        };
        let mut last = read(self);
        let mut same_since = Instant::now();
        let mut cut = false;
        loop {
            if same_since.elapsed() >= STABLE_FOR || started.elapsed() >= STABLE_MAX {
                break;
            }
            if self.interrupted() {
                cut = true;
                break;
            }
            std::thread::sleep(POLL);
            let now = read(self);
            if now != last {
                last = now;
                same_since = Instant::now();
            }
        }
        let (hwnd, title, tree) = last;
        let mut new_elements: Vec<NewElement> = tree
            .difference(&before)
            .filter(|k| !k.role.is_empty())
            .map(|k| NewElement { name: k.name.clone(), role: k.role.clone(), automation_id: k.automation_id.clone() })
            .collect();
        new_elements.sort_by(|a, b| (&a.role, &a.name, &a.automation_id).cmp(&(&b.role, &b.name, &b.automation_id)));
        new_elements.truncate(trace::MAX_NEW_ELEMENTS);
        self.trees.insert(hwnd, tree);
        StateRead { title, new_elements, cut }
    }

    fn write_state(&mut self, after_t_ms: u64, s: StateRead) {
        let t_ms = self.now_t_ms().max(after_t_ms);
        let uncertain = if s.cut { vec![Uncertain::State] } else { Vec::new() };
        let window = self.d.foreground().map(|w| trace_window(&w));
        self.write(Event {
            t_ms,
            window,
            lag_ms: None,
            kind: EventKind::State { after_t_ms, focused_title: s.title, new_elements: s.new_elements, uncertain },
        });
    }
}

struct StateRead {
    title: String,
    new_elements: Vec<NewElement>,
    cut: bool,
}

/// Ký tự của phím theo bố cục bàn phím của cửa sổ đích (`ToUnicodeEx`, không đổi trạng thái phím chết).
fn translate(state: &[u8; 256], vk: u16, scan: u16, fg: isize) -> Option<String> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayout, ToUnicodeEx};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    let mut buf = [0u16; 8];
    // SAFETY: chỉ đọc bố cục bàn phím; `buf` và `state` là bộ đệm cục bộ đúng kích thước.
    let n = unsafe {
        let tid = GetWindowThreadProcessId(HWND(fg as *mut _), None);
        ToUnicodeEx(u32::from(vk), u32::from(scan), state, &mut buf, 4, Some(GetKeyboardLayout(tid)))
    };
    (n > 0).then(|| String::from_utf16_lossy(&buf[..n as usize]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        let items = vec![
            ("Far".to_string(), Rect::from_xywh([500, 500, 10, 10])),
            ("Lưu".to_string(), Rect::from_xywh([95, 95, 10, 10])),
        ];
        assert_eq!(nearest_text(&items, (100, 100)).as_deref(), Some("Lưu"));
        assert_eq!(clip_op_of_keys(Combo::parse("Ctrl+V").unwrap()), Some(ClipOp::Paste));
        assert_eq!(clip_op_of_keys(Combo::parse("Ctrl+Shift+V").unwrap()), None);
        let menu = |name: &str| ElementInfo {
            name: name.into(),
            role: "MenuItem".into(),
            automation_id: String::new(),
            class_name: String::new(),
            path: Vec::new(),
            rect: None,
            is_password: Some(false),
        };
        assert_eq!(clip_op_of_menu(&menu("Sao chép")), Some(ClipOp::Copy));
        assert_eq!(clip_op_of_menu(&menu("Paste…")), Some(ClipOp::Paste));
        assert_eq!(clip_op_of_menu(&menu("Save")), None);
        assert!(is_action(&RawEvent::Key { vk: 0x41, scan: 0, flags: 0, extra: 0, down: true, time: 0 }));
        assert!(!is_action(&RawEvent::Key { vk: 0xA2, scan: 0, flags: 0, extra: 0, down: true, time: 0 }));
        assert!(!is_action(&RawEvent::Key { vk: 0x41, scan: 0, flags: 0, extra: 0, down: false, time: 0 }));
    }
}
