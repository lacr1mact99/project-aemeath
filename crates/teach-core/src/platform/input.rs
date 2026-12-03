use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
    VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

/// `dwExtraInfo` of every input injected by the core; hooks use it to tell core input from user input.
pub const TEACH_MAGIC: usize = 0x7EAC_4A5C;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Platform-neutral input event handed to a [`Sender`]. Mouse coordinates are physical screen pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    MouseMove { x: i32, y: i32 },
    MouseButton { button: MouseButton, down: bool },
    Wheel { delta: i32 },
    Key { vk: u16, down: bool },
    Unit { unit: u16, down: bool },
}

/// Operation routed through [`Gate::dispatch`]. Each op is sent as one batch, so a stop never splits it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    MouseMove { x: i32, y: i32 },
    Click { x: i32, y: i32, button: MouseButton },
    MouseDown(MouseButton),
    MouseUp(MouseButton),
    Scroll { delta: i32 },
    KeyDown(u16),
    KeyUp(u16),
    Hotkey(Vec<u16>),
    Text(String),
}

/// Result of a dispatch. `NotSent` means the gate was stopped and nothing was performed.
#[derive(Debug, PartialEq, Eq)]
pub enum Dispatch<R = ()> {
    NotSent,
    Sent(R),
}

/// Delivers input events to the desktop. Implemented by [`SystemSender`] and by fakes in tests.
pub trait Sender: Send + Sync {
    /// Returns how many events were actually injected (fewer when blocked, e.g. by UIPI or a secure desktop).
    fn send(&self, events: &[Event]) -> usize;
}

/// `SendInput` injected only the first `sent` events of an op.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputBlocked {
    pub sent: usize,
}

pub struct SystemSender;

impl Sender for SystemSender {
    fn send(&self, events: &[Event]) -> usize {
        let desk = unsafe {
            VirtualDesk {
                left: GetSystemMetrics(SM_XVIRTUALSCREEN),
                top: GetSystemMetrics(SM_YVIRTUALSCREEN),
                width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
                height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
            }
        };
        let inputs: Vec<INPUT> = events.iter().map(|e| to_input(e, desk)).collect();
        unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) as usize }
    }
}

#[derive(Clone, Copy)]
struct VirtualDesk {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

impl VirtualDesk {
    fn normalize(self, x: i32, y: i32) -> (i32, i32) {
        let scale = |at: i32, origin: i32, extent: i32| {
            ((at as i64 - origin as i64) * 65535 / (extent as i64 - 1).max(1)).clamp(0, 65535) as i32
        };
        (scale(x, self.left, self.width), scale(y, self.top, self.height))
    }
}

fn to_input(event: &Event, desk: VirtualDesk) -> INPUT {
    match *event {
        Event::MouseMove { x, y } => {
            let (absolute_x, absolute_y) = desk.normalize(x, y);
            mouse_input(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, absolute_x, absolute_y, 0)
        }
        Event::MouseButton { button, down } => mouse_input(button_flag(button, down), 0, 0, 0),
        Event::Wheel { delta } => mouse_input(MOUSEEVENTF_WHEEL, 0, 0, delta as u32),
        Event::Key { vk, down } => key_input(VIRTUAL_KEY(vk), 0, KEYBD_EVENT_FLAGS(0), down),
        Event::Unit { unit, down } => key_input(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE, down),
    }
}

fn button_flag(button: MouseButton, down: bool) -> MOUSE_EVENT_FLAGS {
    match (button, down) {
        (MouseButton::Left, true) => MOUSEEVENTF_LEFTDOWN,
        (MouseButton::Left, false) => MOUSEEVENTF_LEFTUP,
        (MouseButton::Right, true) => MOUSEEVENTF_RIGHTDOWN,
        (MouseButton::Right, false) => MOUSEEVENTF_RIGHTUP,
        (MouseButton::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
        (MouseButton::Middle, false) => MOUSEEVENTF_MIDDLEUP,
    }
}

fn mouse_input(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, mouse_data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: mouse_data, dwFlags: flags, time: 0, dwExtraInfo: TEACH_MAGIC },
        },
    }
}

