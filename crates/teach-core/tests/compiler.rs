//! T032: biên dịch bản ghi → skill (FR-008…FR-013, FR-054) — fixture `notepad_save`, `notepad_reference`, `ten_minutes`.
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use teach_core::compiler::{CompileError, Compiled, compile};
use teach_core::i18n::Lang;
use teach_core::skill::*;
use teach_core::store::Store;

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Tmp {
        let p = std::env::temp_dir().join(format!(
            "teach-compiler-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
    fn store(&self) -> Store {
        Store::open(self.0.join("data"))
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        _ = fs::remove_dir_all(&self.0);
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dest);
        } else {
            fs::copy(e.path(), dest).unwrap();
        }
    }
}

fn fixture_trace(t: &Tmp, name: &str, id: &str) -> PathBuf {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/traces").join(name);
    let dir = t.store().trace_dir(id);
    copy_dir(&src, &dir);
    dir
}

const META: &str = "id: 'TRACE'\ngoal: Lưu ghi chú hôm nay\nstarted_at: '2026-11-22T09:15:00+07:00'\nended_at: '2026-11-22T09:25:00+07:00'\npaused_ms: 0\nstop_reason: user\nscreen:\n  width: 1920\n  height: 1080\n  scale: 1.0\n";

fn inline_trace(t: &Tmp, id: &str, events: &str) -> PathBuf {
    let dir = t.store().trace_dir(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("events.jsonl"), events).unwrap();
    fs::write(dir.join("meta.yaml"), META.replace("TRACE", id)).unwrap();
    dir
}

fn compile_fixture(name: &str, id: &str, lang: Lang) -> (Tmp, Compiled) {
    let t = Tmp::new();
    let dir = fixture_trace(&t, name, id);
    let c = compile(&t.store(), &dir, lang).unwrap();
    (t, c)
}

fn expected_save() -> Skill {
    Skill::from_yaml(include_str!("fixtures/skills/notepad_save.yaml")).unwrap()
}

fn forms(s: &Step) -> Vec<SelectorForm> {
    s.target.iter().flatten().map(|x| x.form().unwrap()).collect()
}

fn step(c: &Compiled, id: u32) -> &Step {
    c.skill.steps.iter().find(|s| s.id == id).unwrap()
}

#[test]
fn notepad_save_matches_expected_skill() {
    let (_t, c) = compile_fixture("notepad_save", "20261122-091500", Lang::Vi);
    let want = expected_save();
    assert!(want.validate().is_empty(), "{:?}", want.validate());
    assert_eq!(c.skill_name, "luu-ghi-chu-va-gui");
    assert_eq!(c.skill.steps.len(), want.steps.len());
    for (got, exp) in c.skill.steps.iter().zip(&want.steps) {
        assert_eq!(got, exp, "bước {}", exp.id);
    }
    assert_eq!(c.skill, want);
    assert!(c.skill.validate().is_empty());
    assert_eq!(c.skill.status(), Status::Draft);
}

#[test]
fn saved_to_store_and_shots_copied() {
    let (t, c) = compile_fixture("notepad_save", "20261122-091500", Lang::Vi);
    let st = t.store();
    let (loaded, rev) = st.load_skill(&c.skill_name).unwrap();
    assert_eq!(loaded, c.skill);
    assert_eq!(rev, c.revision);
    let shots = st.skill_dir(&c.skill_name).join("shots");
    for n in ["0001a.png", "0001b.png", "0008a.png", "0008b.png"] {
        assert!(shots.join(n).is_file(), "{n}");
    }
    assert!(st.trace_dir("20261122-091500").join("events.jsonl").is_file(), "trace được giữ");
    assert_eq!(c.skill.source_trace.as_deref(), Some("20261122-091500"));
}

