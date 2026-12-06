//! T070: chấm bộ câu hỏi mẫu với máy chủ giả, chặn khi chưa chấp nhận thông báo, văn bản thông báo dữ liệu.
mod fake_model;

use fake_model::{FakeModel, Resp};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use teach_core::engine::{Command, Engine, Reply};
use teach_core::eval::{self, Case};
use teach_core::i18n::{self, ErrorCode, Lang};
use teach_core::model::{Client, Endpoint};
use teach_core::store::Store;

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Tmp {
        let p = std::env::temp_dir().join(format!(
            "teach-eval-test-{}-{}",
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

fn engine(t: &Tmp) -> Engine {
    let lock = format!("Local\\teach-eval-test-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
    Engine::with_worker_lock(Store::open(&t.0), &lock).unwrap().0
}

fn cases() -> Vec<Case> {
    let text = r#"{"id":"p1","kind":"pick_element","input":"STEP: s\nCANDIDATES:\n1. Button \"A\"\n2. Button \"B\"\nAnswer","expected":{"choice":2}}
{"id":"p2","kind":"pick_element","input":"STEP: s\nCANDIDATES:\n1. Button \"A\"\nAnswer","expected":{"choice":"none"}}
{"id":"d1","kind":"diagnose","input":"STEP: s\nNEW ELEMENTS:\n1. Button \"Cancel\"\nAnswer","expected":{"action":"dismiss","choice":1}}
{"id":"l1","kind":"label_step","input":"THIS: click Button \"Lưu\"\nLANGUAGE: vi","expected":{"language":"vi","must_contain":["Lưu"],"must_not_contain":["BaoCao"]}}
{"id":"l2","kind":"label_step","input":"THIS: click Button \"Lưu\"\nLANGUAGE: vi","expected":{"language":"vi","must_contain":["Lưu"],"must_not_contain":[]}}
{"id":"l3","kind":"label_step","input":"THIS: click Button \"Lưu\"\nLANGUAGE: vi","expected":{"language":"vi","must_contain":["Lưu"],"must_not_contain":["BaoCao"]}}"#;
    eval::parse_cases("t", text).unwrap()
}

#[test]
fn scores_per_kind_and_total() {
    let srv = FakeModel::start(vec![
        Resp::Content("{\"choice\": 2}".into()),
        Resp::Content("{\"choice\": \"none\"}".into()),
        Resp::Content("{\"action\":\"ask_user\"}".into()),
        Resp::Content("{\"intent\": \"Bấm \\\"Lưu\\\" để lưu\"}".into()),
        Resp::Content("{\"intent\": \"Click \\\"Lưu\\\" to save\"}".into()),
        Resp::Content("{\"intent\": \"Lưu BaoCao bằng nút \\\"Lưu\\\"\"}".into()),
    ]);
    let ep = Endpoint {
        base_url: srv.base_url.clone(),
        model: "glm-test".into(),
        timeout: Duration::from_secs(5),
        allow_plain_http: false,
    };
    let mut seen = Vec::new();
    let r = eval::run(&Client::new(ep, "k".into()).unwrap(), &cases(), false, &mut |d, n| seen.push((d, n))).unwrap();
    assert_eq!((r.scores.pick_element, r.scores.diagnose), (1.0, 0.0));
    assert!((r.scores.label_step - 1.0 / 3.0).abs() < 1e-9, "wrong language and forbidden string fail");
    assert!((r.scores.total - 3.0 / 6.0).abs() < 1e-9);
    assert_eq!(seen.last(), Some(&(6, 6)));
    assert!(!r.passes() && !r.publishable());
    assert_eq!(r.fingerprint, eval::fingerprint());
    let json = serde_json::to_string(&r).unwrap();
    assert!(
        !json.contains("127.0.0.1") && !json.contains("STEP:"),
        "result holds only model name, scores and case ids"
    );
}

#[test]
fn eval_is_blocked_until_data_notice_is_accepted_and_url_change_resets_it() {
    let t = Tmp::new();
    let srv = FakeModel::start(vec![]);
    let e = engine(&t);
    let mut s = e.settings();
    s.model.base_url = srv.base_url.clone();
    s.model.name = "m".into();
    e.call(Command::SaveSettings(Box::new(s))).unwrap();
    let err = e.run_eval(None).unwrap_err();
    assert_eq!(err.code, ErrorCode::Model);
    assert!(err.message.contains("model_notice_not_accepted"));
    assert!(srv.requests().is_empty());

    e.call(Command::AcceptDataNotice).unwrap();
    assert!(e.settings().model.data_notice_accepted);
    let mut s = e.settings();
    s.model.base_url = format!("{}/other", srv.base_url);
    e.call(Command::SaveSettings(Box::new(s))).unwrap();
    assert!(!e.settings().model.data_notice_accepted, "changing the URL resets the notice");
    let mut s = e.settings();
    s.model.name = "m2".into();
    e.call(Command::AcceptDataNotice).unwrap();
    e.call(Command::SaveSettings(Box::new(s))).unwrap();
    assert!(!e.settings().model.data_notice_accepted, "changing the model name resets the notice");
}

#[test]
fn data_notice_names_every_allowed_field_in_both_languages() {
    let required = [
        (
            Lang::Vi,
            [
                "ý định",
                "loại hành động",
                "tiêu đề cửa sổ",
                "tên tiến trình",
                "vai trò",
                "mã định danh",
                "trạng thái",
                "tên ô đích",
                "độ dài",
                "ảnh",
                "bí mật",
                "bộ nhớ tạm",
                "đã gõ",
                "tham số",
                "dữ liệu nghiệp vụ",
            ],
        ),
        (
            Lang::En,
            [
                "intent",
                "action type",
                "window title",
                "process name",
                "role",
                "automation id",
                "state",
                "target field name",
                "length",
                "screenshots",
                "secret",
                "clipboard",
                "typed text",
                "parameter",
                "business data",
            ],
        ),
    ];
    for (lang, words) in required {
        let text = i18n::data_notice(lang, false).to_lowercase();
        for w in words {
            assert!(text.contains(w), "{lang:?} notice misses {w:?}");
        }
        let plain = i18n::data_notice(lang, true).to_lowercase();
        assert!(plain.contains("http://") && (plain.contains("api key")));
    }
    let t = Tmp::new();
    let e = engine(&t);
    let mut s = e.settings();
    s.model.base_url = "http://llm.corp/v1".into();
    s.model.name = "m".into();
    s.model.allow_plain_http = true;
    e.call(Command::SaveSettings(Box::new(s))).unwrap();
    let Reply::Text(n) = e.call(Command::DataNotice).unwrap() else { panic!() };
    assert!(n.contains("http://"));
}

#[test]
fn duplicate_hotkeys_are_rejected() {
    let t = Tmp::new();
    let e = engine(&t);
    let mut s = e.settings();
    s.hotkeys.record_stop = "alt + CTRL + p".into();
    let err = e.call(Command::SaveSettings(Box::new(s))).unwrap_err();
    assert_eq!(err.code, ErrorCode::Invalid);
    assert_eq!(
        err.fields.iter().map(|f| (f.field.as_str(), f.code)).collect::<Vec<_>>(),
        [("hotkeys.record_stop", "duplicate")]
    );
}

#[test]
fn test_connection_reports_configuration_errors_at_once() {
    let t = Tmp::new();
    let e = engine(&t);
    let err = e.call(Command::TestConnection).unwrap_err();
    assert_eq!(err.code, ErrorCode::Model);
    assert!(err.message.contains("model_not_configured"));
    assert_eq!(e.activity(), None);
}
