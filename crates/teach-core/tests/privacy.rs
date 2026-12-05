//! T058 (phần model): request gửi máy chủ giả và log không chứa bí mật / giá trị tham số / văn bản đã gõ (SC-009, FR-033).
//! Phần ảnh lúc chạy và `run.jsonl` của lần chạy thật chờ runner (T040/T041).
mod fake_model;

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
    let ep = Endpoint { base_url: base_url.into(), model: "m".into(), timeout: Duration::from_secs(5), allow_plain_http: false };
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
            Element { role: "Button".into(), name: format!("xin CHÀO BẠN {PARAM}"), automation_id: None, states: vec!["enabled"], window: None },
            Element { role: "Text".into(), name: "ab Z9 tab".into(), automation_id: None, states: vec![], window: None },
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
    let srv = FakeModel::start(vec![Resp::Content(format!("I think {PARAM} and {SECRET}: not json")), Resp::Content("{\"choice\": 1}".into())]);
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
    let q = Question::Label { this: "type 14 characters into Edit \"Mã\" in \"Phiếu thu\"".into(), lang: teach_core::i18n::Lang::Vi };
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
