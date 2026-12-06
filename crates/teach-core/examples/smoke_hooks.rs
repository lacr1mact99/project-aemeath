//! T021 smoke: `platform::hooks` với input thật. Gửi F24 (không ứng dụng nào dùng) và tổ hợp Ctrl+Alt+F24 / Ctrl+Alt+F23
//! bằng SendInput rồi kiểm tín hiệu. Không chạm bàn phím/chuột khi chạy. `cargo run --example smoke_hooks`
use std::sync::Arc;
use std::time::{Duration, Instant};

use teach_core::platform::hooks::{Hooks, HotkeyAction, RawEvent, Signal, StopSource, bindings_from};
use teach_core::platform::input::Gate;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
};

const F24: u16 = 0x87;
const F23: u16 = 0x86;
const CTRL: u16 = 0x11;
const ALT: u16 = 0x12;

fn send(keys: &[(u16, bool)]) {
    let inputs: Vec<INPUT> = keys
        .iter()
        .map(|&(vk, down)| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    dwFlags: if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP },
                    ..Default::default()
                },
            },
        })
        .collect();
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
}

fn combo(vk: u16) {
    send(&[(CTRL, true), (ALT, true), (vk, true), (vk, false), (ALT, false), (CTRL, false)]);
}

fn drain(rx: &std::sync::mpsc::Receiver<Signal>, ms: u64) -> Vec<Signal> {
    let end = Instant::now() + Duration::from_millis(ms);
    let mut out = Vec::new();
    while let Ok(s) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
        out.push(s);
    }
    out
}

fn key_events(sigs: &[Signal], vk: u16) -> usize {
    sigs.iter().filter(|s| matches!(s, Signal::Input { event: RawEvent::Key { vk: v, .. }, .. } if *v == vk)).count()
}

fn main() {
    let gate = Arc::new(Gate::system());
    let (hooks, rx) =
        Hooks::start(Arc::clone(&gate), bindings_from("Ctrl+Alt+F23", "Ctrl+Alt+F24", "Ctrl+Alt+F22")).expect("hooks");
    let registered = hooks.emergency_hotkey_registered();
    let mut ok = true;
    let mut check = |name: &str, pass: bool, detail: String| {
        println!("{} {name}: {detail}", if pass { "PASS" } else { "FAIL" });
        ok &= pass;
    };

    send(&[(F24, true), (F24, false)]);
    let s = drain(&rx, 500);
    check("plain key reaches channel", key_events(&s, F24) == 2, format!("F24 events={}", key_events(&s, F24)));

    combo(F24);
    let s = drain(&rx, 500);
    let fired = s.iter().filter(|x| **x == Signal::Hotkey(HotkeyAction::RecordPause)).count();
    check(
        "record_pause combo fires once and is swallowed",
        fired == 1 && key_events(&s, F24) == 0,
        format!("fired={fired} F24 passed={}", key_events(&s, F24)),
    );

    combo(F23);
    let s = drain(&rx, 1000);
    let hook = s.contains(&Signal::EmergencyStop(StopSource::Hook));
    let rhk = s.contains(&Signal::EmergencyStop(StopSource::RegisterHotKey));
    check(
        "emergency stop: both paths, gate stopped",
        hook && (rhk || !registered) && gate.is_stopped(),
        format!("hook={hook} register_hotkey={rhk} registered={registered} gate_stopped={}", gate.is_stopped()),
    );

    hooks.set_watching(true);
    let s = drain(&rx, 2500);
    check(
        "watching: no gap or guard loss while idle",
        !s.iter().any(|x| matches!(x, Signal::InputGap | Signal::InputGuardLost)),
        format!("{s:?}"),
    );

    drop(hooks);
    let again = Hooks::start(gate, Vec::new());
    check("restart after drop", again.is_ok(), format!("{:?}", again.as_ref().err()));
    std::process::exit(if ok { 0 } else { 1 });
}