fn key_input(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS, down: bool) -> INPUT {
    let up_flag = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags | up_flag, time: 0, dwExtraInfo: TEACH_MAGIC },
        },
    }
}

fn events_for(op: &Op) -> Vec<Event> {
    match op {
        Op::MouseMove { x, y } => vec![Event::MouseMove { x: *x, y: *y }],
        Op::Click { x, y, button } => vec![
            Event::MouseMove { x: *x, y: *y },
            Event::MouseButton { button: *button, down: true },
            Event::MouseButton { button: *button, down: false },
        ],
        Op::MouseDown(button) => vec![Event::MouseButton { button: *button, down: true }],
        Op::MouseUp(button) => vec![Event::MouseButton { button: *button, down: false }],
        Op::Scroll { delta } => vec![Event::Wheel { delta: *delta }],
        Op::KeyDown(vk) => vec![Event::Key { vk: *vk, down: true }],
        Op::KeyUp(vk) => vec![Event::Key { vk: *vk, down: false }],
        Op::Hotkey(keys) => keys
            .iter()
            .map(|&vk| Event::Key { vk, down: true })
            .chain(keys.iter().rev().map(|&vk| Event::Key { vk, down: false }))
            .collect(),
        Op::Text(text) => text
            .encode_utf16()
            .flat_map(|unit| [Event::Unit { unit, down: true }, Event::Unit { unit, down: false }])
            .collect(),
    }
}

#[derive(Default)]
struct State {
    stopped: bool,
    late_effect_possible: bool,
    in_flight: usize,
    sent: u64,
    held_keys: BTreeSet<u16>,
    held_buttons: BTreeSet<MouseButton>,
}

impl State {
    fn take_held(&mut self) -> Vec<Event> {
        let keys = std::mem::take(&mut self.held_keys);
        let buttons = std::mem::take(&mut self.held_buttons);
        keys.into_iter()
            .map(|vk| Event::Key { vk, down: false })
            .chain(buttons.into_iter().map(|button| Event::MouseButton { button, down: false }))
            .collect()
    }

    fn track(&mut self, events: &[Event]) {
        for event in events {
            match *event {
                Event::Key { vk, down: true } => {
                    self.held_keys.insert(vk);
                }
                Event::Key { vk, down: false } => {
                    self.held_keys.remove(&vk);
                }
                Event::MouseButton { button, down: true } => {
                    self.held_buttons.insert(button);
                }
                Event::MouseButton { button, down: false } => {
                    self.held_buttons.remove(&button);
                }
                Event::MouseMove { .. } | Event::Wheel { .. } | Event::Unit { .. } => {}
            }
        }
    }
}

struct InFlight<'a>(&'a Gate);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.state().in_flight -= 1;
    }
}

/// The only way the core emits input or side-effecting UIA calls (plan D-1). Share it via `Arc<Gate>`.
///
/// Dispatching checks the stop flag, records the dispatch and marks it in flight under one short mutex, then
/// performs it with the mutex released. After [`Gate::stop`] returns, no new dispatch begins.
pub struct Gate {
    state: Mutex<State>,
    sender: Arc<dyn Sender>,
}

impl Gate {
    pub fn new(sender: Arc<dyn Sender>) -> Self {
        Gate { state: Mutex::new(State::default()), sender }
    }

