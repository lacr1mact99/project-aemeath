//! FakeDesktop (T027).
#![allow(dead_code)]
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use teach_core::platform::input::{Dispatch, Event, Gate, InputBlocked, Op, Sender};
use teach_core::platform::ocr::OcrError;
use teach_core::platform::uia::{Condition, ElementInfo, UiaError};
use teach_core::platform::window::{self, FindResult, WindowInfo};
use teach_core::platform::{Desktop, ElementRef, Rect};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    SetValue { element: usize, text: String },
    Invoke { element: usize },
}

#[derive(Clone, Debug)]
pub struct FakeElement {
    pub window: isize,
    pub info: ElementInfo,
    pub value: Option<String>,
    pub password: Option<bool>,
}

struct RecordingSender(Arc<Mutex<Vec<Event>>>);

impl Sender for RecordingSender {
    fn send(&self, events: &[Event]) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).extend_from_slice(events);
        events.len()
    }
}

struct State {
    windows: Vec<WindowInfo>,
    foreground: Option<isize>,
    elevated: Vec<isize>,
    elements: Vec<FakeElement>,
    focused: Option<usize>,
    locked: bool,
    idle: Duration,
    ocr: Result<Vec<(String, Rect)>, OcrError>,
    effects: Vec<Effect>,
    launches: Vec<(String, Vec<String>)>,
    captures: Vec<(isize, PathBuf)>,
    capture_masks: Vec<Vec<Rect>>,
    delay: Duration,
    foreground_requests: Vec<isize>,
    unresponsive: bool,
}

type Reaction = Arc<dyn Fn(&FakeDesktop, &Op) + Send + Sync>;

/// Clones share all state, so a test can keep one and hand another to the engine.
#[derive(Clone)]
pub struct FakeDesktop {
    gate: Arc<Gate>,
    events: Arc<Mutex<Vec<Event>>>,
    state: Arc<Mutex<State>>,
    reaction: Arc<Mutex<Option<Reaction>>>,
}

impl Default for FakeDesktop {
    fn default() -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        FakeDesktop {
            gate: Arc::new(Gate::new(Arc::new(RecordingSender(Arc::clone(&events))))),
            events,
            reaction: Arc::new(Mutex::new(None)),
            state: Arc::new(Mutex::new(State {
                windows: Vec::new(),
                foreground: None,
                elevated: Vec::new(),
                elements: Vec::new(),
                focused: None,
                locked: false,
                idle: Duration::ZERO,
                ocr: Ok(Vec::new()),
                effects: Vec::new(),
                launches: Vec::new(),
                captures: Vec::new(),
                capture_masks: Vec::new(),
                delay: Duration::ZERO,
                foreground_requests: Vec::new(),
                unresponsive: false,
            })),
        }
    }
}

impl FakeDesktop {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn shared_gate(&self) -> Arc<Gate> {
        Arc::clone(&self.gate)
    }

