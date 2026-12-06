//! T017: round-trip ví dụ của contracts/skill-format.md, mỗi quy tắc hợp lệ một ca sai, dấu vân tay thực thi.
use teach_core::skill::*;

const EXAMPLE: &str = include_str!("fixtures/skills/format_example.yaml");

fn example() -> Skill {
    Skill::from_yaml(EXAMPLE).expect("ví dụ trong contract phải tải được")
}

fn codes(s: &Skill) -> Vec<(String, &'static str)> {
    s.validate().into_iter().map(|e| (e.field, e.code)).collect()
}

fn has(s: &Skill, field: &str, code: &str) -> bool {
    codes(s).iter().any(|(f, c)| f == field && *c == code)
}

#[test]
fn example_valid_and_round_trips() {
    let s = example();
    assert!(s.validate().is_empty(), "{:?}", s.validate());
    let back = Skill::from_yaml(&s.to_yaml().unwrap()).unwrap();
    assert_eq!(s, back);
    // `confirmed.fingerprint` trong ví dụ là giá trị minh hoạ → draft.
    assert_eq!(s.status(), Status::Draft);
}

#[test]
fn rule1_unknown_fields_and_status_rejected() {
    assert!(Skill::from_yaml(&EXAMPLE.replace("version: 1\n", "version: 1\nstatus: ready\n")).is_err());
    assert!(Skill::from_yaml(&EXAMPLE.replace("version: 1\n", "version: 1\nlast_confirmed_run: x\n")).is_err());
    assert!(
        Skill::from_yaml(&EXAMPLE.replace("    intent: Mở Excel\n", "    intent: Mở Excel\n    foo: 1\n")).is_err()
    );
    let mut s = example();
    s.version = 2;
    assert!(has(&s, "version", "unsupported_version"));
}

#[test]
fn rule2_fields_per_action() {
    let mut s = example();
    s.steps[1].text = Some("x".into()); // click có text
    assert!(has(&s, "steps[1].text", "not_allowed"));
    let mut s = example();
    s.steps[2].target = None; // type thiếu target
    assert!(has(&s, "steps[2].target", "required"));
    let mut s = example();
    s.steps[0].action = Action::Wait;
    s.steps[0].launch = None;
    s.steps[0].wait_ms = Some(60_001);
    assert!(has(&s, "steps[0].wait_ms", "out_of_range"));
}

#[test]
fn rule3_selector_form_and_order() {
    let mut s = example();
    let t = s.steps[1].target.as_mut().unwrap();
    t[0].name = Some("Lưu".into()); // automation_id + name = hai dạng
    assert!(has(&s, "steps[1].target[0]", "selector_form"));

    let mut s = example();
    let t = s.steps[1].target.as_mut().unwrap();
    t[0].at = Some(At { role: "Button".into(), name: None });
    assert!(has(&s, "steps[1].target[0].at", "not_allowed"));

    let mut s = example();
    let t = s.steps[1].target.as_mut().unwrap();
    t.swap(3, 4); // selector có patch đứng trước selector gốc xy
    assert!(has(&s, "steps[1].target[4]", "selector_order"));

    let mut s = example();
    let t = s.steps[1].target.as_mut().unwrap();
    t.swap(2, 3); // gốc đứng sau xy_in_window
    assert!(has(&s, "steps[1].target[3]", "selector_order"));

    let mut s = example();
    let t = s.steps[1].target.as_mut().unwrap();
    t[3].xy_in_window = Some([1.2, 0.5]);
    assert!(has(&s, "steps[1].target[3].xy_in_window", "out_of_range"));

    let mut s = example();
    let t = s.steps[1].target.as_mut().unwrap();
    t[3].patch = t[4].patch.clone();
    assert!(has(&s, "steps[1].target[3].patch", "not_allowed"));
}

#[test]
fn rule4_placeholders() {
    let mut s = example();
    s.steps[2].text = Some("BaoCao-{{khong_co}}.pdf".into());
    assert!(has(&s, "steps[2].text", "unknown_input"));
    let mut s = example();
    s.steps[2].text = Some("{{secret:Hoa}}".into());
    assert!(has(&s, "steps[2].text", "bad_placeholder"));
}

#[test]
fn rule4_placeholders_outside_text() {
    let mut s = example();
    s.steps[1].keys = Some("{{secret:cong_bao_cao}}".into());
    assert!(has(&s, "steps[1].keys", "secret_not_allowed"));
    let mut s = example();
    s.steps[2].intent = "Gõ {{khong_co}}".into();
    assert!(has(&s, "steps[2].intent", "unknown_input"));
    let mut s = example();
    let target = s.steps.iter_mut().find_map(|st| st.target.as_mut()).unwrap();
    target[0].name = Some("{{secret:cong_bao_cao}}".into());
    assert!(s.validate().iter().any(|e| e.field.ends_with(".target") && e.code == "secret_not_allowed"));
    let mut s = example();
    s.steps[2].intent = "a {{ b".into();
    assert!(has(&s, "steps[2].intent", "bad_placeholder"));
}