    pub fn system() -> Self {
        Gate::new(Arc::new(SystemSender))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends `op` unless the gate is stopped. Held keys and buttons are tracked from what was injected; a key
    /// pressed by a send that overlapped [`Gate::stop`] is released right after it, so nothing stays held.
    pub fn dispatch(&self, op: &Op) -> Dispatch<Result<(), InputBlocked>> {
        let events = events_for(op);
        let Dispatch::Sent(sent) = self.dispatch_effect(|| self.sender.send(&events).min(events.len())) else {
            return Dispatch::NotSent;
        };
        let stranded = {
            let mut state = self.state();
            state.track(&events[..sent]);
            if state.stopped { state.take_held() } else { Vec::new() }
        };
        if !stranded.is_empty() {
            self.sender.send(&stranded);
        }
        Dispatch::Sent(if sent == events.len() { Ok(()) } else { Err(InputBlocked { sent }) })
    }

    /// Runs a side-effecting call (UIA `Invoke`/`SetValue`, window activation, launching an app) under the same
    /// stop rule as [`Gate::dispatch`].
    pub fn dispatch_effect<R>(&self, effect: impl FnOnce() -> R) -> Dispatch<R> {
        let _in_flight = {
            let mut state = self.state();
            if state.stopped {
                return Dispatch::NotSent;
            }
            state.sent += 1;
            state.in_flight += 1;
            InFlight(self)
        };
        Dispatch::Sent(effect())
    }

    /// Sets the stop flag; idempotent and callable from any thread. Returns whether a dispatch was in flight
    /// when the flag was first set, i.e. whether `late_effect_possible`.
    pub fn stop(&self) -> bool {
        let mut state = self.state();
        if !state.stopped {
            state.stopped = true;
            state.late_effect_possible = state.in_flight > 0;
        }
        state.late_effect_possible
    }

    /// Re-arms the gate for a new run and clears `late_effect_possible`.
    pub fn reset(&self) {
        let mut state = self.state();
        state.stopped = false;
        state.late_effect_possible = false;
        state.sent = 0;
    }

    pub fn is_stopped(&self) -> bool {
        self.state().stopped
    }

    pub fn late_effect_possible(&self) -> bool {
        self.state().late_effect_possible
    }

    /// Number of dispatches that have begun since construction or the last [`Gate::reset`].
    pub fn sent_count(&self) -> u64 {
        self.state().sent
    }

    /// Releases every held key and mouse button. Callable from any thread (the hook thread) and allowed
    /// after stop. Returns how many releases were sent.
    pub fn release_all_held(&self) -> usize {
        let events = self.state().take_held();
        if !events.is_empty() {
            self.sender.send(&events);
        }
        events.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_spans_virtual_desk_including_negative_origin() {
        let desk = VirtualDesk { left: -1920, top: 0, width: 3840, height: 1080 };
        assert_eq!(desk.normalize(-1920, 0), (0, 0));
        assert_eq!(desk.normalize(1919, 1079), (65535, 65535));
        assert_eq!(desk.normalize(0, 0).0, 1920 * 65535 / 3839);
    }
    use std::sync::mpsc;
    use std::time::Duration;

    #[derive(Default)]
    struct FakeSender {
        sent: Mutex<Vec<Vec<Event>>>,
    }

    impl FakeSender {
        fn batches(&self) -> usize {
            self.sent.lock().unwrap().len()
        }
        fn events(&self) -> Vec<Event> {
            self.sent.lock().unwrap().iter().flatten().copied().collect()
        }
    }

    impl Sender for FakeSender {
        fn send(&self, events: &[Event]) -> usize {
            self.sent.lock().unwrap().push(events.to_vec());
            events.len()
        }
    }

    fn gate_with_fake() -> (Arc<Gate>, Arc<FakeSender>) {
        let fake = Arc::new(FakeSender::default());
        (Arc::new(Gate::new(fake.clone())), fake)
    }

    #[test]
    fn dispatch_before_stop_sends() {
        let (gate, fake) = gate_with_fake();
        assert_eq!(gate.dispatch(&Op::KeyDown(0x41)), Dispatch::Sent(Ok(())));
        assert_eq!(fake.events(), vec![Event::Key { vk: 0x41, down: true }]);
        assert_eq!(gate.sent_count(), 1);
    }

    #[test]
    fn dispatch_after_stop_is_not_sent() {
        let (gate, fake) = gate_with_fake();
        assert!(!gate.stop());
        assert_eq!(gate.dispatch(&Op::Click { x: 1, y: 2, button: MouseButton::Left }), Dispatch::NotSent);
        assert_eq!(gate.dispatch(&Op::Text("a".into())), Dispatch::NotSent);
        assert_eq!(gate.dispatch_effect(|| 7), Dispatch::NotSent);
        assert_eq!(fake.batches(), 0);
        assert_eq!(gate.sent_count(), 0);
    }

    #[test]
    fn effect_runs_closure_and_returns_value() {
        let (gate, fake) = gate_with_fake();
        assert_eq!(gate.dispatch_effect(|| 7), Dispatch::Sent(7));
        assert_eq!(fake.batches(), 0);
        assert_eq!(gate.sent_count(), 1);
    }

    #[test]
    fn stop_is_idempotent_and_reset_rearms() {
        let (gate, fake) = gate_with_fake();
        gate.stop();
        gate.stop();
        assert!(gate.is_stopped());
        gate.reset();
        assert!(!gate.is_stopped());
        assert_eq!(gate.dispatch(&Op::Scroll { delta: -120 }), Dispatch::Sent(Ok(())));
        assert_eq!(fake.events(), vec![Event::Wheel { delta: -120 }]);
    }

    #[test]
    fn text_is_sent_as_utf16_unit_pairs() {
        let (gate, fake) = gate_with_fake();
        gate.dispatch(&Op::Text("Ươ".into()));
        let units: Vec<u16> = "Ươ".encode_utf16().collect();
        let expected: Vec<Event> = units
            .iter()
            .flat_map(|&unit| [Event::Unit { unit, down: true }, Event::Unit { unit, down: false }])
            .collect();
        assert_eq!(fake.events(), expected);
    }

    #[test]
    fn hotkey_presses_in_order_and_releases_in_reverse() {
        let (gate, fake) = gate_with_fake();
        gate.dispatch(&Op::Hotkey(vec![0x11, 0x43]));
        assert_eq!(
            fake.events(),
            vec![
                Event::Key { vk: 0x11, down: true },
                Event::Key { vk: 0x43, down: true },
                Event::Key { vk: 0x43, down: false },
                Event::Key { vk: 0x11, down: false },
            ]
        );
        assert_eq!(gate.release_all_held(), 0);
    }

    #[test]
    fn held_keys_and_buttons_are_released_after_stop() {
        let (gate, fake) = gate_with_fake();
        gate.dispatch(&Op::KeyDown(0x10));
        gate.dispatch(&Op::KeyDown(0x41));
        gate.dispatch(&Op::KeyUp(0x41));
        gate.dispatch(&Op::MouseDown(MouseButton::Right));
        gate.stop();
        let before = fake.batches();
        assert_eq!(gate.release_all_held(), 2);
        let released: Vec<Event> = fake.events().split_off(fake.events().len() - 2);
        assert_eq!(
            released,
            vec![Event::Key { vk: 0x10, down: false }, Event::MouseButton { button: MouseButton::Right, down: false }]
        );
        assert_eq!(fake.batches(), before + 1);
        assert_eq!(gate.release_all_held(), 0);
        assert_eq!(fake.batches(), before + 1);
    }

    #[test]
    fn no_dispatch_begins_after_stop_returns() {
        for _ in 0..50 {
            let (gate, fake) = gate_with_fake();
            let dispatcher = {
                let gate = gate.clone();
                std::thread::spawn(move || while gate.dispatch(&Op::KeyDown(0x41)) == Dispatch::Sent(Ok(())) {})
            };
            while gate.sent_count() == 0 {
                std::thread::yield_now();
            }
            gate.stop();
            let begun_at_stop = gate.sent_count();
            dispatcher.join().unwrap();
            assert_eq!(gate.sent_count(), begun_at_stop);
            let presses = fake.events().iter().filter(|e| matches!(e, Event::Key { down: true, .. })).count();
            assert_eq!(presses as u64, begun_at_stop);
            gate.release_all_held();
            assert_eq!(gate.release_all_held(), 0);
        }
    }

    struct BlockingSender {
        entered: Mutex<mpsc::Sender<()>>,
        release: Mutex<mpsc::Receiver<()>>,
        log: FakeSender,
    }

    impl Sender for BlockingSender {
        fn send(&self, events: &[Event]) -> usize {
            if self.log.batches() == 0 {
                self.entered.lock().unwrap().send(()).unwrap();
                self.release.lock().unwrap().recv().unwrap();
            }
            self.log.send(events)
        }
    }

    fn blocking_gate() -> (Arc<Gate>, Arc<BlockingSender>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let sender = Arc::new(BlockingSender {
            entered: Mutex::new(entered_tx),
            release: Mutex::new(release_rx),
            log: FakeSender::default(),
        });
        (Arc::new(Gate::new(sender.clone())), sender, entered_rx, release_tx)
    }

    #[test]
    fn stop_during_in_flight_dispatch_flags_late_effect() {
        let (gate, _sender, entered_rx, release_tx) = blocking_gate();
        let worker = {
            let gate = gate.clone();
            std::thread::spawn(move || gate.dispatch(&Op::MouseDown(MouseButton::Left)))
        };
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(gate.stop());
        assert!(gate.late_effect_possible());
        assert!(gate.stop());
        release_tx.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), Dispatch::Sent(Ok(())));
        assert_eq!(gate.dispatch(&Op::KeyDown(0x41)), Dispatch::NotSent);
    }

