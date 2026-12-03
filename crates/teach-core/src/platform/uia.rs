use std::fmt;
use std::time::{Duration, Instant};

use uiautomation::patterns::{UIInvokePattern, UISelectionItemPattern, UITogglePattern, UIValuePattern};
use uiautomation::types::{Point, ToggleState, TreeScope, UIProperty};
use uiautomation::variants::Variant;
use uiautomation::{UIAutomation, UIElement};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    TokenIntegrityLevel,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{CUIAutomation8, IUIAutomation, IUIAutomation2, UIA_E_TIMEOUT};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
use windows::core::Interface;

use super::Rect;

pub const CALL_TIMEOUT: Duration = Duration::from_secs(5);
pub const RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_PATH_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiaError {
    TargetUnresponsive,
    Failed(String),
}

impl fmt::Display for UiaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UiaError::TargetUnresponsive => f.write_str("target_unresponsive"),
            UiaError::Failed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for UiaError {}

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub timeout: Duration,
    pub retry_delay: Duration,
    pub retries: u32,
}

pub const READ_POLICY: Policy = Policy { timeout: CALL_TIMEOUT, retry_delay: RETRY_DELAY, retries: 1 };
pub const NO_RETRY_POLICY: Policy = Policy { timeout: CALL_TIMEOUT, retry_delay: RETRY_DELAY, retries: 0 };

/// Runs `f`; a `TargetUnresponsive` result, or a `Failed` result that took at least `timeout`, counts as a
/// timeout. A timeout is retried `retries` times after `retry_delay`; the last timeout is returned as
/// `TargetUnresponsive`. Any other result is returned as is.
pub fn run_with_policy<T>(policy: &Policy, mut f: impl FnMut() -> Result<T, UiaError>) -> Result<T, UiaError> {
    let mut retries_left = policy.retries;
    loop {
        let start = Instant::now();
        let result = f();
        let timed_out = match &result {
            Ok(_) => false,
            Err(UiaError::TargetUnresponsive) => true,
            Err(UiaError::Failed(_)) => start.elapsed() >= policy.timeout,
        };
        if !timed_out {
            return result;
        }
        if retries_left == 0 {
            return Err(UiaError::TargetUnresponsive);
        }
        retries_left -= 1;
        std::thread::sleep(policy.retry_delay);
    }
}

fn lift(e: uiautomation::Error) -> UiaError {
    if e.code() == UIA_E_TIMEOUT as i32 {
        UiaError::TargetUnresponsive
    } else {
        UiaError::Failed(e.to_string())
    }
}

fn call<T>(policy: &Policy, mut f: impl FnMut() -> uiautomation::Result<T>) -> Result<T, UiaError> {
    run_with_policy(policy, || f().map_err(lift))
}