#[test]
fn selector_priority_order() {
    let (_t, c) = compile_fixture("notepad_save", "20261122-091500", Lang::Vi);
    use SelectorForm::*;
    assert_eq!(forms(step(&c, 4)), [AutomationId, RoleName, Xy]);
    assert_eq!(forms(step(&c, 7)), [RoleName, Xy]);
    assert_eq!(forms(step(&c, 6)), [OcrText, Xy]);
    assert_eq!(forms(step(&c, 5)), [Xy]);
    assert_eq!(forms(step(&c, 1)), [AutomationId, RoleName]);
    assert!(step(&c, 2).target.is_none());
}

#[test]
fn expect_from_state_only_new_conditions() {
    let (_t, c) = compile_fixture("notepad_save", "20261122-091500", Lang::Vi);
    assert_eq!(
        step(&c, 2).expect,
        [
            Condition::WindowTitleContains("Save As".into()),
            Condition::ElementExists(Selector { automation_id: Some("1001".into()), ..Default::default() }),
            Condition::ElementExists(Selector { automation_id: Some("1".into()), ..Default::default() }),
        ]
    );
    assert!(step(&c, 3).expect.is_empty(), "tiêu đề và nút Save đã đúng trước hành động");
    assert!(step(&c, 3).warnings.contains(&"unverifiable".to_string()));
    assert_eq!(step(&c, 4).expect, [Condition::WindowTitleContains("ghichu-test.txt - Notepad".into())]);
}

#[test]
fn coordinates_only_and_at() {
    let (_t, c) = compile_fixture("notepad_save", "20261122-091500", Lang::Vi);
    let s5 = step(&c, 5);
    assert!(s5.warnings.contains(&"coordinates_only".to_string()));
    assert_eq!(s5.target.as_ref().unwrap()[0].at, None);
    let xy4 = step(&c, 4).target.as_ref().unwrap().last().unwrap();
    assert_eq!(xy4.xy_in_window, Some([0.5, 0.25]));
    assert_eq!(xy4.at, Some(At { role: "Button".into(), name: Some("Save".into()) }));
    let xy12 = step(&c, 12).target.as_ref().unwrap().last().unwrap();
    assert!(xy12.xy_in_window.is_some() && xy12.at.is_none());
    assert!(!step(&c, 12).warnings.contains(&"coordinates_only".to_string()));
}

#[test]
fn clipboard_events_do_not_add_steps() {
    let (_t, c) = compile_fixture("notepad_save", "20261122-091500", Lang::Vi);
    assert_eq!(c.skill.steps.len(), 14);
    assert!(step(&c, 10).warnings.contains(&"clipboard_external".to_string()));
    assert_eq!(step(&c, 10).keys.as_deref(), Some("Ctrl+V"));
    assert!(!step(&c, 11).warnings.contains(&"clipboard_external".to_string()));
    assert!(step(&c, 13).warnings.contains(&"clipboard_external".to_string()), "nguồn unknown → cảnh báo bước kế tiếp");
}

#[test]
fn menu_copy_then_paste_is_not_external() {
    let t = Tmp::new();
    let w =
        r#""window":{"title":"A - Notepad","process":"notepad.exe","process_path":"C:\\n.exe","rect":[0,0,100,100]}"#;
    let el = r#""element":{"name":"Copy","role":"MenuItem","is_password":false}"#;
    let ev = format!(
        concat!(
            r#"{{"t_ms":1,"kind":"click","button":"left","x":1,"y":1,{w},{el}}}"#,
            "\n",
            r#"{{"t_ms":2,"kind":"clipboard","op":"copy","source":"menu","cause_t_ms":1}}"#,
            "\n",
            r#"{{"t_ms":3,"kind":"click","button":"left","x":1,"y":1,{w},{el}}}"#,
            "\n",
            r#"{{"t_ms":4,"kind":"clipboard","op":"paste","source":"menu","cause_t_ms":3}}"#,
            "\n",
        ),
        w = w,
        el = el,
    );
    let dir = inline_trace(&t, "20261201-000001", &ev);
    let c = compile(&t.store(), &dir, Lang::En).unwrap();
    assert_eq!(c.skill.steps.len(), 2);
    assert!(c.skill.steps.iter().all(|s| !s.warnings.contains(&"clipboard_external".to_string())));

    let dir = inline_trace(&t, "20261201-000002", &ev.lines().skip(2).collect::<Vec<_>>().join("\n"));
    let c = compile(&t.store(), &dir, Lang::En).unwrap();
    assert_eq!(c.skill.steps.len(), 1);
    assert!(
        c.skill.steps[0].warnings.contains(&"clipboard_external".to_string()),
        "dán qua menu không có sao chép trước"
    );
}

