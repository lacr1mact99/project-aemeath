//! T058 (phần model): request gửi máy chủ giả và log không chứa bí mật / giá trị tham số / văn bản đã gõ (SC-009, FR-033).
//! T037 (phần ghi): recorder với nguồn sự kiện giả — bí mật, bộ nhớ tạm, ảnh, `uncertain`, không bỏ sự kiện, khoá phiên.
//! Phần ảnh lúc chạy và `run.jsonl` của lần chạy thật chờ runner (T040/T041).
mod fake_model;
mod support;

use fake_model::{FakeModel, Resp};
use std::time::Duration;
use teach_core::model::parse::Answer;
use teach_core::model::prompt::{Element, PickInput, Question, Target};
use teach_core::model::redact::{MASK, Redactor};
use teach_core::model::{CallLog, Client, Endpoint, ModelError, Outcome};
use teach_core::skill::Action;

const SECRET: &str = "S3cret!xyz";
const PARAM: &str = "KHACH-HANG-ABC";
const TYPED: &str = "Xin chào bạn";

fn client(base_url: &str) -> Client {
    let ep = Endpoint {
        base_url: base_url.into(),
        model: "m".into(),
        timeout: Duration::from_secs(5),
        allow_plain_http: false,
    };
    Client::new(ep, "sk-key-123".into()).unwrap()
}

fn redactor() -> Redactor {
    Redactor::new([PARAM, TYPED, "ab"], [SECRET, "Z9"])
}

fn leaky_question() -> Question {
    Question::Pick(PickInput {
        intent: format!("Gõ {TYPED} cho khách {PARAM}"),
        action: Action::Click,
        window_title: format!("Hoá đơn khach-hang-abc — {SECRET}"),
        process: "erp.exe".into(),
        recorded: Target { role: "Button".into(), name: format!("Lưu {SECRET}"), automation_id: None },
        candidates: vec![
            Element {
                role: "Button".into(),
                name: format!("xin CHÀO BẠN {PARAM}"),
                automation_id: None,
                states: vec!["enabled"],
                window: None,
            },
            Element {
                role: "Text".into(),
                name: "ab Z9 tab".into(),
                automation_id: None,
                states: vec![],
                window: None,
            },
        ],
    })
}

fn assert_clean(s: &str) {
    let low = s.to_lowercase();
    for v in [SECRET, PARAM, TYPED] {
        assert!(!low.contains(&v.to_lowercase()), "leaked {v:?} in {s}");
    }
}

#[test]
fn requests_and_logs_never_contain_sensitive_values() {
    let srv = FakeModel::start(vec![
        Resp::Content(format!("I think {PARAM} and {SECRET}: not json")),
        Resp::Content("{\"choice\": 1}".into()),
    ]);
    let mut logs: Vec<CallLog> = Vec::new();
    let r = client(&srv.base_url).ask(&leaky_question(), &redactor(), &mut |l| logs.push(l));
    assert_eq!(r, Ok(Outcome::Answer(Answer::Choice(1))));
    let reqs = srv.requests();
    assert_eq!(reqs.len(), 2);
    for q in &reqs {
        assert_clean(&q.body);
    }
    let user = reqs[0].last_user();
    assert!(user.contains(MASK));
    assert!(user.contains("ab ") && user.contains("tab"), "plain value shorter than 3 chars is not masked");
    assert!(!user.contains("Z9"), "secret is masked whatever its length");
    for l in &logs {
        assert_clean(&serde_json::to_string(l).unwrap());
    }
    assert!(logs[0].response.contains(MASK));
}

#[test]
fn model_answer_with_parameter_value_is_masked_before_logging() {
    let srv = FakeModel::start(vec![Resp::Content(format!("{{\"intent\": \"Nhập {PARAM} vào ô Mã\"}}"))]);
    let mut logs = Vec::new();
    let q = Question::Label {
        this: "type 14 characters into Edit \"Mã\" in \"Phiếu thu\"".into(),
        lang: teach_core::i18n::Lang::Vi,
    };
    let r = client(&srv.base_url).ask(&q, &redactor(), &mut |l| logs.push(l));
    assert_eq!(r, Ok(Outcome::Answer(Answer::Intent(format!("Nhập {MASK} vào ô Mã")))));
    assert_clean(&serde_json::to_string(&logs).unwrap());
}

