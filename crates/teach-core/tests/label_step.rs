//! T062: gắn nhãn nền bằng model (FR-011) — chỉ bước hiện tại, bước gõ chỉ có độ dài, giữ nhãn tất định khi lỗi.
mod fake_model;

use fake_model::{FakeModel, Resp};
use std::fs;
use std::time::Duration;
use teach_core::compiler::label_steps;
use teach_core::i18n::Lang;
use teach_core::model::{Client, Endpoint};
use teach_core::skill::Skill;
use teach_core::store::{Store, StoreError};

const FIXTURE: &str = include_str!("fixtures/skills/notepad_save.yaml");

fn setup(script: Vec<Resp>) -> (FakeModel, Store, Client, Skill, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("teach-label-test-{}-{}", std::process::id(), script.len()));
    _ = fs::remove_dir_all(&dir);
    let store = Store::open(&dir);
    let skill = Skill::from_yaml(FIXTURE).unwrap();
    store.create_skill(&skill.name, &skill).unwrap();
    let srv = FakeModel::start(script);
    let ep = Endpoint {
        base_url: srv.base_url.clone(),
        model: "m".into(),
        timeout: Duration::from_secs(5),
        allow_plain_http: false,
    };
    (srv, store, Client::new(ep, "k".into()).unwrap(), skill, dir)
}

#[test]
fn labels_only_the_current_step_and_keeps_deterministic_label_on_failure() {
    let (srv, store, client, before, dir) = setup(vec![
        Resp::Content("{\"intent\": \"Gõ lời chào vào ô \\\"Text editor\\\"\"}".into()),
        Resp::Content("not json".into()),
        Resp::Content("{\"intent\": \"\"}".into()),
        Resp::Status(503, "{}".into()),
    ]);
    let changed = label_steps(&store, &before.name, &client, Lang::Vi, Duration::from_secs(60)).unwrap();
    assert_eq!(changed, 1);
    let (after, _) = store.load_skill(&before.name).unwrap();
    assert_eq!(after.steps[0].intent, "Gõ lời chào vào ô \"Text editor\"");
    assert_eq!(after.steps[1].intent, before.steps[1].intent, "invalid twice keeps the deterministic label");
    assert_eq!(after.steps[2..], before.steps[2..], "model error stops labelling, later steps untouched");
    assert_eq!(after.steps[0].text, before.steps[0].text);

    let reqs = srv.requests();
    assert_eq!(reqs.len(), 4);
    let first = reqs[0].last_user();
    assert!(first.starts_with("THIS: type 8 characters into") && first.contains("LANGUAGE: vi"), "{first}");
    for r in &reqs {
        assert!(
            !r.body.contains("Xin chào") && !r.body.contains("ghichu-test") && !r.body.contains(&before.description)
        );
        let user = r.last_user();
        assert!(user.starts_with("THIS:") || user.starts_with("Invalid answer"), "{user}");
    }
    let log = fs::read_to_string(store.label_log_path(&before.name)).unwrap();
    assert_eq!(log.lines().count(), 4, "one model_call line per request");
    assert!(log.lines().all(|l| l.contains("\"type\":\"model_call\"") && l.contains("\"step\":")));
    _ = fs::remove_dir_all(dir);
}

#[test]
fn deleted_skill_stops_without_recreating_it() {
    let (srv, store, client, skill, dir) = setup(vec![Resp::Content("{\"intent\":\"x\"}".into())]);
    fs::remove_dir_all(store.skill_dir(&skill.name)).unwrap();
    assert_eq!(label_steps(&store, &skill.name, &client, Lang::En, Duration::from_secs(60)), Err(StoreError::NotFound));
    assert!(srv.requests().is_empty() && !store.skill_dir(&skill.name).exists());
    _ = fs::remove_dir_all(dir);
}

#[test]
fn zero_budget_sends_nothing() {
    let (srv, store, client, skill, dir) = setup(vec![]);
    assert_eq!(label_steps(&store, &skill.name, &client, Lang::En, Duration::ZERO), Ok(0));
    assert!(srv.requests().is_empty());
    _ = fs::remove_dir_all(dir);
}