#[test]
fn approval_suggested_never_set() {
    let (_t, c) = compile_fixture("notepad_save", "20261122-091500", Lang::Vi);
    let s7 = step(&c, 7);
    assert!(s7.warnings.contains(&"suggest_approval".to_string()));
    assert!(!s7.approval);
    assert!(c.skill.steps.iter().all(|s| !s.approval && !s.repeat_safe && s.skip_if.is_none()));
}

#[test]
fn uncertain_element_and_state_unused() {
    let (_t, c) = compile_fixture("notepad_save", "20261122-091500", Lang::Vi);
    let s12 = step(&c, 12);
    let used = format!("{:?}", s12.target);
    assert!(!used.contains("Nút lạ") && !used.contains("\"x\""), "{used}");
    assert!(s12.target.as_ref().unwrap().iter().all(|s| s.automation_id.is_none() && s.role.is_none()));
    assert!(s12.expect.is_empty());
    assert!(s12.warnings.contains(&"unverifiable".to_string()));
    assert!(!format!("{:?}", c.skill).contains("Hộp thoại"));
}

#[test]
fn secret_steps_have_no_text() {
    let (_t, c) = compile_fixture("notepad_save", "20261122-091500", Lang::Vi);
    for id in [8, 9] {
        let s = step(&c, id);
        assert_eq!(s.text.as_deref(), Some(""));
        assert!(s.warnings.contains(&"text_not_recorded".to_string()));
    }
}

#[test]
fn notepad_reference_four_steps() {
    let (t, c) = compile_fixture("notepad_reference", "20261122-100000", Lang::Vi);
    assert_eq!(c.skill_name, "luu-ghi-chu-hom-nay");
    let actions: Vec<_> = c.skill.steps.iter().map(|s| s.action).collect();
    assert_eq!(actions, [Action::Type, Action::Hotkey, Action::Type, Action::Click]);
    assert!(c.skill.steps.iter().all(|s| s.action != Action::Launch));
    assert!(c.skill.steps.iter().all(|s| !s.intent.is_empty()));
    assert!(c.skill.steps[1].target.is_none());
    for s in &c.skill.steps {
        assert!(!s.expect.is_empty() || s.warnings.contains(&"unverifiable".to_string()), "bước {}", s.id);
        if matches!(s.action, Action::Type | Action::Click) {
            assert!(!s.target.as_ref().unwrap().is_empty());
        }
    }
    assert_eq!(c.skill.status(), Status::Draft);
    let yaml = fs::read_to_string(t.store().skill_path("luu-ghi-chu-hom-nay")).unwrap();
    let on_disk = Skill::from_yaml(&yaml).unwrap();
    assert!(on_disk.validate().is_empty());
    assert_eq!(on_disk, c.skill);
}

#[test]
fn labels_deterministic_per_language() {
    let (_t, vi) = compile_fixture("notepad_reference", "20261122-100000", Lang::Vi);
    let (_t2, en) = compile_fixture("notepad_reference", "20261122-100000", Lang::En);
    let intents = |c: &Compiled| c.skill.steps.iter().map(|s| s.intent.clone()).collect::<Vec<_>>();
    assert_eq!(
        intents(&vi),
        ["Gõ vào ô \"Text editor\"", "Nhấn Ctrl+S", "Gõ vào ô \"File name:\"", "Bấm \"Save\" (Button)"]
    );
    assert_eq!(
        intents(&en),
        ["Type into \"Text editor\"", "Press Ctrl+S", "Type into \"File name:\"", "Click \"Save\" (Button)"]
    );
}