    /// Runs after every input that went through the gate (the app reacting to it).
    pub fn on_input(&self, f: impl Fn(&FakeDesktop, &Op) + Send + Sync + 'static) {
        *self.reaction.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(f));
    }

    /// Every UIA lookup returns `TargetUnresponsive`.
    pub fn set_unresponsive(&self, on: bool) {
        self.state().unresponsive = on;
    }

    pub fn set_title(&self, hwnd: isize, title: &str) {
        if let Some(w) = self.state().windows.iter_mut().find(|w| w.hwnd == hwnd) {
            w.title = title.into();
        }
    }

    pub fn add_window(&self, window: WindowInfo) {
        self.state().windows.push(window);
    }

    /// Returns the element's index, as used by [`Effect`] and [`FakeDesktop::set_focused`].
    pub fn add_element(&self, element: FakeElement) -> usize {
        let mut s = self.state();
        s.elements.push(element);
        s.elements.len() - 1
    }

    pub fn set_foreground(&self, hwnd: Option<isize>) {
        self.state().foreground = hwnd;
    }

    pub fn set_elevated(&self, hwnd: isize) {
        self.state().elevated.push(hwnd);
    }

    pub fn set_focused(&self, element: Option<usize>) {
        self.state().focused = element;
    }

    pub fn set_locked(&self, locked: bool) {
        self.state().locked = locked;
    }

    pub fn set_idle(&self, idle: Duration) {
        self.state().idle = idle;
    }

    pub fn set_ocr(&self, result: Result<Vec<(String, Rect)>, OcrError>) {
        self.state().ocr = result;
    }

    pub fn set_value_of(&self, element: usize, value: &str) {
        self.state().elements[element].value = Some(value.into());
    }

    pub fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn effects(&self) -> Vec<Effect> {
        self.state().effects.clone()
    }

    pub fn launches(&self) -> Vec<(String, Vec<String>)> {
        self.state().launches.clone()
    }

    pub fn captures(&self) -> Vec<(isize, PathBuf)> {
        self.state().captures.clone()
    }

    /// Masks passed to each capture, in capture order.
    pub fn capture_masks(&self) -> Vec<Vec<Rect>> {
        self.state().capture_masks.clone()
    }

    /// Delay added to every UIA lookup and capture (slow target).
    pub fn set_delay(&self, delay: Duration) {
        self.state().delay = delay;
    }

    fn hung(&self) -> Result<(), UiaError> {
        if self.state().unresponsive { Err(UiaError::TargetUnresponsive) } else { Ok(()) }
    }

    fn pause(&self) {
        let d = self.state().delay;
        if !d.is_zero() {
            std::thread::sleep(d);
        }
    }

    pub fn foreground_requests(&self) -> Vec<isize> {
        self.state().foreground_requests.clone()
    }

    fn index(element: &ElementRef) -> Result<usize, UiaError> {
        element.downcast_ref::<usize>().copied().ok_or_else(|| UiaError::Failed("foreign_element".into()))
    }

    fn read<R>(&self, element: &ElementRef, f: impl FnOnce(&FakeElement) -> R) -> Result<R, UiaError> {
        let i = Self::index(element)?;
        let s = self.state();
        s.elements.get(i).map(f).ok_or_else(|| UiaError::Failed("stale_element".into()))
    }
}

fn matches(info: &ElementInfo, c: &Condition) -> bool {
    c.automation_id.as_ref().is_none_or(|v| &info.automation_id == v)
        && c.name.as_ref().is_none_or(|v| &info.name == v)
        && c.role.as_ref().is_none_or(|v| info.role.eq_ignore_ascii_case(v))
}

fn area(r: &Rect) -> i64 {
    i64::from(r.right - r.left) * i64::from(r.bottom - r.top)
}

impl Desktop for FakeDesktop {
    fn gate(&self) -> &Gate {
        &self.gate
    }

    fn element_at(&self, x: i32, y: i32) -> Result<ElementRef, UiaError> {
        self.pause();
        self.hung()?;
        let s = self.state();
        s.elements
            .iter()
            .enumerate()
            .filter(|(_, e)| e.info.rect.is_some_and(|r| r.contains(x, y)))
            .min_by_key(|(_, e)| e.info.rect.map_or(i64::MAX, |r| area(&r)))
            .map(|(i, _)| ElementRef::new(i))
            .ok_or_else(|| UiaError::Failed("no_element_at_point".into()))
    }

    fn focused_element(&self) -> Result<ElementRef, UiaError> {
        self.pause();
        self.state().focused.map(ElementRef::new).ok_or_else(|| UiaError::Failed("no_focus".into()))
    }

    fn find_all(&self, window: isize, condition: &Condition) -> Result<Vec<ElementRef>, UiaError> {
        self.hung()?;
        let s = self.state();
        Ok(s.elements
            .iter()
            .enumerate()
            .filter(|(_, e)| e.window == window && matches(&e.info, condition))
            .map(|(i, _)| ElementRef::new(i))
            .collect())
    }

    fn element_info(&self, element: &ElementRef) -> Result<ElementInfo, UiaError> {
        self.read(element, |e| e.info.clone())
    }