#[test]
fn rule5_expect_no_secret_no_xy() {
    let mut s = example();
    s.steps[2].expect = vec![Condition::TargetValueEquals("{{secret:cong_bao_cao}}".into())];
    assert!(has(&s, "steps[2].expect[0]", "secret_not_allowed"));
    let mut s = example();
    s.steps[1].skip_if =
        Some(Condition::ElementExists(Selector { xy_in_window: Some([0.1, 0.1]), ..Default::default() }));
    assert!(has(&s, "steps[1].skip_if", "selector_form"));
}

#[test]
fn rule6_no_escape() {
    let mut s = example();
    s.steps[2].text = Some("a {{ b".into());
    assert!(has(&s, "steps[2].text", "bad_placeholder"));
}

#[test]
fn rule8_repeat_safe() {
    let mut s = example();
    s.steps[3].repeat_safe = true; // bước có approval: true
    assert!(has(&s, "steps[3].repeat_safe", "conflicts_approval"));
    let mut s = example();
    s.steps[0].repeat_safe = true; // launch
    assert!(has(&s, "steps[0].repeat_safe", "not_allowed"));
}

#[test]
fn double_only_on_click() {
    let mut s = example();
    s.steps[0].double = true;
    assert!(has(&s, "steps[0].double", "not_allowed"));
    let click = s.steps.iter().position(|x| x.action == Action::Click).unwrap();
    let mut s = example();
    s.steps[click].double = true;
    assert!(!s.validate().iter().any(|e| e.field.ends_with(".double")));
}

#[test]
fn names() {
    let mut s = example();
    s.name = "Xuat Bao Cao".into();
    assert!(has(&s, "name", "invalid_name"));
    let mut s = example();
    s.inputs[0].name = "secret".into();
    assert!(has(&s, "inputs[0].name", "invalid_name"));
    let mut s = example();
    s.steps[0].intent = "a\nb".into();
    assert!(has(&s, "steps[0].intent", "invalid_intent"));
}

#[test]
fn warnings() {
    let mut s = example();
    s.steps[3].approval = false;
    let w = s.compute_warnings();
    assert!(w[3].contains(&"unverifiable"), "expect: [] → unverifiable");
    assert!(!w[1].contains(&"coordinates_only"));

    s.steps[1].target = Some(vec![Selector { xy_in_window: Some([0.5, 0.5]), ..Default::default() }]);
    assert!(s.compute_warnings()[1].contains(&"coordinates_only"));

    // suggest_approval: nút "Gửi" (so khớp bỏ dấu), không tự bật approval.
    s.steps[1].target =
        Some(vec![Selector { role: Some("Button".into()), name: Some("GUI".into()), ..Default::default() }]);
    assert!(s.compute_warnings()[1].contains(&"suggest_approval"));
    s.refresh_warnings();
    assert!(!s.steps[1].approval);

    // clipboard_external: Ctrl+V không có Ctrl+C trước.
    let mut paste = s.steps[0].clone();
    paste.action = Action::Hotkey;
    paste.launch = None;
    paste.keys = Some("Ctrl + V".into());
    let mut copy = paste.clone();
    copy.keys = Some("Ctrl+C".into());
    s.steps = vec![paste.clone()];
    assert!(s.compute_warnings()[0].contains(&"clipboard_external"));
    s.steps = vec![copy, paste];
    assert!(!s.compute_warnings()[1].contains(&"clipboard_external"));

    let mut del = s.steps[0].clone();
    del.keys = Some("Shift+Delete".into());
    s.steps = vec![del];
    assert!(s.compute_warnings()[0].contains(&"suggest_approval"));
}

#[test]
fn fingerprint_stable_for_non_exec_changes() {
    let base = example();
    let fp = base.exec_fingerprint();
    assert_eq!(fp.len(), 16);

    let mut s = base.clone();
    s.steps[1].intent = "khác".into();
    s.description = "khác".into();
    s.steps[1].warnings = vec!["unverifiable".into()];
    assert_eq!(s.exec_fingerprint(), fp, "intent/description/warnings");

    let mut s = base.clone();
    let t = s.steps[1].target.as_mut().unwrap();
    t.push(Selector {
        role: Some("Button".into()),
        name: Some("Save".into()),
        patch: Some(Patch { id: "p-x-3".into(), run: "x".into(), pending_review: true }),
        ..Default::default()
    });
    assert_eq!(s.exec_fingerprint(), fp, "thêm selector tự vá");
    s.steps[1].target.as_mut().unwrap()[4].patch.as_mut().unwrap().pending_review = false;
    assert_eq!(s.exec_fingerprint(), fp, "Giữ tự vá");
    s.steps[1].target.as_mut().unwrap().remove(4);
    assert_eq!(s.exec_fingerprint(), fp, "Hoàn tác tự vá");
}

type SkillEdit = Box<dyn Fn(&mut Skill)>;