    #[test]
    fn stop_without_in_flight_dispatch_is_not_late() {
        let (gate, _fake) = gate_with_fake();
        gate.dispatch(&Op::KeyDown(0x41));
        assert!(!gate.stop());
        assert!(!gate.late_effect_possible());
    }

    #[test]
    fn key_pressed_by_a_send_overlapping_stop_is_released() {
        let (gate, sender, entered_rx, release_tx) = blocking_gate();
        let worker = {
            let gate = gate.clone();
            std::thread::spawn(move || gate.dispatch(&Op::KeyDown(0x11)))
        };
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        gate.stop();
        assert_eq!(gate.release_all_held(), 0);
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(
            sender.log.events(),
            vec![Event::Key { vk: 0x11, down: true }, Event::Key { vk: 0x11, down: false }]
        );
        assert_eq!(gate.release_all_held(), 0);
    }

    struct PartialSender(usize);

    impl Sender for PartialSender {
        fn send(&self, events: &[Event]) -> usize {
            self.0.min(events.len())
        }
    }

    #[test]
    fn blocked_input_is_reported_and_only_injected_events_are_tracked() {
        let gate = Gate::new(Arc::new(PartialSender(1)));
        assert_eq!(gate.dispatch(&Op::Hotkey(vec![0x11, 0x43])), Dispatch::Sent(Err(InputBlocked { sent: 1 })));
        assert_eq!(gate.release_all_held(), 1);
        let none = Gate::new(Arc::new(PartialSender(0)));
        assert_eq!(none.dispatch(&Op::KeyDown(0x41)), Dispatch::Sent(Err(InputBlocked { sent: 0 })));
        assert_eq!(none.release_all_held(), 0);
    }

    #[test]
    fn normalize_clamps_points_outside_the_desk() {
        let desk = VirtualDesk { left: 0, top: 0, width: 1920, height: 1080 };
        assert_eq!(desk.normalize(i32::MIN, i32::MAX), (0, 65535));
        assert_eq!(desk.normalize(-5, 5000), (0, 65535));
    }
}
