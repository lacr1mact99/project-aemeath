//! T086: lệnh chạy của engine với `FakeDesktop` — `start_run`, `stop_run`, dừng khẩn cấp, sự kiện, log.
mod support;

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use support::{FakeDesktop, FakeElement};
use teach_core::engine::*;
use teach_core::i18n::ErrorCode;
use teach_core::platform::Rect;
use teach_core::platform::hooks::{Signal, StopSource};
use teach_core::platform::input::Op;
use teach_core::platform::uia::ElementInfo;
use teach_core::platform::window::WindowInfo;
use teach_core::runner::{CancelReason, Outcome, SystemClock};
use teach_core::skill::Skill;
use teach_core::store::Store;

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Tmp {
        let p = std::env::temp_dir().join(format!(
            "teach-engine-run-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        _ = fs::remove_dir_all(&self.0);
    }
}

const SAVE: Rect = Rect { left: 10, top: 10, right: 60, bottom: 40 };

fn notepad() -> Arc<FakeDesktop> {
    let d = FakeDesktop::default();
    d.add_window(WindowInfo {
        hwnd: 1,
        pid: 10,
        process: "notepad.exe".into(),
        process_path: r"C:\x\notepad.exe".into(),
        title: "Untitled - Notepad".into(),
        rect: Rect { left: 0, top: 0, right: 800, bottom: 600 },
    });
    d.add_element(FakeElement {
        window: 1,
        info: ElementInfo {
            name: "Save".into(),
            role: "Button".into(),
            automation_id: "save".into(),
            rect: Some(SAVE),
            enabled: true,
            ..Default::default()
        },
        value: None,
        password: Some(false),
    });
    d.set_foreground(Some(1));
    d.on_input(|d, op| {
        if let Op::Click { .. } = op {
            d.set_title(1, "Saved - Notepad");
        }
    });
    Arc::new(d)
}

const SKILL: &str = r#"version: 1
name: demo
inputs: [{name: file, example: "a.txt"}]
steps:
  - id: 1
    intent: Save
    action: click
    window: {process: notepad.exe}
    target: [{automation_id: save}]
    expect: [{window_title_contains: Saved}]
"#;

struct Rig {
    _tmp: Tmp,
    engine: Engine,
    rx: mpsc::Receiver<Event>,
    signals: Arc<Mutex<Option<mpsc::Sender<Signal>>>>,
}

fn rig(desktop: Arc<FakeDesktop>, skill_yaml: &str) -> Rig {
    let tmp = Tmp::new();
    let store = Store::open(&tmp.0);
    store.create_skill("demo", &Skill::from_yaml(skill_yaml).unwrap()).unwrap();
    let signals: Arc<Mutex<Option<mpsc::Sender<Signal>>>> = Arc::default();
    let s2 = Arc::clone(&signals);
    let factory: RunEnvFactory = Arc::new(move |_| {
        let (tx, rx) = mpsc::channel();
        *s2.lock().unwrap() = Some(tx);
        Ok(RunEnv {
            desktop: Box::new((*desktop).clone()),
            gate: desktop.shared_gate(),
            signals: rx,
            clock: Box::new(SystemClock),
            keep: Box::new(()),
        })
    });
    let lock = format!("Local\\teach-engine-run-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
    let (engine, rx) = Engine::with_run_env(store, &lock, factory).unwrap();
    Rig { _tmp: tmp, engine, rx, signals }
}

fn inputs() -> HashMap<String, String> {
    HashMap::from([("file".to_string(), "x.txt".to_string())])
}

fn start(r: &Rig) -> Result<Reply, EngineError> {
    r.engine.call(Command::StartRun { name: "demo".into(), inputs: inputs(), trigger: Trigger::Trial })
}

fn until<T>(rx: &mpsc::Receiver<Event>, mut f: impl FnMut(&Event) -> Option<T>) -> T {
    let t0 = Instant::now();
    loop {
        let left = Duration::from_secs(5).saturating_sub(t0.elapsed());
        let e = rx.recv_timeout(left).expect("event");
        if let Some(v) = f(&e) {
            return v;
        }
    }
}

fn wait_idle(e: &Engine) {
    let t0 = Instant::now();
    while e.activity().is_some() {
        assert!(t0.elapsed() < Duration::from_secs(10), "worker did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn missing_input_is_invalid_with_example() {
    let r = rig(notepad(), SKILL);
    let err = r
        .engine
        .call(Command::StartRun { name: "demo".into(), inputs: HashMap::new(), trigger: Trigger::Manual })
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Invalid);
    assert_eq!(err.fields[0].field, "inputs.file");
    assert!(err.message.contains("file=a.txt"));
    assert_eq!(r.engine.activity(), None);
}

#[test]
fn disk_full_is_refused() {
    let tmp = Tmp::new();
    Store::open(&tmp.0).create_skill("demo", &Skill::from_yaml(SKILL).unwrap()).unwrap();
    let store = Store::open(&tmp.0).with_min_free_bytes(u64::MAX);
    let d = notepad();
    let factory: RunEnvFactory = Arc::new(move |_| unreachable!("{:?}", d.events()));
    let (engine, _rx) = Engine::with_run_env(store, "Local\\teach-engine-run-disk", factory).unwrap();
    let err =
        engine.call(Command::StartRun { name: "demo".into(), inputs: inputs(), trigger: Trigger::Manual }).unwrap_err();
    assert_eq!(err.code, ErrorCode::Io);
    assert!(err.message.contains("disk_full"));
}

#[test]
fn successful_run_emits_events_and_log() {
    let r = rig(notepad(), SKILL);
    let Reply::Text(run_id) = start(&r).unwrap() else { panic!() };
    let finished = until(&r.rx, |e| match e {
        Event::RunFinished(f) => Some(f.clone()),
        _ => None,
    });
    assert_eq!((finished.outcome, finished.trial, &finished.run_id), (Outcome::Succeeded, true, &run_id));
    wait_idle(&r.engine);
    let Reply::Runs(runs) = r.engine.call(Command::ListRuns { name: "demo".into() }).unwrap() else { panic!() };
    assert_eq!((runs[0].status.as_deref(), runs[0].trigger.as_str()), (Some("succeeded"), "trial"));
    let Reply::RunLog(lines) = r.engine.call(Command::GetRunLog { name: "demo".into(), run_id }).unwrap() else {
        panic!()
    };
    assert_eq!(lines[0]["type"], "header");
    assert_eq!(lines.last().unwrap()["status"], "succeeded");
    let bad = r.engine.call(Command::GetRunLog { name: "demo".into(), run_id: "..\\..\\x".into() }).unwrap_err();
    assert_eq!(bad.code, ErrorCode::NotFound);
}

fn stuck_skill() -> String {
    SKILL.replace("Saved", "Never")
}

#[test]
fn stop_run_closes_prompt_and_cancels() {
    let r = rig(notepad(), &stuck_skill());
    start(&r).unwrap();
    let prompt = until(&r.rx, |e| match e {
        Event::Prompt(p) => Some(p.clone()),
        _ => None,
    });
    assert_eq!(prompt.kind, PromptKind::Stuck);
    assert_eq!(start(&r).unwrap_err().code, ErrorCode::Busy);
    r.engine.call(Command::StopRun).unwrap();
    let mut closed = None;
    let finished = until(&r.rx, |e| match e {
        Event::PromptClosed { id, reason } if *id == prompt.id => {
            closed = Some(*reason);
            None
        }
        Event::RunFinished(f) => Some(f.clone()),
        _ => None,
    });
    assert_eq!(closed, Some(CloseReason::RunEnded));
    assert_eq!(finished.outcome, Outcome::Cancelled(CancelReason::User));
    let late = r.engine.call(Command::AnswerPrompt { id: prompt.id, choice: Choice::Continue }).unwrap_err();
    assert_eq!(late.code, ErrorCode::Invalid);
    wait_idle(&r.engine);
}

#[test]
fn emergency_stop_cancels_within_two_seconds_while_target_hangs() {
    let d = notepad();
    let r = rig(Arc::clone(&d), SKILL);
    d.set_delay(Duration::from_secs(4));
    start(&r).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let t0 = Instant::now();
    r.signals.lock().unwrap().as_ref().unwrap().send(Signal::EmergencyStop(StopSource::Hook)).unwrap();
    let finished = until(&r.rx, |e| match e {
        Event::RunFinished(f) => Some(f.clone()),
        _ => None,
    });
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    assert_eq!(finished.outcome, Outcome::Cancelled(CancelReason::EmergencyStop));
    assert_eq!(start(&r).unwrap_err().code, ErrorCode::Busy);
    wait_idle(&r.engine);
    assert!(d.events().is_empty());
}

#[test]
fn run_state_is_emitted_when_run_starts() {
    let r = rig(notepad(), SKILL);
    let t0 = Instant::now();
    start(&r).unwrap();
    let state = until(&r.rx, |e| match e {
        Event::RunState(s) => Some(s.clone()),
        _ => None,
    });
    assert!(t0.elapsed() < Duration::from_millis(500));
    assert_eq!((state.status, state.skill.as_str()), (RunStatus::Running, "demo"));
    wait_idle(&r.engine);
}