#[test]
fn fingerprint_changes_for_exec_changes() {
    let base = example();
    let fp = base.exec_fingerprint();
    let changes: Vec<(&str, SkillEdit)> = vec![
        ("text", Box::new(|s| s.steps[2].text = Some("x".into()))),
        ("expect", Box::new(|s| s.steps[1].expect.clear())),
        ("approval", Box::new(|s| s.steps[1].approval = true)),
        ("repeat_safe", Box::new(|s| s.steps[1].repeat_safe = false)),
        ("double", Box::new(|s| s.steps[1].double = !s.steps[1].double)),
        ("order", Box::new(|s| s.steps.swap(1, 2))),
        ("orig selector", Box::new(|s| s.steps[1].target.as_mut().unwrap()[0].automation_id = Some("X".into()))),
    ];
    for (what, f) in changes {
        let mut s = base.clone();
        f(&mut s);
        assert_ne!(s.exec_fingerprint(), fp, "{what}");
    }
}

#[test]
fn ready_iff_fingerprint_matches() {
    let mut s = example();
    s.confirmed = Some(Confirmed { run: "r".into(), fingerprint: s.exec_fingerprint() });
    assert_eq!(s.status(), Status::Ready);
    s.steps[1].intent = "sửa nhãn".into();
    assert_eq!(s.status(), Status::Ready);
    s.steps[2].text = Some("khác".into());
    assert_eq!(s.status(), Status::Draft);
}

#[test]
fn substitute_keeps_secrets() {
    let mut m = std::collections::HashMap::new();
    m.insert("tuan".to_string(), "2026-W47".to_string());
    assert_eq!(substitute("BaoCao-{{tuan}}.pdf {{secret:k}}", &m), "BaoCao-2026-W47.pdf {{secret:k}}");
}

const MARK_SKILL: &str = "version: 1\nname: demo\nsteps:\n  - id: 7\n    intent: Nhập\n    action: type\n    window: {process: a.exe}\n    text: \"Báo cáo 2026-W48.pdf\"\n    target: [{role: Edit, name: Tên}]\n  - id: 8\n    intent: Chờ\n    action: wait\n    wait_ms: 10\n";

fn input(name: &str) -> Input {
    Input { name: name.into(), description: "tuần".into(), example: "2026-W48".into() }
}

fn mark_skill() -> Skill {
    Skill::from_yaml(MARK_SKILL).unwrap()
}

fn text_of(s: &Skill, id: u32) -> Option<&str> {
    s.steps.iter().find(|x| x.id == id).and_then(|x| x.text.as_deref())
}

#[test]
fn mark_parameter_replaces_range_and_adds_input() {
    let mut s = mark_skill();
    s.mark_parameter(7, 8, 16, input("tuan")).unwrap();
    assert_eq!(text_of(&s, 7), Some("Báo cáo {{tuan}}.pdf"));
    assert_eq!(s.inputs, vec![input("tuan")]);
    assert!(s.validate().is_empty(), "{:?}", s.validate());
}

#[test]
fn mark_parameter_reuses_existing_input_name() {
    let mut s = mark_skill();
    s.mark_parameter(7, 0, 3, input("tuan")).unwrap();
    s.mark_parameter(7, 9, 12, Input { name: "tuan".into(), description: String::new(), example: String::new() })
        .unwrap();
    assert_eq!(text_of(&s, 7), Some("{{tuan}} {{tuan}} 2026-W48.pdf"));
    assert_eq!(s.inputs.len(), 1);
    assert_eq!(s.inputs[0].description, "tuần");
}

#[test]
fn mark_parameter_errors_leave_skill_unchanged() {
    let before = mark_skill();
    let cases: [(u32, usize, usize, &str, MarkError); 8] = [
        (99, 0, 1, "x", MarkError::StepNotFound),
        (8, 0, 1, "x", MarkError::NoText),
        (7, 3, 3, "x", MarkError::InvalidRange),
        (7, 5, 2, "x", MarkError::InvalidRange),
        (7, 0, 999, "x", MarkError::InvalidRange),
        (7, 0, 3, "Tuan", MarkError::InvalidName),
        (7, 0, 3, "secret", MarkError::InvalidName),
        (7, 0, 3, "", MarkError::InvalidName),
    ];
    for (id, a, b, name, want) in cases {
        let mut s = mark_skill();
        assert_eq!(s.mark_parameter(id, a, b, input(name)), Err(want), "{id} {a} {b} {name}");
        assert_eq!(s, before);
    }
}

#[test]
fn mark_parameter_rejects_range_that_breaks_a_placeholder() {
    let mut s = mark_skill();
    s.mark_parameter(7, 0, 3, input("a")).unwrap();
    let before = s.clone();
    assert_eq!(text_of(&s, 7), Some("{{a}} cáo 2026-W48.pdf"));
    assert_eq!(s.mark_parameter(7, 1, 3, input("b")), Err(MarkError::BadPlaceholder));
    assert_eq!(s.mark_parameter(7, 0, 9, input("b")), Err(MarkError::BadPlaceholder));
    assert_eq!(s.mark_parameter(7, 0, 1, input("b")), Err(MarkError::BadPlaceholder));
    assert_eq!(s.mark_parameter(7, 4, 5, input("b")), Err(MarkError::BadPlaceholder));
    assert_eq!(s, before);
}