#[test]
fn skill_names_are_unique() {
    let t = Tmp::new();
    let a = fixture_trace(&t, "notepad_reference", "20261122-100000");
    let b = fixture_trace(&t, "notepad_reference", "20261122-100001");
    let first = compile(&t.store(), &a, Lang::Vi).unwrap();
    let second = compile(&t.store(), &b, Lang::Vi).unwrap();
    assert_eq!(first.skill_name, "luu-ghi-chu-hom-nay");
    assert_eq!(second.skill_name, "luu-ghi-chu-hom-nay-2");
    assert!(teach_core::store::valid_skill_name(&second.skill_name));
}

#[test]
fn launch_step_for_app_not_open_at_start() {
    let t = Tmp::new();
    let win = |p: &str, path: &str, title: &str| {
        format!(r#""window":{{"title":"{title}","process":"{p}","process_path":"{path}","rect":[0,0,200,100]}}"#)
    };
    let ev = format!(
        concat!(
            r#"{{"t_ms":1,"kind":"hotkey","keys":"Ctrl+L",{a}}}"#,
            "\n",
            r#"{{"t_ms":2,"kind":"window_focus",{b}}}"#,
            "\n",
            r#"{{"t_ms":3,"kind":"hotkey","keys":"F5",{b}}}"#,
            "\n",
            r#"{{"t_ms":4,"kind":"hotkey","keys":"F6",{b}}}"#,
            "\n",
        ),
        a = win("a.exe", "C:\\\\a.exe", "A"),
        b = win("calc.exe", "C:\\\\calc.exe", "Calculator"),
    );
    let dir = inline_trace(&t, "20261201-000003", &ev);
    let c = compile(&t.store(), &dir, Lang::En).unwrap();
    let actions: Vec<_> = c.skill.steps.iter().map(|s| s.action).collect();
    assert_eq!(actions, [Action::Hotkey, Action::Launch, Action::Hotkey, Action::Hotkey]);
    let l = &c.skill.steps[1];
    assert_eq!(l.launch, Some(Launch { path: "C:\\calc.exe".into(), args: vec![] }));
    assert_eq!(l.window.as_ref().unwrap().process, "calc.exe");
    assert_eq!(l.expect, [Condition::FocusedProcess("calc.exe".into())]);
    assert_eq!(l.intent, "Open calc.exe");
    assert!(c.skill.validate().is_empty());
}

#[test]
fn no_steps_deletes_trace() {
    let t = Tmp::new();
    let w = r#""window":{"title":"A","process":"a.exe","process_path":"C:\\a.exe","rect":[0,0,10,10]}"#;
    let ev = format!(
        "{{\"t_ms\":1,\"kind\":\"window_focus\",{w}}}\n{{\"t_ms\":2,\"kind\":\"clipboard\",\"op\":\"copy\",\"source\":\"unknown\",\"cause_t_ms\":0}}\n"
    );
    let dir = inline_trace(&t, "20261201-000004", &ev);
    assert_eq!(compile(&t.store(), &dir, Lang::Vi).unwrap_err(), CompileError::NoSteps);
    assert!(!dir.exists());
    assert!(!t.store().skills_dir().exists());

    let empty = inline_trace(&t, "20261201-000005", "");
    assert_eq!(compile(&t.store(), &empty, Lang::Vi).unwrap_err(), CompileError::NoSteps);
    assert!(!empty.exists());
}

#[test]
fn invalid_trace_is_kept_and_reported() {
    let t = Tmp::new();
    let dir = inline_trace(&t, "20261201-000006", "{not json}\n");
    assert!(matches!(compile(&t.store(), &dir, Lang::Vi), Err(CompileError::Trace(_))));
    assert!(dir.exists());
}

fn write_ten_minutes(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let w =
        r#""window":{"title":"Orders - App","process":"app.exe","process_path":"C:\\app.exe","rect":[0,0,1920,1040]}"#;
    let mut ev = String::new();
    for i in 0..200u64 {
        let t = i * 3000;
        writeln!(
            ev,
            r#"{{"t_ms":{},"kind":"click","button":"left","x":{},"y":{},"double":false,{w},"element":{{"name":"Row {i}","role":"ListItem","automation_id":"row{i}","is_password":false}}}}"#,
            t + 100,
            100 + i % 800,
            100 + i % 600,
        )
        .unwrap();
        writeln!(
            ev,
            r#"{{"t_ms":{},"kind":"state","after_t_ms":{},"focused_title":"Order {i} - App","new_elements":[{{"name":"Detail {i}","role":"Pane"}},{{"name":"Field","role":"Edit","automation_id":"f{i}"}}]}}"#,
            t + 600,
            t + 100,
        )
        .unwrap();
        writeln!(
            ev,
            r#"{{"t_ms":{},"kind":"type","text":"note {i}",{w},"element":{{"name":"Field","role":"Edit","automation_id":"f{i}","is_password":false}}}}"#,
            t + 1200,
        )
        .unwrap();
    }
    fs::write(dir.join("events.jsonl"), ev).unwrap();
    fs::write(dir.join("meta.yaml"), META.replace("TRACE", "20261201-100000")).unwrap();
}

#[test]
fn ten_minutes_compiles_within_budget() {
    let t = Tmp::new();
    let dir = t.store().trace_dir("20261201-100000");
    write_ten_minutes(&dir);
    let start = Instant::now();
    let c = compile(&t.store(), &dir, Lang::Vi).unwrap();
    let took = start.elapsed();
    assert_eq!(c.skill.steps.len(), 400);
    assert!(c.skill.validate().is_empty());
    if !cfg!(debug_assertions) {
        assert!(took <= Duration::from_secs(10), "{took:?}");
    }
}

#[test]
fn double_click_becomes_one_step() {
    let t = Tmp::new();
    let w = r#""window":{"title":"Tài liệu","process":"explorer.exe","process_path":"C:\\Windows\\explorer.exe","rect":[0,0,800,600]}"#;
    let el = r#""element":{"name":"bao-cao.xlsx","role":"ListItem","automation_id":"","class_name":"","path":[],"rect":[100,100,200,20],"is_password":false}"#;
    let click = |t_ms: u32, double: bool, shot: &str| {
        format!(
            r#"{{"t_ms":{t_ms},"kind":"click","button":"left","x":150,"y":110,"double":{double},{w},{el},"ocr_text":null,"shot_before":"{shot}a.png","shot_after":"{shot}b.png"}}"#
        )
    };
    let events = [click(100, false, "0001"), click(300, true, "0002"), click(2000, false, "0003")].join("\n") + "\n";
    let dir = inline_trace(&t, "20261205-090000", &events);
    let c = compile(&t.store(), &dir, Lang::Vi).unwrap();
    let clicks: Vec<&Step> = c.skill.steps.iter().filter(|s| s.action == Action::Click).collect();
    assert_eq!(clicks.len(), 2, "{:#?}", c.skill.steps);
    assert!(clicks[0].double && !clicks[1].double);
    assert_eq!(
        c.skill.steps.iter().map(|s| s.id).collect::<Vec<_>>(),
        (1..=c.skill.steps.len() as u32).collect::<Vec<_>>()
    );
    let back = Skill::from_yaml(&c.skill.to_yaml().unwrap()).unwrap();
    assert!(back.steps.iter().any(|s| s.double));
}