#[test]
fn authorization_goes_only_to_the_configured_server() {
    let other = FakeModel::start(vec![Resp::Content("{\"choice\":1}".into())]);
    let redirect = format!("{{}}\r\nLocation: {}/chat/completions", other.base_url);
    let srv = FakeModel::start(vec![Resp::Status(307, redirect)]);
    let r = client(&srv.base_url).ask(&leaky_question(), &redactor(), &mut |_| {});
    assert_eq!(r, Err(ModelError::Unavailable("http_redirect")));
    assert!(srv.requests()[0].headers.to_lowercase().contains("authorization: bearer sk-key-123"));
    assert!(other.requests().is_empty(), "redirect not followed, key not sent elsewhere");
}

mod recording {
    use super::SECRET;
    use super::support::{FakeDesktop, FakeElement};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;
    use teach_core::platform::Rect;
    use teach_core::platform::hooks::{RawEvent, SessionChange, Signal, now_tick};
    use teach_core::platform::input::MouseButton;
    use teach_core::platform::uia::ElementInfo;
    use teach_core::platform::window::WindowInfo;
    use teach_core::recorder::{self, Msg, Note, PauseReason, Setup, Warning};
    use teach_core::trace::{self, Event, EventKind, Screen, Uncertain};

    const HWND: isize = 100;
    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn desktop() -> FakeDesktop {
        let d = FakeDesktop::default();
        d.add_window(WindowInfo {
            hwnd: HWND,
            pid: 999_999,
            process: "app.exe".into(),
            process_path: "C:\\app.exe".into(),
            title: "Đăng nhập".into(),
            rect: Rect::from_xywh([0, 0, 800, 600]),
        });
        d.set_foreground(Some(HWND));
        d
    }

    fn field(d: &FakeDesktop, name: &str, rect: Option<[i32; 4]>, password: Option<bool>) -> usize {
        d.add_element(FakeElement {
            window: HWND,
            info: ElementInfo {
                name: name.into(),
                role: "Edit".into(),
                rect: rect.map(Rect::from_xywh),
                enabled: true,
                ..ElementInfo::default()
            },
            value: None,
            password,
        })
    }

    fn key(c: char) -> [Msg; 2] {
        let ev = |down| {
            Msg::Signal(Signal::Input {
                event: RawEvent::Key { vk: 0xE7, scan: c as u16, flags: 0x10, extra: 0, down, time: now_tick() },
                foreground: HWND,
            })
        };
        [ev(true), ev(false)]
    }

    fn typed(text: &str) -> Vec<Msg> {
        text.chars().flat_map(key).collect()
    }

    fn click(x: i32, y: i32, time: u32) -> [Msg; 2] {
        let ev = |down| {
            Msg::Signal(Signal::Input {
                event: RawEvent::Button { button: MouseButton::Left, down, x, y, flags: 0, extra: 0, time },
                foreground: HWND,
            })
        };
        [ev(true), ev(false)]
    }

    fn ctrl_c() -> Vec<Msg> {
        [(0xA2u16, true), (0x43, true), (0x43, false), (0xA2, false)]
            .into_iter()
            .map(|(vk, down)| {
                Msg::Signal(Signal::Input {
                    event: RawEvent::Key { vk, scan: 0, flags: 0, extra: 0, down, time: now_tick() },
                    foreground: HWND,
                })
            })
            .collect()
    }

    struct Run {
        events: Vec<Event>,
        raw: String,
        notes: Vec<Note>,
        outcome: recorder::Outcome,
        dir: PathBuf,
    }