fn call_or_default<T: Default>(mut f: impl FnMut() -> uiautomation::Result<T>) -> Result<T, UiaError> {
    match call(&READ_POLICY, &mut f) {
        Err(UiaError::Failed(_)) => Ok(T::default()),
        r => r,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ElementInfo {
    pub name: String,
    pub role: String,
    pub automation_id: String,
    pub class_name: String,
    pub path: Vec<String>,
    /// Physical pixels; convert with [`Rect::to_xywh`] for the `[x, y, w, h]` of `trace::ElementInfo`.
    pub rect: Option<Rect>,
    pub enabled: bool,
    pub focused: bool,
    pub selected: bool,
    /// `None` when the element has no toggle state or it is indeterminate.
    pub checked: Option<bool>,
}

/// Property filters ANDed together; an empty condition matches every descendant.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Condition {
    pub automation_id: Option<String>,
    pub role: Option<String>,
    pub name: Option<String>,
}

pub struct Uia {
    auto: UIAutomation,
}

pub struct Element {
    el: UIElement,
    auto: UIAutomation,
}

struct MtaSend<T>(T);

// UIA objects created under MTA are free-threaded; the wrapped element only moves to the worker that runs the op.
unsafe impl<T> Send for MtaSend<T> {}

impl Uia {
    /// Initialises COM as MTA on the calling thread and sets the 5 s connection/transaction timeouts.
    /// Call once on each worker thread that talks to UIA.
    pub fn new() -> Result<Uia, UiaError> {
        let failed = |e: windows::core::Error| UiaError::Failed(e.to_string());
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().map_err(failed)?;
            let raw: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_ALL).map_err(failed)?;
            let a2: IUIAutomation2 = raw.cast().map_err(failed)?;
            let ms = CALL_TIMEOUT.as_millis() as u32;
            a2.SetConnectionTimeout(ms).map_err(failed)?;
            a2.SetTransactionTimeout(ms).map_err(failed)?;
            Ok(Uia { auto: UIAutomation::from(raw) })
        }
    }

    fn wrap(&self, el: UIElement) -> Element {
        Element { el, auto: self.auto.clone() }
    }

    pub fn element_at(&self, x: i32, y: i32) -> Result<Element, UiaError> {
        call(&READ_POLICY, || self.auto.element_from_point(Point::new(x, y))).map(|e| self.wrap(e))
    }

    pub fn focused_element(&self) -> Result<Element, UiaError> {
        call(&READ_POLICY, || self.auto.get_focused_element()).map(|e| self.wrap(e))
    }

    pub fn find_all(&self, window: isize, condition: &Condition) -> Result<Vec<Element>, UiaError> {
        let root = call(&READ_POLICY, || self.auto.element_from_handle(HWND(window as _).into()))?;
        let mut uia_condition = self.auto.create_true_condition().map_err(lift)?;
        let filters = [
            (UIProperty::AutomationId, &condition.automation_id),
            (UIProperty::Name, &condition.name),
        ];
        for (property, value) in filters {
            if let Some(v) = value {
                let c = self
                    .auto
                    .create_property_condition(property, Variant::from(v.as_str()), None)
                    .map_err(lift)?;
                uia_condition = self.auto.create_and_condition(uia_condition, c).map_err(lift)?;
            }
        }
        let found = call(&READ_POLICY, || root.find_all(TreeScope::Descendants, &uia_condition))?;
        let mut out = Vec::new();
        for el in found {
            if let Some(role) = &condition.role {
                let r = call_or_default(|| el.get_control_type().map(|c| format!("{c:?}")))?;
                if !r.eq_ignore_ascii_case(role) {
                    continue;
                }
            }
            out.push(self.wrap(el));
        }
        Ok(out)
    }
}

impl Element {
    pub fn info(&self) -> Result<ElementInfo, UiaError> {
        let el = &self.el;
        let rect = call(&READ_POLICY, || {
            el.get_bounding_rectangle()
                .map(|r| Some(Rect { left: r.get_left(), top: r.get_top(), right: r.get_right(), bottom: r.get_bottom() }))
        })?;
        let selected = call_or_default(|| {
            el.get_pattern::<UISelectionItemPattern>().and_then(|p| p.is_selected())
        })?;
        let checked = call_or_default(|| {
            el.get_pattern::<UITogglePattern>().and_then(|p| p.get_toggle_state()).map(|s| match s {
                ToggleState::On => Some(true),
                ToggleState::Off => Some(false),
                _ => None,
            })
        })?;
        Ok(ElementInfo {
            name: call(&READ_POLICY, || el.get_name())?,
            role: call(&READ_POLICY, || el.get_control_type().map(|c| format!("{c:?}")))?,
            automation_id: call_or_default(|| el.get_automation_id())?,
            class_name: call_or_default(|| el.get_classname())?,
            path: self.path()?,
            rect,
            enabled: call_or_default(|| el.is_enabled())?,
            focused: call_or_default(|| el.has_keyboard_focus())?,
            selected,
            checked,
        })
    }

    fn path(&self) -> Result<Vec<String>, UiaError> {
        let walker = call(&READ_POLICY, || self.auto.get_control_view_walker())?;
        let root = call(&READ_POLICY, || self.auto.get_root_element())?;
        let role = |e: &UIElement| call_or_default(|| e.get_control_type().map(|c| format!("{c:?}")));
        let mut path = vec![role(&self.el)?];
        let mut current = self.el.clone();
        while path.len() < MAX_PATH_DEPTH {
            let parent = match call(&READ_POLICY, || walker.get_parent(&current)) {
                Ok(parent) => parent,
                Err(UiaError::TargetUnresponsive) => return Err(UiaError::TargetUnresponsive),
                Err(UiaError::Failed(_)) => break,
            };
            if self.auto.compare_elements(&parent, &root).unwrap_or(true) {
                break;
            }
            path.push(role(&parent)?);
            current = parent;
        }
        path.reverse();
        Ok(path)
    }

    /// `Some(true)` / `Some(false)` when UIA answers, `None` when the element or property cannot be read
    /// (callers must treat `None` as a possible password field, research R-4).
    pub fn is_password(&self) -> Option<bool> {
        call(&READ_POLICY, || self.el.is_password()).ok()
    }

    pub fn value(&self) -> Result<String, UiaError> {
        call(&READ_POLICY, || self.el.get_pattern::<UIValuePattern>().and_then(|p| p.get_value()))
    }
}

