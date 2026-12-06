//! T057: client model với máy chủ giả trên 127.0.0.1 (contracts/model-protocol.md, FR-030…FR-035).
mod fake_model;

use fake_model::{FakeModel, Resp};
use std::time::Duration;
use teach_core::model::parse::{Answer, Kind};
use teach_core::model::prompt::{self, Element, PickInput, Question, Target};
use teach_core::model::redact::Redactor;
use teach_core::model::{CallLog, Client, Endpoint, ModelError, Outcome};
use teach_core::skill::Action;

const KEY: &str = "sk-TEST-KEY-0123456789";

fn client(base_url: &str, timeout_ms: u64) -> Client {
    let ep = Endpoint {
        base_url: base_url.into(),
        model: "deepseek-chat".into(),
        timeout: Duration::from_millis(timeout_ms),
        allow_plain_http: false,
    };
    Client::new(ep, KEY.into()).unwrap()
}

fn pick(n: usize) -> Question {
    Question::Pick(PickInput {
        intent: "Bấm nút Lưu".into(),
        action: Action::Click,
        window_title: "Hoá đơn - Excel".into(),
        process: "EXCEL.EXE".into(),
        recorded: Target { role: "Button".into(), name: "Lưu".into(), automation_id: Some("FileSave".into()) },
        candidates: (1..=n)
            .map(|i| Element {
                role: "Button".into(),
                name: format!("Lưu {i}"),
                automation_id: None,
                states: vec!["enabled"],
                window: None,
            })
            .collect(),
    })
}

fn ask(c: &Client, q: &Question) -> (Result<Outcome, ModelError>, Vec<CallLog>) {
    let mut logs = Vec::new();
    let r = c.ask(q, &Redactor::default(), &mut |l| logs.push(l));
    (r, logs)
}

#[test]
fn think_block_and_extra_text_are_ignored() {
    let srv = FakeModel::start(vec![
        Resp::Content("<think>{\"choice\": 1}</think>\nI pick: {\"choice\": 2} because".into()),
        Resp::WithReasoning("{\"choice\": \"none\"}".into()),
    ]);
    let c = client(&srv.base_url, 5000);
    assert_eq!(ask(&c, &pick(3)).0, Ok(Outcome::Answer(Answer::Choice(2))));
    assert_eq!(ask(&c, &pick(3)).0, Ok(Outcome::Answer(Answer::NoChoice)));
    let req = &srv.requests()[0];
    assert_eq!(req.path, "/v1/chat/completions");
    let v = req.json();
    assert_eq!(
        (v["temperature"].as_i64(), v["stream"].as_bool(), v["model"].as_str()),
        (Some(0), Some(false), Some("deepseek-chat"))
    );
    for absent in ["tools", "max_tokens", "response_format"] {
        assert!(v.get(absent).is_none(), "{absent} must not be sent");
    }
    assert_eq!(v["messages"][0]["role"], "system");
    assert!(
        req.headers.contains(&format!("Bearer {KEY}"))
            || req.headers.to_lowercase().contains(&format!("bearer {}", KEY.to_lowercase()))
    );
}

#[test]
fn wrong_then_right_on_retry_without_echoing_the_wrong_answer() {
    let srv = FakeModel::start(vec![
        Resp::Content("{\"choice\": \"S3cret!xyz là đáp án\"}".into()),
        Resp::Content("{\"choice\": 1}".into()),
    ]);
    let (r, logs) = ask(&client(&srv.base_url, 5000), &pick(3));
    assert_eq!(r, Ok(Outcome::Answer(Answer::Choice(1))));
    let reqs = srv.requests();
    assert_eq!(reqs.len(), 2);
    assert!(!reqs[1].body.contains("S3cret"), "retry must not resend the first answer");
    assert!(
        reqs[1].json()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["role"] != "assistant" || !m["content"].as_str().unwrap().contains("S3cret"))
    );
    assert_eq!(
        reqs[1].last_user(),
        prompt::retry_message(Kind::PickElement, teach_core::model::parse::ParseError::NotAllowed)
    );
    assert_eq!(logs.len(), 2);
    assert_eq!((logs[0].valid, logs[0].error), (false, Some("not_allowed")));
    assert!(logs[1].valid && logs[1].request.ends_with(&reqs[1].last_user()));
}

#[test]
fn wrong_twice_is_invalid_and_out_of_range_counts_as_wrong() {
    let srv = FakeModel::start(vec![Resp::Content("{\"choice\": 7}".into()), Resp::Content("no json at all".into())]);
    let (r, logs) = ask(&client(&srv.base_url, 5000), &pick(3));
    assert_eq!(r, Ok(Outcome::Invalid));
    assert_eq!(Kind::PickElement.fallback(), Some(Answer::NoChoice));
    assert_eq!(logs.iter().map(|l| l.error).collect::<Vec<_>>(), [Some("out_of_range"), Some("no_json")]);
    assert!(srv.requests()[1].last_user().contains("(out_of_range)"));
}