    fn is_password(&self, element: &ElementRef) -> Option<bool> {
        self.read(element, |e| e.password).ok().flatten()
    }

    fn value(&self, element: &ElementRef) -> Result<String, UiaError> {
        self.read(element, |e| e.value.clone())?.ok_or_else(|| UiaError::Failed("no_value_pattern".into()))
    }

    fn set_value(&self, element: &ElementRef, text: String) -> Dispatch<Result<(), UiaError>> {
        let index = match Self::index(element) {
            Ok(i) => i,
            Err(e) => return Dispatch::Sent(Err(e)),
        };
        self.gate.dispatch_effect(|| {
            let mut s = self.state();
            s.effects.push(Effect::SetValue { element: index, text: text.clone() });
            match s.elements.get_mut(index) {
                Some(e) => {
                    e.value = Some(text);
                    Ok(())
                }
                None => Err(UiaError::Failed("stale_element".into())),
            }
        })
    }

    fn invoke(&self, element: &ElementRef) -> Dispatch<Result<(), UiaError>> {
        let index = match Self::index(element) {
            Ok(i) => i,
            Err(e) => return Dispatch::Sent(Err(e)),
        };
        self.gate.dispatch_effect(|| {
            self.state().effects.push(Effect::Invoke { element: index });
            Ok(())
        })
    }

    fn send_input(&self, op: &Op) -> Dispatch<Result<(), InputBlocked>> {
        let sent = self.gate.dispatch(op);
        let reaction = self.reaction.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let (Dispatch::Sent(_), Some(f)) = (&sent, reaction) {
            f(self, op);
        }
        sent
    }

    fn find_window(&self, process: &str, title_contains: Option<&str>) -> FindResult {
        window::select(self.state().windows.clone(), process, title_contains)
    }

    fn foreground(&self) -> Option<WindowInfo> {
        let s = self.state();
        s.windows.iter().find(|w| Some(w.hwnd) == s.foreground).cloned()
    }

    fn window_info(&self, hwnd: isize) -> Option<WindowInfo> {
        self.state().windows.iter().find(|w| w.hwnd == hwnd).cloned()
    }

    fn bring_to_foreground(&self, hwnd: isize) -> Result<(), String> {
        let activate = || {
            let mut s = self.state();
            s.foreground_requests.push(hwnd);
            if s.windows.iter().any(|w| w.hwnd == hwnd) {
                s.foreground = Some(hwnd);
                Ok(())
            } else {
                Err("set_foreground_refused".to_string())
            }
        };
        match self.gate.dispatch_effect(activate) {
            Dispatch::Sent(result) => result,
            Dispatch::NotSent => Err("stopped".into()),
        }
    }

    fn launch(&self, path: &str, args: &[String]) -> Result<u32, String> {
        let start = || {
            let mut s = self.state();
            s.launches.push((path.into(), args.to_vec()));
            Ok(s.launches.len() as u32)
        };
        match self.gate.dispatch_effect(start) {
            Dispatch::Sent(result) => result,
            Dispatch::NotSent => Err("stopped".into()),
        }
    }

    fn is_elevated(&self, hwnd: isize) -> bool {
        self.state().elevated.contains(&hwnd)
    }

    fn capture(&self, hwnd: isize, masks: &[Rect], out: &Path) -> Result<(u32, u32), String> {
        self.pause();
        image::RgbaImage::new(1, 1).save(out).map_err(|e| e.to_string())?;
        let mut s = self.state();
        s.captures.push((hwnd, out.to_path_buf()));
        s.capture_masks.push(masks.to_vec());
        Ok((1, 1))
    }

    fn ocr_around(
        &self,
        _hwnd: isize,
        _point: (i32, i32),
        _radius: i32,
        _masks: &[Rect],
    ) -> Result<Vec<(String, Rect)>, OcrError> {
        self.state().ocr.clone()
    }

    fn is_locked(&self) -> bool {
        self.state().locked
    }

    fn idle(&self) -> Duration {
        self.state().idle
    }
}