/// Side effect for `Gate::dispatch_effect`: nothing is sent until the returned closure runs. Not retried: a
/// retry would start a new call after the Gate may have been stopped; the runner retries through the Gate.
pub fn set_value_op(element: &Element, text: String) -> impl FnOnce() -> Result<(), UiaError> + Send + use<> {
    let el = MtaSend(element.el.clone());
    move || {
        let el = el;
        call(&NO_RETRY_POLICY, || el.0.get_pattern::<UIValuePattern>().and_then(|p| p.set_value(&text)))
    }
}

/// Side effect for `Gate::dispatch`. Not retried on a timeout: a second `Invoke` could fire the action twice.
pub fn invoke_op(element: &Element) -> impl FnOnce() -> Result<(), UiaError> + Send + use<> {
    let el = MtaSend(element.el.clone());
    move || {
        let el = el;
        call(&NO_RETRY_POLICY, || el.0.get_pattern::<UIInvokePattern>().and_then(|p| p.invoke()))
    }
}

fn integrity_rid(process: HANDLE) -> Option<u32> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
        let mut len = 0u32;
        let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut len);
        let mut buf = vec![0u8; len as usize];
        let read = GetTokenInformation(token, TokenIntegrityLevel, Some(buf.as_mut_ptr().cast()), len, &mut len);
        let _ = CloseHandle(token);
        read.ok()?;
        let sid = (*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        (count > 0).then(|| *GetSidSubAuthority(sid, u32::from(count) - 1))
    }
}

/// True when the window's process runs at a higher integrity level than this process (UIPI then blocks
/// input and UIA). A process whose level cannot be read counts as elevated.
pub fn is_elevated(window: isize) -> bool {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(HWND(window as _), Some(&mut pid));
        let Ok(target) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return true;
        };
        let target_rid = integrity_rid(target);
        let _ = CloseHandle(target);
        match (target_rid, integrity_rid(GetCurrentProcess())) {
            (Some(t), Some(own)) => t > own,
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const FAST: Policy = Policy {
        timeout: Duration::from_millis(30),
        retry_delay: Duration::from_millis(60),
        retries: 1,
    };

    #[test]
    fn success_first_try_no_retry() {
        let calls = Cell::new(0);
        let r = run_with_policy(&FAST, || {
            calls.set(calls.get() + 1);
            Ok(7)
        });
        assert_eq!(r, Ok(7));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn timeout_then_success_waits_retry_delay() {
        let calls = Cell::new(0);
        let start = Instant::now();
        let r = run_with_policy(&FAST, || {
            calls.set(calls.get() + 1);
            if calls.get() == 1 { Err(UiaError::TargetUnresponsive) } else { Ok("ok") }
        });
        assert_eq!(r, Ok("ok"));
        assert_eq!(calls.get(), 2);
        assert!(start.elapsed() >= FAST.retry_delay);
    }

    #[test]
    fn two_timeouts_give_target_unresponsive_after_one_retry() {
        let calls = Cell::new(0);
        let start = Instant::now();
        let r: Result<(), _> = run_with_policy(&FAST, || {
            calls.set(calls.get() + 1);
            Err(UiaError::TargetUnresponsive)
        });
        assert_eq!(r, Err(UiaError::TargetUnresponsive));
        assert_eq!(calls.get(), 2);
        assert!(start.elapsed() >= FAST.retry_delay);
    }

    #[test]
    fn slow_failure_counts_as_timeout() {
        let calls = Cell::new(0);
        let r: Result<(), _> = run_with_policy(&FAST, || {
            calls.set(calls.get() + 1);
            std::thread::sleep(FAST.timeout);
            Err(UiaError::Failed("rpc".into()))
        });
        assert_eq!(r, Err(UiaError::TargetUnresponsive));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn fast_failure_is_returned_without_retry() {
        let calls = Cell::new(0);
        let r: Result<(), _> = run_with_policy(&FAST, || {
            calls.set(calls.get() + 1);
            Err(UiaError::Failed("no pattern".into()))
        });
        assert_eq!(r, Err(UiaError::Failed("no pattern".into())));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn zero_retries_policy_does_not_retry() {
        let calls = Cell::new(0);
        let policy = Policy { retries: 0, ..FAST };
        let r: Result<(), _> = run_with_policy(&policy, || {
            calls.set(calls.get() + 1);
            Err(UiaError::TargetUnresponsive)
        });
        assert_eq!(r, Err(UiaError::TargetUnresponsive));
        assert_eq!(calls.get(), 1);
    }
}