#[test]
fn auth_error_never_leaks_the_key_even_when_echoed() {
    for status in [401, 403] {
        let srv = FakeModel::start(vec![Resp::EchoHeaders(status)]);
        let (r, logs) = ask(&client(&srv.base_url, 5000), &pick(2));
        assert_eq!(r, Err(ModelError::Auth));
        let shown = format!("{:?} {} {:?}", r, r.as_ref().unwrap_err(), logs);
        assert!(!shown.contains(KEY) && !shown.contains("sk-TEST"), "{shown}");
        assert_eq!(srv.requests().len(), 1);
    }
}

#[test]
fn rate_limit_and_server_errors_are_unavailable_without_resend() {
    for (status, detail) in [(429, "http_429"), (503, "http_5xx")] {
        let srv = FakeModel::start(vec![Resp::Status(status, "{}".into()), Resp::Content("{\"choice\":1}".into())]);
        assert_eq!(ask(&client(&srv.base_url, 5000), &pick(2)).0, Err(ModelError::Unavailable(detail)));
        assert_eq!(srv.requests().len(), 1, "no automatic retry on {status}");
    }
}

#[test]
fn oversized_body_is_a_format_error() {
    let srv = FakeModel::start(vec![Resp::Huge(300 * 1024), Resp::Huge(300 * 1024)]);
    let (r, logs) = ask(&client(&srv.base_url, 10_000), &pick(2));
    assert_eq!(r, Ok(Outcome::Invalid));
    assert_eq!(logs[0].error, Some("too_long"));
}

#[test]
fn timeout_is_unavailable() {
    let srv =
        FakeModel::start(vec![Resp::Delay(Duration::from_secs(3), Box::new(Resp::Content("{\"choice\":1}".into())))]);
    let started = std::time::Instant::now();
    let (r, logs) = ask(&client(&srv.base_url, 500), &pick(2));
    assert_eq!(r, Err(ModelError::Unavailable("timeout")));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(logs[0].error, Some("unavailable"));
}

#[test]
fn plain_http_to_other_hosts_is_refused_before_sending() {
    let ep = |url: &str, allow| Endpoint {
        base_url: url.into(),
        model: "m".into(),
        timeout: Duration::from_secs(1),
        allow_plain_http: allow,
    };
    assert_eq!(Client::new(ep("http://llm.corp.local/v1", false), KEY.into()).unwrap_err(), ModelError::UrlRefused);
    assert!(Client::new(ep("http://llm.corp.local/v1", true), KEY.into()).is_ok());
    assert!(Client::new(ep("https://llm.corp.local/v1", false), KEY.into()).is_ok());
}

#[test]
fn oversized_question_is_trimmed_or_not_sent() {
    let srv = FakeModel::start(vec![Resp::Content("{\"choice\":1}".into())]);
    let c = client(&srv.base_url, 5000);
    let mut q = pick(40);
    if let Question::Pick(p) = &mut q {
        for e in &mut p.candidates {
            e.name = format!("{} {}", e.name, "dài ".repeat(60));
        }
    }
    assert_eq!(ask(&c, &q).0, Ok(Outcome::Answer(Answer::Choice(1))));
    let req = &srv.requests()[0];
    let chars: usize =
        req.json()["messages"].as_array().unwrap().iter().map(|m| m["content"].as_str().unwrap().chars().count()).sum();
    assert!(chars.div_ceil(4) <= prompt::MAX_TOKENS);
    let kept = prompt::count_options(&req.last_user());
    assert!(kept > 0 && kept < 40 && req.last_user().contains("\n1. Button \"Lưu 1 "));

    let srv = FakeModel::start(vec![]);
    let mut q = pick(1);
    if let Question::Pick(p) = &mut q {
        p.candidates[0].name = "x".repeat(9000);
    }
    assert_eq!(ask(&client(&srv.base_url, 5000), &q).0, Ok(Outcome::NoRoom));
    assert!(srv.requests().is_empty());
}

#[test]
fn json_schema_is_sent_only_when_enabled_and_answer_is_still_parsed() {
    let srv = FakeModel::start(vec![
        Resp::Content("{\"choice\": 2}".into()),
        Resp::Content("{\"choice\": 9}".into()),
        Resp::Content("{\"choice\": 1}".into()),
    ]);
    let (r, _) = ask(&client(&srv.base_url, 5000), &pick(3));
    assert_eq!(r.unwrap(), Outcome::Answer(Answer::Choice(2)));
    let (r, logs) = ask(&client(&srv.base_url, 5000).with_json_schema(true), &pick(3));
    assert_eq!(r.unwrap(), Outcome::Answer(Answer::Choice(1)), "out-of-range answer is re-asked even with a schema");
    assert_eq!(logs.len(), 2);
    let reqs = srv.requests();
    assert!(reqs[0].json().get("response_format").is_none());
    for req in &reqs[1..] {
        let rf = &req.json()["response_format"];
        assert_eq!(rf["type"], "json_schema");
        assert_eq!(rf["json_schema"]["schema"]["properties"]["choice"]["anyOf"][0]["maximum"], 3);
    }
}
