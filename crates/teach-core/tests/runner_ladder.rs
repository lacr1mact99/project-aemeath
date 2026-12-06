//! T042: bậc thang nấc 0/1/3/5, chốt an toàn, ngân sách, dừng khẩn cấp với `FakeDesktop`.
mod support;

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use support::{FakeDesktop, FakeElement};
use teach_core::engine::{Choice, PromptKind, PromptOutcome};
use teach_core::platform::input::{Event, MouseButton, Op};
use teach_core::platform::uia::ElementInfo;
use teach_core::platform::window::WindowInfo;
use teach_core::platform::{Desktop, Rect};
use teach_core::runner::{self, CancelReason, Clock, FailReason, Finished, Host, Interrupt, Outcome, Plan, Progress};
use teach_core::skill::Skill;
use teach_core::store::{Budget, Store};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Tmp {
        let p = std::env::temp_dir().join(format!(
            "teach-runner-test-{}-{}",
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

struct FakeClock(Mutex<Instant>);
impl FakeClock {
    fn advance(&self, d: Duration) {
        *self.0.lock().unwrap() += d;
    }
}
impl Clock for FakeClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
    fn sleep(&self, d: Duration) {
        self.advance(d);
    }
}

type Answer = Box<dyn Fn(PromptKind, &Value) -> PromptOutcome>;

struct FakeHost {
    answer: Answer,
    prompts: Mutex<Vec<(PromptKind, Value)>>,
    interrupts: Arc<Mutex<Vec<Interrupt>>>,
    secure_polls: Arc<AtomicU32>,
    secrets: HashMap<String, String>,
    logs: Mutex<Vec<Value>>,
}

impl FakeHost {
    fn new(answer: impl Fn(PromptKind, &Value) -> PromptOutcome + 'static) -> FakeHost {
        FakeHost {
            answer: Box::new(answer),
            prompts: Mutex::default(),
            interrupts: Arc::default(),
            secure_polls: Arc::default(),
            secrets: HashMap::new(),
            logs: Mutex::default(),
        }
    }
    fn prompts(&self) -> Vec<(PromptKind, Value)> {
        self.prompts.lock().unwrap().clone()
    }
    fn reasons(&self) -> Vec<String> {
        self.prompts().iter().map(|(k, c)| format!("{}:{}", k.code(), c["reason"].as_str().unwrap_or(""))).collect()
    }
}

impl Host for FakeHost {
    fn ask(&self, kind: PromptKind, context: Value) -> PromptOutcome {
        self.prompts.lock().unwrap().push((kind, context.clone()));
        (self.answer)(kind, &context)
    }
    fn secret(&self, key: &str) -> Result<Option<String>, String> {
        Ok(self.secrets.get(key).cloned())
    }
    fn take_interrupt(&self) -> Option<Interrupt> {
        self.interrupts.lock().unwrap().pop()
    }
    fn secure_desktop(&self) -> bool {
        self.secure_polls.load(Ordering::Relaxed) > 0 && self.secure_polls.fetch_sub(1, Ordering::Relaxed) > 0
    }
    fn stop_reason(&self) -> CancelReason {
        CancelReason::EmergencyStop
    }
    fn log(&self, line: &Value) {
        self.logs.lock().unwrap().push(line.clone());
    }
    fn progress(&self, _p: &Progress) {}
}

fn always(c: Choice) -> impl Fn(PromptKind, &Value) -> PromptOutcome {
    move |_, _| PromptOutcome::Answered(c)
}

const NOTEPAD: isize = 1;
const SAVE: Rect = Rect { left: 10, top: 10, right: 60, bottom: 40 };
const EDIT: Rect = Rect { left: 100, top: 100, right: 400, bottom: 130 };

fn window(hwnd: isize, pid: u32, process: &str, title: &str) -> WindowInfo {
    WindowInfo {
        hwnd,
        pid,
        process: process.into(),
        process_path: format!(r"C:\x\{process}"),
        title: title.into(),
        rect: Rect { left: 0, top: 0, right: 800, bottom: 600 },
    }
}

fn element(window: isize, role: &str, name: &str, aid: &str, rect: Rect) -> FakeElement {
    FakeElement {
        window,
        info: ElementInfo {
            name: name.into(),
            role: role.into(),
            automation_id: aid.into(),
            rect: Some(rect),
            path: vec!["Window".into(), role.into()],
            enabled: true,
            ..Default::default()
        },
        value: Some(String::new()),
        password: Some(false),
    }
}

/// Notepad với nút Save (aid `save`) và ô Edit (aid `edit`, đang focus). Bấm Save → tiêu đề thành "Saved".
fn notepad() -> FakeDesktop {
    let d = FakeDesktop::default();
    d.add_window(window(NOTEPAD, 10, "notepad.exe", "Untitled - Notepad"));
    d.add_element(element(NOTEPAD, "Button", "Save", "save", SAVE));
    let edit = d.add_element(element(NOTEPAD, "Edit", "Text", "edit", EDIT));
    d.set_focused(Some(edit));
    d.set_foreground(Some(NOTEPAD));
    d.on_input(|d, op| {
        if let Op::Click { x, y, .. } = op
            && SAVE.contains(*x, *y)
        {
            d.set_title(NOTEPAD, "Saved - Notepad");
        }
    });
    d
}

const CLICK_SAVE: &str = r#"
  - id: 1
    intent: Save
    action: click
    window: {process: notepad.exe}
    target: [{automation_id: save}]
    expect: [{window_title_contains: Saved}]
"#;

fn skill(steps: &str) -> Skill {
    Skill::from_yaml(&format!("version: 1\nname: demo\nsteps:{steps}")).unwrap()
}

struct Env {
    tmp: Tmp,
    store: Store,
    clock: FakeClock,
    budget: Budget,
    inputs: HashMap<String, String>,
}

fn env() -> Env {
    let tmp = Tmp::new();
    let store = Store::open(&tmp.0);
    Env { tmp, store, clock: FakeClock(Mutex::new(Instant::now())), budget: Budget::default(), inputs: HashMap::new() }
}

fn run(e: &Env, d: &FakeDesktop, host: &FakeHost, s: &Skill) -> Finished {
    let plan =
        Plan { run_id: "r1", skill_name: "demo", skill: s, trigger: "manual", inputs: &e.inputs, budget: &e.budget };
    runner::run(d, &e.store, host, &e.clock, &plan)
}

fn clicks(d: &FakeDesktop) -> usize {
    d.events().iter().filter(|ev| matches!(ev, Event::MouseButton { button: MouseButton::Left, down: true })).count()
}

fn log_lines(e: &Env) -> Vec<Value> {
    fs::read_to_string(e.store.run_dir("demo", "r1").join("run.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn step_lines(e: &Env) -> Vec<Value> {
    log_lines(e).into_iter().filter(|l| l["type"] == "step").collect()
}

#[test]
fn unchanged_ui_runs_without_model_and_verifies() {
    let (e, d) = (env(), notepad());
    let host = FakeHost::new(always(Choice::Cancel));
    let f = run(&e, &d, &host, &skill(CLICK_SAVE));
    assert_eq!(f.outcome, Outcome::Succeeded);
    assert_eq!((f.counts.verified, f.model_calls), (1, 0));
    assert_eq!(clicks(&d), 1);
    assert!(host.prompts().is_empty());
    let lines = log_lines(&e);
    assert_eq!(lines[0]["type"], "header");
    assert_eq!(lines[0]["skill_fingerprint"], skill(CLICK_SAVE).exec_fingerprint());
    let step = &step_lines(&e)[0];
    assert_eq!(
        (step["rung"].as_u64(), step["selector"].as_str(), step["dispatch"].as_str()),
        (Some(3), Some("orig:0"), Some("sent"))
    );
    assert_eq!(step["pre_expect"]["before_rung1"], serde_json::json!([false]));
    assert_eq!(step["shot"], "s01.png");
    assert_eq!(lines.last().unwrap()["steps"]["verified"], 1);
}

#[test]
fn double_click_sends_two_clicks() {
    let (e, d) = (env(), notepad());
    let s = skill(&CLICK_SAVE.replace("action: click", "action: click\n    double: true"));
    assert_eq!(run(&e, &d, &FakeHost::new(always(Choice::Cancel)), &s).outcome, Outcome::Succeeded);
    assert_eq!(clicks(&d), 2);
}

#[test]
fn skip_if_skips_without_input() {
    let (e, d) = (env(), notepad());
    let s = skill(&format!("{CLICK_SAVE}    skip_if: {{window_title_contains: Untitled}}\n"));
    let f = run(&e, &d, &FakeHost::new(always(Choice::Cancel)), &s);
    assert_eq!((f.outcome, f.counts.skipped), (Outcome::Succeeded, 1));
    assert_eq!(d.events(), vec![]);
    assert_eq!(step_lines(&e)[0]["reason"], "skip_if");
}

#[test]
fn approval_reject_fails_without_input_and_approve_sends_once() {
    let s = skill(&format!("{CLICK_SAVE}    approval: true\n"));
    let (e, d) = (env(), notepad());
    let host = FakeHost::new(always(Choice::Reject));
    assert_eq!(run(&e, &d, &host, &s).outcome, Outcome::Failed(FailReason::Rejected));
    assert_eq!(clicks(&d), 0);
    assert_eq!(host.prompts()[0].1["element"]["name"], "Save");

    let (e, d) = (env(), notepad());
    let host = FakeHost::new(always(Choice::Approve));
    assert_eq!(run(&e, &d, &host, &s).outcome, Outcome::Succeeded);
    assert_eq!((clicks(&d), host.prompts().len()), (1, 1));
}

#[test]
fn touches_while_answering_a_prompt_are_not_new_pauses() {
    let s = skill(&format!("{CLICK_SAVE}    approval: true\n"));
    let (e, d) = (env(), notepad());
    let pending: Arc<Mutex<Vec<Interrupt>>> = Arc::default();
    let p2 = Arc::clone(&pending);
    let mut host = FakeHost::new(move |_, _| {
        p2.lock().unwrap().push(Interrupt::UserTouch);
        PromptOutcome::Answered(Choice::Approve)
    });
    host.interrupts = pending;
    assert_eq!(run(&e, &d, &host, &s).outcome, Outcome::Succeeded);
    assert_eq!(host.reasons(), vec!["approval:"]);
    assert_eq!(clicks(&d), 1);
}

fn lock_on_first_answer(polls: &Arc<AtomicU32>) -> impl Fn(PromptKind, &Value) -> PromptOutcome + 'static {
    let p2 = Arc::clone(polls);
    let asked = AtomicU32::new(0);
    move |_, _| {
        if asked.fetch_add(1, Ordering::Relaxed) == 0 {
            p2.store(2, Ordering::Relaxed);
        }
        PromptOutcome::Answered(Choice::Approve)
    }
}

#[test]
fn lock_between_approval_and_send_asks_again() {
    let s = skill(&format!("{CLICK_SAVE}    approval: true\n"));
    let (e, d) = (env(), notepad());
    let polls: Arc<AtomicU32> = Arc::default();
    let mut host = FakeHost::new(lock_on_first_answer(&polls));
    host.secure_polls = polls;
    assert_eq!(run(&e, &d, &host, &s).outcome, Outcome::Succeeded);
    assert_eq!(host.reasons(), vec!["approval:", "approval:"]);
    assert_eq!(clicks(&d), 1);
}

#[test]
fn launch_approval_is_asked_again_after_a_lock() {
    let (e, d) = (env(), notepad());
    d.add_window(window(5, 50, "winword.exe", "Document1 - Word"));
    let polls: Arc<AtomicU32> = Arc::default();
    let mut host = FakeHost::new(lock_on_first_answer(&polls));
    host.secure_polls = polls;
    let s = skill(&LAUNCH_WORD.replace("    launch:", "    approval: true\n    launch:"));
    assert_eq!(run(&e, &d, &host, &s).outcome, Outcome::Succeeded);
    assert_eq!(host.reasons(), vec!["approval:", "approval:"]);
    assert_eq!(d.launches().len(), 1);
}

#[test]
fn launch_with_several_matching_windows_asks_user() {
    let (e, d) = (env(), notepad());
    d.add_window(window(5, 50, "winword.exe", "Word"));
    d.add_window(window(6, 50, "winword.exe", "Word"));
    let host = FakeHost::new(always(Choice::Cancel));
    run(&e, &d, &host, &skill(LAUNCH_WORD));
    assert_eq!(host.reasons(), vec!["stuck:window_ambiguous"]);
}

#[test]
fn secret_with_position_only_target_is_never_typed() {
    let (e, d) = (env(), notepad());
    let mut host = FakeHost::new(always(Choice::Cancel));
    host.secrets.insert("pw".into(), "S3cret!xyz".into());
    run(&e, &d, &host, &skill(&TYPE_SECRET.replace("{automation_id: edit}", "{xy_in_window: [0.3, 0.2]}")));
    assert!(!d.events().iter().any(|ev| matches!(ev, Event::Unit { .. })));
    assert_eq!(host.reasons(), vec!["stuck:focus_mismatch_secret"]);
}

#[test]
fn failing_step_is_logged_as_failed() {
    let (e, d) = (env(), notepad());
    run(&e, &d, &FakeHost::new(always(Choice::Reject)), &skill(&format!("{CLICK_SAVE}    approval: true\n")));
    let step = &step_lines(&e)[0];
    assert_eq!((step["result"].as_str(), step["reason"].as_str()), (Some("failed"), Some("rejected")));
}

#[test]
fn click_not_meeting_expect_is_sent_once_then_stuck() {
    let (e, d) = (env(), notepad());
    d.on_input(|_, _| {});
    let host = FakeHost::new(always(Choice::Cancel));
    assert_eq!(run(&e, &d, &host, &skill(CLICK_SAVE)).outcome, Outcome::Cancelled(CancelReason::User));
    assert_eq!(clicks(&d), 1);
    assert_eq!(host.reasons(), vec!["stuck:retry_unsafe"]);
}

#[test]
fn repeat_safe_click_retries_within_repair_budget() {
    let (e, d) = (env(), notepad());
    d.on_input(|_, _| {});
    let host = FakeHost::new(always(Choice::Cancel));
    let s = skill(&format!("{CLICK_SAVE}    repeat_safe: true\n"));
    run(&e, &d, &host, &s);
    assert_eq!(clicks(&d), 3);
    assert_eq!(host.reasons(), vec!["stuck:repair_budget"]);
}

#[test]
fn continue_after_stuck_rechecks_expect() {
    let (e, d) = (env(), notepad());
    d.on_input(|_, _| {});
    let d = Arc::new(d);
    let d2 = Arc::clone(&d);
    let calls = AtomicU32::new(0);
    let host = FakeHost::new(move |_, _| {
        if calls.fetch_add(1, Ordering::Relaxed) == 1 {
            d2.set_title(NOTEPAD, "Saved - Notepad");
        }
        PromptOutcome::Answered(Choice::Continue)
    });
    let f = run(&e, &d, &host, &skill(CLICK_SAVE));
    assert_eq!((f.outcome, f.counts.confirmed_by_user), (Outcome::Succeeded, 1));
    assert_eq!(host.prompts().len(), 2);
    assert_eq!(step_lines(&e)[0]["result"], "confirmed_by_user");
}

#[test]
fn already_true_expect_is_executed_unverified() {
    let (e, d) = (env(), notepad());
    d.set_title(NOTEPAD, "Saved - Notepad");
    let f = run(&e, &d, &FakeHost::new(always(Choice::Cancel)), &skill(CLICK_SAVE));
    assert_eq!((f.outcome, f.counts.executed_unverified), (Outcome::Succeeded, 1));
}

#[test]
fn unverifiable_step_with_missing_target_asks_user() {
    let (e, d) = (env(), notepad());
    let s = skill(
        &CLICK_SAVE
            .replace("automation_id: save", "automation_id: gone")
            .replace("    expect: [{window_title_contains: Saved}]\n", ""),
    );
    let host = FakeHost::new(always(Choice::Continue));
    let f = run(&e, &d, &host, &s);
    assert_eq!((f.outcome, f.counts.confirmed_by_user), (Outcome::Succeeded, 1));
    assert_eq!(host.reasons(), vec!["stuck:unverifiable_step"]);
    assert_eq!(clicks(&d), 0);
}

#[test]
fn same_process_dialog_over_target_blocks_click() {
    let (e, d) = (env(), notepad());
    d.add_window(window(2, 10, "notepad.exe", "Confirm"));
    d.add_element(element(2, "Pane", "Confirm", "", Rect { left: 20, top: 15, right: 50, bottom: 35 }));
    let host = FakeHost::new(always(Choice::Cancel));
    let s = skill(&CLICK_SAVE.replace("{process: notepad.exe}", "{process: notepad.exe, title_contains: Untitled}"));
    run(&e, &d, &host, &s);
    assert_eq!(clicks(&d), 0);
    assert_eq!(host.reasons(), vec!["stuck:focus_mismatch"]);
    assert!(log_lines(&e).iter().any(|l| l["type"] == "pause"));
}

#[test]
fn focus_moved_elsewhere_is_not_sent_then_retried() {
    let (e, d) = (env(), notepad());
    d.add_window(window(3, 99, "calc.exe", "Calculator"));
    d.set_foreground(Some(3));
    let f = run(&e, &d, &FakeHost::new(always(Choice::Cancel)), &skill(CLICK_SAVE));
    assert_eq!(f.outcome, Outcome::Succeeded);
    assert_eq!(clicks(&d), 1);
}

const TYPE_SECRET: &str = r#"
  - id: 1
    intent: Password
    action: type
    window: {process: notepad.exe}
    target: [{automation_id: edit}]
    text: "{{secret:pw}}"
    expect: [{target_value_equals: done}]
"#;

#[test]
fn secret_with_wrong_focus_is_never_typed() {
    let (e, d) = (env(), notepad());
    d.set_focused(None);
    let mut host = FakeHost::new(always(Choice::Cancel));
    host.secrets.insert("pw".into(), "S3cret!xyz".into());
    run(&e, &d, &host, &skill(TYPE_SECRET));
    assert!(!d.events().iter().any(|ev| matches!(ev, Event::Unit { .. })));
    assert_eq!(host.reasons(), vec!["stuck:focus_mismatch_secret"]);
}

#[test]
fn secret_is_typed_but_never_logged_and_no_shots_after_it() {
    let (e, d) = (env(), notepad());
    let mut host = FakeHost::new(always(Choice::Cancel));
    host.secrets.insert("pw".into(), "S3cret!xyz".into());
    let s = skill(&format!("{TYPE_SECRET}{}", CLICK_SAVE.replace("id: 1", "id: 2")));
    d.on_input(|d, op| match op {
        Op::Text(t) if t == "S3cret!xyz" => d.set_value_of(1, "done"),
        Op::Click { .. } => d.set_title(NOTEPAD, "Saved - Notepad"),
        _ => {}
    });
    assert_eq!(run(&e, &d, &host, &s).outcome, Outcome::Succeeded);
    assert!(d.captures().is_empty());
    let text = fs::read_to_string(e.store.run_dir("demo", "r1").join("run.jsonl")).unwrap();
    assert!(!text.contains("S3cret"));
    assert!(step_lines(&e).iter().all(|l| l["shot_omitted"] == "secret"));
}

#[test]
fn missing_secret_asks_before_typing() {
    let (e, d) = (env(), notepad());
    let host = FakeHost::new(always(Choice::Cancel));
    assert_eq!(run(&e, &d, &host, &skill(TYPE_SECRET)).outcome, Outcome::Cancelled(CancelReason::User));
    assert_eq!(host.prompts()[0].0, PromptKind::MissingSecret);
    assert_eq!(host.prompts()[0].1["key"], "pw");
    assert!(d.events().is_empty());
}

#[test]
fn input_gap_pauses_before_any_input() {
    let (e, d) = (env(), notepad());
    let host = FakeHost::new(always(Choice::Cancel));
    host.interrupts.lock().unwrap().push(Interrupt::InputGap);
    assert_eq!(run(&e, &d, &host, &skill(CLICK_SAVE)).outcome, Outcome::Cancelled(CancelReason::User));
    assert_eq!(host.reasons(), vec!["user_input:input_gap"]);
    assert!(d.events().is_empty());
}

#[test]
fn guard_lost_fails_immediately() {
    let (e, d) = (env(), notepad());
    let host = FakeHost::new(always(Choice::Cancel));
    host.interrupts.lock().unwrap().push(Interrupt::GuardLost);
    assert_eq!(run(&e, &d, &host, &skill(CLICK_SAVE)).outcome, Outcome::Failed(FailReason::InputGuardLost));
    assert!(d.events().is_empty());
}

#[test]
fn locked_session_pauses_then_resumes() {
    let (e, d) = (env(), notepad());
    let host = FakeHost::new(always(Choice::Cancel));
    host.secure_polls.store(3, Ordering::Relaxed);
    assert_eq!(run(&e, &d, &host, &skill(CLICK_SAVE)).outcome, Outcome::Succeeded);
    assert!(log_lines(&e).iter().any(|l| l["type"] == "pause" && l["reason"] == "session_locked"));
}

const WAIT_40S: &str = r#"
  - id: 1
    intent: Wait
    action: wait
    wait_ms: 40000
"#;

#[test]
fn time_budget_counts_only_machine_time() {
    let (mut e, d) = (env(), notepad());
    e.budget.max_minutes = 1;
    let s = skill(&format!("{WAIT_40S}{}", WAIT_40S.replace("id: 1", "id: 2")));
    assert_eq!(
        run(&e, &d, &FakeHost::new(always(Choice::Cancel)), &s).outcome,
        Outcome::Failed(FailReason::TimeBudget)
    );

    let (mut e, d) = (env(), notepad());
    e.budget.max_minutes = 1;
    let clock = Arc::new(FakeClock(Mutex::new(Instant::now())));
    let c2 = Arc::clone(&clock);
    let host = FakeHost::new(move |_, _| {
        c2.advance(Duration::from_secs(7200));
        PromptOutcome::Answered(Choice::Approve)
    });
    let s = skill(&format!("{CLICK_SAVE}    approval: true\n"));
    let plan =
        Plan { run_id: "r1", skill_name: "demo", skill: &s, trigger: "manual", inputs: &e.inputs, budget: &e.budget };
    assert_eq!(runner::run(&d, &e.store, &host, &*clock, &plan).outcome, Outcome::Succeeded);
}

#[test]
fn disk_full_fails_before_step() {
    let (mut e, d) = (env(), notepad());
    e.store = Store::open(&e.tmp.0).with_min_free_bytes(u64::MAX);
    assert_eq!(
        run(&e, &d, &FakeHost::new(always(Choice::Cancel)), &skill(CLICK_SAVE)).outcome,
        Outcome::Failed(FailReason::DiskFull)
    );
    assert!(d.events().is_empty());
}

#[test]
fn emergency_stop_blocks_further_input() {
    let (e, d) = (env(), notepad());
    d.on_input(|d, _| {
        d.set_title(NOTEPAD, "Saved - Notepad");
        d.gate().stop();
    });
    let s = skill(&format!("{CLICK_SAVE}{}", CLICK_SAVE.replace("id: 1", "id: 2").replace("Saved", "Other")));
    let f = run(&e, &d, &FakeHost::new(always(Choice::Cancel)), &s);
    assert_eq!(f.outcome, Outcome::Cancelled(CancelReason::EmergencyStop));
    assert_eq!(clicks(&d), 1);
    assert_eq!(log_lines(&e).last().unwrap()["reason"], "emergency_stop");
}

#[test]
fn unresponsive_target_asks_user_without_model() {
    let (e, d) = (env(), notepad());
    d.set_unresponsive(true);
    let host = FakeHost::new(always(Choice::Cancel));
    run(&e, &d, &host, &skill(CLICK_SAVE));
    assert_eq!(host.reasons(), vec!["stuck:target_unresponsive"]);
    assert_eq!(clicks(&d), 0);
}

#[test]
fn elevated_target_asks_user() {
    let (e, d) = (env(), notepad());
    d.set_elevated(NOTEPAD);
    let host = FakeHost::new(always(Choice::Cancel));
    run(&e, &d, &host, &skill(CLICK_SAVE));
    assert_eq!(host.reasons(), vec!["stuck:target_elevated"]);
    assert!(d.events().is_empty());
}

const LAUNCH_WORD: &str = r#"
  - id: 1
    intent: Open
    action: launch
    window: {process: winword.exe}
    launch: {path: 'C:\x\winword.exe'}
"#;

#[test]
fn launch_without_window_fails_after_wait() {
    let (e, d) = (env(), notepad());
    let s = skill(LAUNCH_WORD);
    let f = run(&e, &d, &FakeHost::new(always(Choice::Cancel)), &s);
    assert_eq!(f.outcome, Outcome::Failed(FailReason::LaunchFailed));
    assert_eq!(d.launches().len(), 1);
}

#[test]
fn expired_prompts_never_approve() {
    let s = skill(&format!("{CLICK_SAVE}    approval: true\n"));
    let (e, d) = (env(), notepad());
    assert_eq!(
        run(&e, &d, &FakeHost::new(|_, _| PromptOutcome::Expired), &s).outcome,
        Outcome::Failed(FailReason::ApprovalTimeout)
    );
    let (e, d) = (env(), notepad());
    d.on_input(|_, _| {});
    assert_eq!(
        run(&e, &d, &FakeHost::new(|_, _| PromptOutcome::Expired), &skill(CLICK_SAVE)).outcome,
        Outcome::Failed(FailReason::StuckTimeout)
    );
    assert_eq!(clicks(&d), 1);
}

#[test]
fn unfinished_runs_are_marked_interrupted() {
    let e = env();
    let log = e.store.run_dir("demo", "old").join("run.jsonl");
    e.store.append_jsonl(&log, &serde_json::json!({"type": "header"})).unwrap();
    assert_eq!(runner::mark_interrupted(&e.store), 1);
    assert_eq!(runner::mark_interrupted(&e.store), 0);
    assert!(fs::read_to_string(log).unwrap().contains("interrupted"));
}