    impl Drop for Run {
        fn drop(&mut self) {
            _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// Chạy recorder trên luồng riêng; `script(d, tx)` gửi sự kiện, rồi gửi `Stop`.
    fn record(d: &FakeDesktop, script: impl FnOnce(&FakeDesktop, &mpsc::Sender<Msg>)) -> Run {
        let dir = std::env::temp_dir().join(format!(
            "teach-rec-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        _ = fs::remove_dir_all(&dir);
        let notes = Mutex::new(Vec::new());
        let (tx, rx) = mpsc::channel();
        let outcome = std::thread::scope(|s| {
            let (dir, notes) = (&dir, &notes);
            let worker = s.spawn(move || {
                let notify = |n| notes.lock().unwrap().push(n);
                let setup = Setup {
                    dir: dir.clone(),
                    id: "t".into(),
                    goal: "g".into(),
                    screen: Screen { width: 800, height: 600, scale: 1.0 },
                    free_space_ok: &|| true,
                    notify: &notify,
                    ignore_windows: Vec::new(),
                };
                recorder::record(d, setup, &rx).unwrap()
            });
            script(d, &tx);
            tx.send(Msg::Stop).unwrap();
            worker.join().unwrap()
        });
        let raw = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        let events = trace::read_events(&dir.join("events.jsonl")).unwrap();
        assert!(trace::read_meta(&dir.join("meta.yaml")).is_ok());
        Run { events, raw, notes: notes.into_inner().unwrap(), outcome, dir }
    }

    fn types(events: &[Event]) -> Vec<&EventKind> {
        events.iter().map(|e| &e.kind).filter(|k| matches!(k, EventKind::Type { .. })).collect()
    }

    fn shot_files(dir: &std::path::Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir.join("shots"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn password_and_unknown_fields_leave_no_characters_and_masks_cover_their_rect() {
        let d = desktop();
        let pw = field(&d, "Mật khẩu", Some([10, 10, 200, 20]), Some(true));
        let unknown = field(&d, "Mã PIN", Some([10, 40, 200, 20]), None);
        let plain = field(&d, "Tên", Some([10, 70, 200, 20]), Some(false));
        let run = record(&d, |d, tx| {
            for (el, text) in [(pw, SECRET), (unknown, "Z9-unknown-pin"), (plain, "hello")] {
                d.set_focused(Some(el));
                for m in typed(text) {
                    tx.send(m).unwrap();
                }
                std::thread::sleep(Duration::from_millis(300));
                for m in click(700, 500, now_tick()) {
                    tx.send(m).unwrap();
                }
                std::thread::sleep(Duration::from_millis(700));
            }
            for m in ctrl_c() {
                tx.send(m).unwrap();
            }
        });
        for leaked in [SECRET, "S3cret", "Z9-unknown", "unknown-pin"] {
            assert!(!run.raw.contains(leaked), "{leaked} leaked into events.jsonl");
        }
        let t = types(&run.events);
        assert_eq!(t.len(), 3, "{t:?}");
        assert!(matches!(t[0], EventKind::Type { secret: true, text: None, .. }));
        assert!(matches!(t[1], EventKind::Type { secret: true, text: None, .. }));
        assert!(matches!(t[2], EventKind::Type { secret: false, text: Some(s), .. } if s == "hello"));
        let masks = d.capture_masks();
        assert!(
            masks.iter().any(|m| m.contains(&Rect::from_xywh([10, 10, 200, 20]))),
            "password rect masked: {masks:?}"
        );
        assert!(masks.iter().any(|m| m.contains(&Rect::from_xywh([10, 40, 200, 20]))), "unknown field rect masked");
        assert_eq!(
            run.notes.iter().filter(|n| matches!(n, Note::Warning { kind: Warning::TextNotRecorded, .. })).count(),
            2
        );
        let clip: Vec<_> = run.events.iter().filter(|e| matches!(e.kind, EventKind::Clipboard { .. })).collect();
        assert_eq!(clip.len(), 1);
        let line = run.raw.lines().find(|l| l.contains("\"clipboard\"")).unwrap();
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        let mut keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["cause_t_ms", "kind", "op", "source", "t_ms", "window"], "clipboard carries no content");
    }

    #[test]
    fn keys_followed_by_a_queued_click_are_secret_even_if_focus_now_is_a_plain_field() {
        let d = desktop();
        let pw = field(&d, "Mật khẩu", Some([10, 10, 200, 20]), Some(true));
        let plain = field(&d, "Tên", Some([10, 70, 200, 20]), Some(false));
        d.set_delay(Duration::from_millis(300));
        let run = record(&d, |d, tx| {
            d.set_focused(Some(pw));
            for m in click(5, 5, now_tick()) {
                tx.send(m).unwrap();
            }
            for m in typed(SECRET) {
                tx.send(m).unwrap();
            }
            for m in click(20, 75, now_tick()) {
                tx.send(m).unwrap();
            }
            d.set_focused(Some(plain));
        });
        assert!(!run.raw.contains(SECRET) && !run.raw.contains("S3cret"), "{}", run.raw);
        let t = types(&run.events);
        assert!(matches!(t.as_slice(), [EventKind::Type { secret: true, text: None, .. }]), "{t:?}");
    }

    #[test]
    fn secret_field_without_rect_gets_no_shots_and_no_files() {
        let d = desktop();
        let el = field(&d, "", None, None);
        let run = record(&d, |d, tx| {
            d.set_focused(Some(el));
            for m in typed("hunter2") {
                tx.send(m).unwrap();
            }
        });
        let t = types(&run.events);
        assert_eq!(t.len(), 1);
        let EventKind::Type { secret: true, c, .. } = t[0] else { panic!("{t:?}") };
        assert_eq!((c.shot_before.as_deref(), c.shot_after.as_deref()), (None, None));
        assert!(shot_files(&run.dir).is_empty(), "{:?}", shot_files(&run.dir));
        assert!(!run.raw.contains("hunter2"));
    }

    #[test]
    fn stale_event_is_marked_uncertain() {
        let d = desktop();
        field(&d, "Lưu", Some([0, 0, 100, 100]), Some(false));
        let run = record(&d, |_, tx| {
            let old = now_tick().wrapping_sub(recorder::RECORD_LAG_LIMIT_MS as u32 + 500);
            for m in click(50, 50, old) {
                tx.send(m).unwrap();
            }
        });
        let EventKind::Click { c, .. } =
            &run.events.iter().find(|e| matches!(e.kind, EventKind::Click { .. })).unwrap().kind
        else {
            unreachable!()
        };
        assert!(
            c.uncertain.contains(&Uncertain::Element) && c.uncertain.contains(&Uncertain::ShotBefore),
            "{:?}",
            c.uncertain
        );
    }

    #[test]
    fn twenty_fast_clicks_with_slow_uia_are_all_recorded_in_order() {
        let d = desktop();
        field(&d, "Nút", Some([0, 0, 800, 600]), Some(false));
        d.set_delay(Duration::from_millis(200));
        let run = record(&d, |_, tx| {
            for i in 0..20 {
                for m in click(10 + i * 10, 300, now_tick()) {
                    tx.send(m).unwrap();
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let xs: Vec<i32> = run
            .events
            .iter()
            .filter_map(|e| if let EventKind::Click { x, .. } = e.kind { Some(x) } else { None })
            .collect();
        assert_eq!(xs, (0..20).map(|i| 10 + i * 10).collect::<Vec<_>>());
        let states: Vec<_> = run
            .events
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::State { uncertain, .. } if uncertain.contains(&Uncertain::State)))
            .collect();
        assert!(!states.is_empty(), "state cut short by the next queued click is uncertain");
    }

    #[test]
    fn recorded_time_excludes_pause() {
        let d = desktop();
        let started = std::time::Instant::now();
        let run = record(&d, |_, tx| {
            std::thread::sleep(Duration::from_millis(200));
            tx.send(Msg::Pause).unwrap();
            std::thread::sleep(Duration::from_millis(500));
            tx.send(Msg::Resume).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        });
        let wall = started.elapsed().as_millis() as u64;
        let r = run.outcome.recorded_ms;
        assert!(r >= 300 && r + 400 <= wall, "recorded={r} wall={wall}");
        assert!(run.outcome.paused_ms >= 400, "{}", run.outcome.paused_ms);
    }

    #[test]
    fn session_lock_pauses_until_resume() {
        let d = desktop();
        let el = field(&d, "Ghi chú", Some([0, 0, 100, 20]), Some(false));
        let run = record(&d, |d, tx| {
            d.set_focused(Some(el));
            tx.send(Msg::Signal(Signal::Session(SessionChange::Locked))).unwrap();
            for m in typed("while-locked") {
                tx.send(m).unwrap();
            }
            tx.send(Msg::Signal(Signal::Session(SessionChange::Unlocked))).unwrap();
            for m in typed("still-paused") {
                tx.send(m).unwrap();
            }
            std::thread::sleep(Duration::from_millis(100));
            tx.send(Msg::Resume).unwrap();
            for m in typed("ok") {
                tx.send(m).unwrap();
            }
        });
        assert!(run.notes.iter().any(|n| matches!(n, Note::Paused { reason: PauseReason::SessionLocked, .. })));
        assert!(!run.raw.contains("while-locked") && !run.raw.contains("still-paused"));
        let t = types(&run.events);
        assert!(matches!(t.as_slice(), [EventKind::Type { text: Some(s), .. }] if s == "ok"), "{t:?}");
    }
}
