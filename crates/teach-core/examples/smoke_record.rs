//! T035 smoke: ghi qua `Engine` với hook thật. Thư mục dữ liệu tạm, phím tắt ghi Ctrl+Alt+F21/F22; gửi F24 rồi dừng
//! bằng phím tắt, kiểm skill được biên dịch và prompt `trace_cleanup` xoá được trace. Không chạm bàn phím/chuột khi chạy.
//! `cargo run --example smoke_record`
use std::time::{Duration, Instant};

use teach_core::engine::{Choice, Command, Engine, Event, PromptKind, RecordingState, Reply};
use teach_core::store::Store;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
};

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

fn main() {
    let dir = std::env::temp_dir().join(format!("teach-smoke-record-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&dir);
    let (engine, events) = Engine::with_worker_lock(Store::open(&dir), "Local\\teach-smoke-record").expect("engine");
    let mut s = engine.settings();
    s.hotkeys.record_pause = "Ctrl+Alt+F21".into();
    s.hotkeys.record_stop = "Ctrl+Alt+F22".into();
    engine.call(Command::SaveSettings(Box::new(s))).expect("settings");

    engine.call(Command::StartRecording { goal: "smoke".into() }).expect("start");
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(400));
        send(&[(0x87, true), (0x87, false)]);
    }
    std::thread::sleep(Duration::from_millis(2500));
    send(&[(0x11, true), (0x12, true), (0x85, true), (0x85, false), (0x12, false), (0x11, false)]);

    let mut ok = true;
    let mut stopped = false;
    let end = Instant::now() + Duration::from_secs(15);
    while !stopped && Instant::now() < end {
        if let Ok(Event::RecordingState { state: RecordingState::Stopped(r), .. }) =
            events.recv_timeout(Duration::from_millis(200))
        {
            println!("stopped: {r:?}");
            stopped = true;
        }
    }
    ok &= stopped;
    let reply = engine.call(Command::StopRecording);
    println!("stop_recording: {reply:?}");
    let Ok(Reply::Text(name)) = reply else {
        println!("FAIL no skill");
        std::process::exit(1);
    };
    let Ok(Reply::Skill { skill, .. }) = engine.call(Command::GetSkill { name: name.clone() }) else { panic!() };
    let keys: Vec<_> = skill.steps.iter().filter_map(|s| s.keys.clone()).collect();
    println!("steps={} keys={keys:?} source_trace={:?}", skill.steps.len(), skill.source_trace);
    ok &= keys.iter().filter(|k| *k == "F24").count() == 3;
    let trace = skill.source_trace.clone().expect("source_trace");
    let prompt = loop {
        match events.recv_timeout(Duration::from_secs(5)) {
            Ok(Event::Prompt(p)) if p.kind == PromptKind::TraceCleanup => break Some(p),
            Ok(_) => continue,
            Err(_) => break None,
        }
    };
    match prompt {
        Some(p) => {
            engine.call(Command::AnswerPrompt { id: p.id, choice: Choice::Delete }).expect("answer");
            std::thread::sleep(Duration::from_millis(500));
            let gone = !dir.join("traces").join(&trace).exists();
            let Ok(Reply::Skill { skill, .. }) = engine.call(Command::GetSkill { name }) else { panic!() };
            println!("trace deleted={gone} source_trace={:?}", skill.source_trace);
            ok &= gone && skill.source_trace.is_none();
        }
        None => {
            println!("FAIL no trace_cleanup prompt");
            ok = false;
        }
    }
    _ = std::fs::remove_dir_all(&dir);
    println!("{}", if ok { "PASS" } else { "FAIL" });
    std::process::exit(if ok { 0 } else { 1 });
}
