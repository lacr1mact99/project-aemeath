//! T027: FakeDesktop behaves like a Desktop through `dyn Desktop`.
mod support;

use std::time::Duration;

use support::{Effect, FakeDesktop, FakeElement};
use teach_core::platform::input::{Dispatch, Event, MouseButton, Op};
use teach_core::platform::ocr::OcrError;
use teach_core::platform::uia::{Condition, ElementInfo};
use teach_core::platform::window::{FindResult, WindowInfo};
use teach_core::platform::{Desktop, Rect};

fn window(hwnd: isize, process: &str, title: &str) -> WindowInfo {
    WindowInfo {
        hwnd,
        pid: 1,
        process: process.into(),
        process_path: format!(r"C:\x\{process}"),
        title: title.into(),
        rect: Rect { left: 0, top: 0, right: 800, bottom: 600 },
    }
}

fn button(window: isize, name: &str, rect: Rect) -> FakeElement {
    FakeElement {
        window,
        info: ElementInfo {
            name: name.into(),
            role: "Button".into(),
            rect: Some(rect),
            enabled: true,
            ..Default::default()
        },
        value: None,
        password: Some(false),
    }
}

fn scenario() -> FakeDesktop {
    let d = FakeDesktop::default();
    d.add_window(window(1, "EXCEL.EXE", "Hoá đơn - Excel"));
    d.add_window(window(2, "notepad.exe", "Untitled"));
    d.add_element(button(1, "Lưu", Rect { left: 10, top: 10, right: 60, bottom: 40 }));
    d.add_element(button(1, "Đóng", Rect { left: 100, top: 10, right: 150, bottom: 40 }));
    d.set_foreground(Some(1));
    d
}

#[test]
fn finds_windows_and_elements() {
    let fake = scenario();
    let d: &dyn Desktop = &fake;
    let FindResult::One(w) = d.find_window("excel.exe", Some("hoá")) else { panic!("expected one window") };
    assert_eq!(w.hwnd, 1);
    assert_eq!(d.find_window("winword.exe", None), FindResult::NotFound);
    assert_eq!(d.foreground().map(|w| w.hwnd), Some(1));

    let at = d.element_at(20, 20).unwrap();
    assert_eq!(d.element_info(&at).unwrap().name, "Lưu");
    assert!(d.element_at(500, 500).is_err());

    let by_name = Condition { name: Some("Đóng".into()), ..Default::default() };
    assert_eq!(d.find_all(1, &by_name).unwrap().len(), 1);
    assert_eq!(d.find_all(1, &Condition::default()).unwrap().len(), 2);
    assert!(d.find_all(2, &Condition::default()).unwrap().is_empty());
}

#[test]
fn click_is_recorded_and_stopped_gate_sends_nothing() {
    let fake = scenario();
    let d: &dyn Desktop = &fake;
    let click = Op::Click { x: 20, y: 20, button: MouseButton::Left };
    assert_eq!(d.send_input(&click), Dispatch::Sent(Ok(())));
    assert!(fake.events().contains(&Event::MouseButton { button: MouseButton::Left, down: true }));

    let target = d.element_at(20, 20).unwrap();
    assert!(matches!(d.set_value(&target, "x".into()), Dispatch::Sent(Ok(()))));
    assert_eq!(d.value(&target).unwrap(), "x");

    d.gate().stop();
    let before = fake.events().len();
    assert_eq!(d.send_input(&click), Dispatch::NotSent);
    assert!(matches!(d.invoke(&target), Dispatch::NotSent));
    assert_eq!(fake.events().len(), before);
    assert_eq!(fake.effects(), vec![Effect::SetValue { element: 0, text: "x".into() }]);
}

#[test]
fn lock_idle_ocr_foreground_and_capture() {
    let fake = scenario();
    let d: &dyn Desktop = &fake;
    assert!(!d.is_locked());
    fake.set_locked(true);
    assert!(d.is_locked());
    fake.set_idle(Duration::from_secs(90));
    assert_eq!(d.idle(), Duration::from_secs(90));

    assert_eq!(d.ocr_around(1, (0, 0), 10, &[]), Ok(Vec::new()));
    fake.set_ocr(Err(OcrError::OcrTimeout));
    assert_eq!(d.ocr_around(1, (0, 0), 10, &[]), Err(OcrError::OcrTimeout));

    assert!(d.bring_to_foreground(2).is_ok());
    assert_eq!(d.foreground().map(|w| w.hwnd), Some(2));
    assert!(d.bring_to_foreground(99).is_err());
    d.gate().stop();
    assert_eq!(d.bring_to_foreground(1), Err("stopped".into()));
    assert_eq!(d.foreground().map(|w| w.hwnd), Some(2));
    assert_eq!(d.launch("notepad.exe", &[]), Err("stopped".into()));
    d.gate().reset();

    let out = std::env::temp_dir().join("teach_desktop_fake_capture.png");
    assert_eq!(d.capture(1, &[], &out), Ok((1, 1)));
    assert!(out.exists());
    assert_eq!(fake.captures().len(), 1);
    let _ = std::fs::remove_file(out);
}

#[test]
fn focus_launch_elevation_and_value_scenario() {
    let fake = scenario();
    let d: &dyn Desktop = &fake;
    assert!(d.focused_element().is_err());
    fake.set_focused(Some(1));
    let focused = d.focused_element().unwrap();
    assert_eq!(d.element_info(&focused).unwrap().name, "Đóng");

    fake.set_value_of(1, "42");
    assert_eq!(d.value(&focused).unwrap(), "42");
    assert_eq!(d.is_password(&focused), Some(false));

    assert!(!d.is_elevated(1));
    fake.set_elevated(1);
    assert!(d.is_elevated(1));

    assert_eq!(d.launch("excel.exe", &["a.xlsx".into()]), Ok(1));
    assert_eq!(fake.launches(), vec![("excel.exe".to_string(), vec!["a.xlsx".to_string()])]);

    d.bring_to_foreground(2).unwrap();
    assert_eq!(fake.foreground_requests(), vec![2]);
}
