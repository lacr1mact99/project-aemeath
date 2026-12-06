//! T029: lựa chọn ngoài `choices` → `invalid`, `busy` (trong tiến trình và xuyên tiến trình — FR-025),
//! không lệnh nào trả giá trị bí mật, prompt hết hạn/không người trả lời (FR-050), cài đặt (FR-037).
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command as Proc, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use teach_core::engine::*;
use teach_core::i18n::ErrorCode;
use teach_core::skill::Skill;
use teach_core::store::{Settings, Store};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Tmp {
        let p = std::env::temp_dir().join(format!(
            "teach-engine-test-{}-{}",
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

fn lock_name() -> String {
    format!("Local\\teach-engine-test-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed))
}

fn engine(t: &Tmp) -> (Engine, mpsc::Receiver<Event>) {
    Engine::with_worker_lock(Store::open(&t.0), &lock_name()).unwrap()
}

fn next_prompt(rx: &mpsc::Receiver<Event>) -> UserPrompt {
    match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
        Event::Prompt(p) => p,
        e => panic!("expected prompt, got {e:?}"),
    }
}

fn wait_idle(e: &Engine) {
    let t0 = Instant::now();
    while e.activity().is_some() {
        assert!(t0.elapsed() < Duration::from_secs(5), "worker did not exit");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn choice_outside_choices_is_invalid_and_prompt_stays_open() {
    let t = Tmp::new();
    let (e, rx) = engine(&t);
    let asker = {
        let e = e.clone();
        thread::spawn(move || {
            e.ask(PromptKind::Stuck, serde_json::json!({"reason": "repair_budget"}), Some("r1"), None)
        })
    };
    let p = next_prompt(&rx);
    assert_eq!(p.choices, ["continue", "cancel"]);
    let err = e.call(Command::AnswerPrompt { id: p.id, choice: Choice::Approve }).unwrap_err();
    assert_eq!(err.code, ErrorCode::Invalid);
    assert!(rx.try_recv().is_err(), "invalid answer must not close the prompt");
    e.call(Command::AnswerPrompt { id: p.id, choice: Choice::Continue }).unwrap();
    assert_eq!(asker.join().unwrap(), PromptOutcome::Answered(Choice::Continue));
    assert_eq!(rx.recv().unwrap(), Event::PromptClosed { id: p.id, reason: CloseReason::Answered });
    let again = e.call(Command::AnswerPrompt { id: p.id, choice: Choice::Continue }).unwrap_err();
    assert_eq!(again.code, ErrorCode::Invalid, "answering a closed prompt");
}

#[test]
fn postpone_needs_minutes() {
    assert!(!PromptKind::ScheduleAsk.allows(Choice::Postpone(0)));
    assert!(PromptKind::ScheduleAsk.allows(Choice::Postpone(15)));
    assert!(!PromptKind::Approval.allows(Choice::Postpone(15)));
    assert_eq!(Choice::parse("postpone(15)"), Some(Choice::Postpone(15)));
    assert_eq!(Choice::parse("postpone 0"), None);
    assert_eq!(Choice::parse("approve"), Some(Choice::Approve));
    assert_eq!(Choice::parse("yes"), None);
}

#[test]
fn second_job_is_busy_while_worker_holds_lock() {
    let t = Tmp::new();
    let (e, _rx) = engine(&t);
    let (release_tx, release_rx) = mpsc::channel::<()>();
    e.start_job(Activity::Recording, move |_| _ = release_rx.recv()).unwrap();
    assert_eq!(e.activity(), Some(Activity::Recording));
    let running = Activity::Running { run_id: "r1".into() };
    assert_eq!(e.start_job(running.clone(), |_| {}).unwrap_err().code, ErrorCode::Busy, "start_run while recording");
    assert_eq!(e.start_job(Activity::Recording, |_| {}).unwrap_err().code, ErrorCode::Busy);
    release_tx.send(()).unwrap();
    wait_idle(&e);

    let (release_tx, release_rx) = mpsc::channel::<()>();
    e.start_job(running, move |_| _ = release_rx.recv()).unwrap();
    assert_eq!(
        e.start_job(Activity::Recording, |_| {}).unwrap_err().code,
        ErrorCode::Busy,
        "start_recording while running"
    );
    release_tx.send(()).unwrap();
    wait_idle(&e);
}

#[test]
fn worker_panic_releases_lock() {
    let t = Tmp::new();
    let (e, _rx) = engine(&t);
    e.start_job(Activity::Recording, |_| panic!("job failed")).unwrap();
    wait_idle(&e);
    e.start_job(Activity::Recording, |_| {}).unwrap();
}

#[test]
fn lock_held_by_another_process_is_busy() {
    if let Ok(name) = std::env::var("TEACH_ENGINE_CHILD_LOCK") {
        let t = Tmp::new();
        let (e, _rx) = Engine::with_worker_lock(Store::open(&t.0), &name).unwrap();
        e.start_job(Activity::Recording, |_| thread::sleep(Duration::from_secs(60))).unwrap();
        println!("worker-lock-held");
        std::io::stdout().flush().unwrap();
        let mut line = String::new();
        _ = std::io::stdin().read_line(&mut line);
        std::process::exit(0);
    }
    let name = lock_name();
    let mut child = Proc::new(std::env::current_exe().unwrap())
        .args(["--exact", "lock_held_by_another_process_is_busy", "--nocapture", "--test-threads=1"])
        .env("TEACH_ENGINE_CHILD_LOCK", &name)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let out = BufReader::new(child.stdout.take().unwrap());
    assert!(out.lines().map_while(Result::ok).any(|l| l.contains("worker-lock-held")), "child never took the lock");

    let t = Tmp::new();
    let (e, _rx) = Engine::with_worker_lock(Store::open(&t.0), &name).unwrap();
    let r = e.start_job(Activity::Running { run_id: "r1".into() }, |_| {});
    assert_eq!(r.unwrap_err().code, ErrorCode::Busy);

    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    e.start_job(Activity::Running { run_id: "r1".into() }, |_| {}).unwrap();
}

#[test]
fn no_command_returns_a_secret_value() {
    let t = Tmp::new();
    let (e, _rx) = engine(&t);
    let key = format!("engine_test_{}", std::process::id());
    let value = format!("S3cr3t-{}-xyz", std::process::id());
    let set = Command::SetSecret { key: key.clone(), value: Secret(value.clone()) };
    assert!(!format!("{set:?}").contains(&value));
    assert_eq!(e.call(set).unwrap(), Reply::Done);

    let reads =
        [Command::SecretExists { key: key.clone() }, Command::ApiKeySet, Command::GetSettings, Command::ListSkills];
    for cmd in reads {
        let name = format!("{cmd:?}");
        let reply = format!("{:?}", e.call(cmd));
        assert!(!reply.contains(&value), "{name} leaked the secret");
    }
    assert_eq!(e.call(Command::SecretExists { key: key.clone() }).unwrap(), Reply::Bool(true));
    e.call(Command::DeleteSecret { key: key.clone() }).unwrap();
    assert_eq!(e.call(Command::SecretExists { key }).unwrap(), Reply::Bool(false));
    assert!(!format!("{:?}", Command::SetApiKey(Secret(value.clone()))).contains(&value));
}

#[test]
fn bad_secret_key_is_invalid() {
    let t = Tmp::new();
    let (e, _rx) = engine(&t);
    let err = e.call(Command::SetSecret { key: "Bad Key".into(), value: Secret("x".into()) }).unwrap_err();
    assert_eq!(err.code, ErrorCode::Invalid);
    assert_eq!(err.fields[0].field, "key");
}

#[test]
fn expired_prompt_closes_and_never_counts_as_agreement() {
    let t = Tmp::new();
    let (e, rx) = engine(&t);
    let out = e.ask(PromptKind::Approval, serde_json::Value::Null, Some("r1"), Some(Duration::from_millis(50)));
    assert_eq!(out, PromptOutcome::Expired);
    let p = next_prompt(&rx);
    assert!(p.deadline.is_some());
    assert_eq!(rx.recv().unwrap(), Event::PromptClosed { id: p.id, reason: CloseReason::Expired });
    assert_eq!(fail_reason(PromptKind::Approval, out), Some(FailReason::ApprovalTimeout));
    assert_eq!(fail_reason(PromptKind::Stuck, out), Some(FailReason::StuckTimeout));
    assert_eq!(fail_reason(PromptKind::TraceCleanup, out), None);
    assert_eq!(
        e.call(Command::AnswerPrompt { id: p.id, choice: Choice::Approve }).unwrap_err().code,
        ErrorCode::Invalid
    );
}

#[test]
fn prompt_without_listener_has_no_responder() {
    let t = Tmp::new();
    let (e, rx) = engine(&t);
    drop(rx);
    let out = e.ask(PromptKind::Approval, serde_json::Value::Null, Some("r1"), None);
    assert_eq!(out, PromptOutcome::NoResponder);
    assert_eq!(fail_reason(PromptKind::Approval, out), Some(FailReason::NoResponder));
}

#[test]
fn responder_gives_up_and_run_end_closes_prompts() {
    let t = Tmp::new();
    let (e, rx) = engine(&t);
    let ask = |e: &Engine| {
        let e = e.clone();
        thread::spawn(move || e.ask(PromptKind::UserInput, serde_json::Value::Null, Some("r1"), None))
    };
    let h = ask(&e);
    let p = next_prompt(&rx);
    e.no_responder(p.id);
    assert_eq!(h.join().unwrap(), PromptOutcome::NoResponder);

    let h = ask(&e);
    let p = next_prompt(&rx);
    e.close_run_prompts("r1");
    assert_eq!(h.join().unwrap(), PromptOutcome::Closed(CloseReason::RunEnded));
    assert_eq!(rx.recv().unwrap(), Event::PromptClosed { id: p.id, reason: CloseReason::RunEnded });
}

#[test]
fn run_prompt_deadline_follows_trigger() {
    let s = teach_core::store::Settings::default();
    assert_eq!(run_prompt_timeout(&s, false), Duration::from_secs(60 * 60));
    assert_eq!(run_prompt_timeout(&s, true), Duration::from_secs(30 * 60));
}

#[test]
fn changing_model_resets_data_notice_and_caller_cannot_accept_it() {
    let t = Tmp::new();
    let (e, _rx) = engine(&t);
    let mut s = e.settings();
    s.model.data_notice_accepted = true;
    s.model.base_url = "https://llm.example/v1".into();
    e.call(Command::SaveSettings(Box::new(s.clone()))).unwrap();
    assert!(!e.settings().model.data_notice_accepted);
    assert_eq!(Store::open(&t.0).load_settings().unwrap().model.base_url, "https://llm.example/v1");

    s.model.base_url = "ftp://x".into();
    s.budget.max_minutes = 0;
    let err = e.call(Command::SaveSettings(Box::new(s))).unwrap_err();
    let fields: Vec<_> = err.fields.iter().map(|f| f.field.as_str()).collect();
    assert_eq!(fields, ["model.base_url", "budget.max_minutes"]);
    assert_eq!(e.settings().model.base_url, "https://llm.example/v1", "invalid save leaves state unchanged");
}

#[test]
fn plain_http_only_to_loopback_unless_allowed() {
    let t = Tmp::new();
    let (e, _rx) = engine(&t);
    let try_url = |url: &str, allow_plain_http: bool| {
        let mut s = e.settings();
        s.model.base_url = url.into();
        s.model.allow_plain_http = allow_plain_http;
        e.call(Command::SaveSettings(Box::new(s))).is_ok()
    };
    for ok in ["http://127.0.0.1:8080/v1", "http://localhost/v1", "http://[::1]:9000/v1", "https://llm.corp/v1"] {
        assert!(try_url(ok, false), "{ok}");
    }
    for bad in [
        "http://llm.corp/v1",
        "http://127.0.0.1.evil.com/v1",
        "http://10.0.0.5/v1",
        "ftp://127.0.0.1",
        "http://127.0.0.1:80@evil.example/v1",
        "http://localhost@evil.example/v1",
        r"http://localhost\@evil.example/v1",
        "http://[::1]@evil.example/v1",
    ] {
        assert!(!try_url(bad, false), "{bad}");
    }
    for ok in ["http://llm.corp/v1", "http://10.0.0.5:8000/v1"] {
        assert!(try_url(ok, true), "{ok}");
    }
    for bad in ["ftp://10.0.0.5", "http://"] {
        assert!(!try_url(bad, true), "{bad}");
    }
}

#[test]
fn toggling_plain_http_resets_data_notice() {
    let t = Tmp::new();
    let mut s = Settings::default();
    s.model.base_url = "http://127.0.0.1:8080/v1".into();
    s.model.name = "m".into();
    s.model.data_notice_accepted = true;
    Store::open(&t.0).save_settings(&s).unwrap();
    let (e, _rx) = engine(&t);
    assert!(e.settings().model.data_notice_accepted);
    let mut s = e.settings();
    s.model.allow_plain_http = true;
    e.call(Command::SaveSettings(Box::new(s))).unwrap();
    assert!(!e.settings().model.data_notice_accepted);
}

const SKILL: &str =
    "version: 1\nname: demo\ndescription: d\nsteps:\n  - id: 1\n    intent: wait\n    action: wait\n    wait_ms: 10\n";

#[test]
fn save_skill_checks_revision_and_fields() {
    let t = Tmp::new();
    let st = Store::open(&t.0);
    let skill = Skill::from_yaml(SKILL).unwrap();
    st.create_skill("demo", &skill).unwrap();
    let (e, _rx) = engine(&t);

    let Reply::Skill { skill: got, revision } = e.call(Command::GetSkill { name: "demo".into() }).unwrap() else {
        panic!()
    };
    let mut edited = (*got).clone();
    edited.description = "new".into();
    let save = |s: Skill, rev: &str| {
        e.call(Command::SaveSkill { name: "demo".into(), skill: Box::new(s), revision: rev.into() })
    };
    let Reply::Saved { status_changed, .. } = save(edited.clone(), &revision).unwrap() else { panic!() };
    assert!(!status_changed);
    assert_eq!(save(edited.clone(), &revision).unwrap_err().code, ErrorCode::Conflict);

    let mut renamed = edited;
    renamed.name = "other".into();
    let err = save(renamed, &revision).unwrap_err();
    assert_eq!((err.code, err.fields[0].field.as_str()), (ErrorCode::Invalid, "name"));

    let Reply::Skills(list) = e.call(Command::ListSkills).unwrap() else { panic!() };
    assert_eq!(list.len(), 1);
    assert_eq!((list[0].name.as_str(), list[0].description.as_str(), list[0].steps), ("demo", "new", 1));
    assert_eq!(e.call(Command::GetSkill { name: "missing".into() }).unwrap_err().code, ErrorCode::NotFound);
}
