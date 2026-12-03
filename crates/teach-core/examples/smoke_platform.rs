//! Chạy thử platform thật trên `bench_target`: `cargo build -p teach-core --examples` rồi
//! `cargo run -p teach-core --example smoke_platform`. Ra `ok`/`FAIL` cho từng bước; mã thoát 1 nếu có FAIL.
//! Mọi input chỉ gửi khi `bench_target` đang ở foreground; không đưa lên được thì dừng, không gửi gì.

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command};
use std::sync::Arc;
use std::thread::sleep;
use std::time::Duration;

use teach_core::platform::input::{Dispatch, Gate, InputBlocked, MouseButton, Op};
use teach_core::platform::uia::Condition;
use teach_core::platform::window::{FindResult, WindowInfo};
use teach_core::platform::{Desktop, ElementRef, Rect, SystemDesktop};

const PIPE: &str = r"\\.\pipe\teach-bench-target";
const TEXT: &str = "Xin chào ạ Ươ";

fn pipe(cmd: &str) -> String {
    let mut f = OpenOptions::new().read(true).write(true).open(PIPE).expect("pipe");
    writeln!(f, "{cmd}").unwrap();
    let mut line = String::new();
    BufReader::new(f).read_line(&mut line).unwrap();
    line.trim().to_string()
}

fn launch_bench(desktop: &dyn Desktop) -> (Child, WindowInfo) {
    let exe = std::env::current_exe().unwrap().with_file_name("bench_target.exe");
    let mut child = Command::new(exe).spawn().expect("bench_target.exe built next to this example");
    for _ in 0..50 {
        if let FindResult::One(win) = desktop.find_window("BENCH_TARGET.EXE", Some("bench target")) {
            return (child, win);
        }
        sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("bench_target window not found");
}

fn by_id(desktop: &dyn Desktop, hwnd: isize, id: &str) -> ElementRef {
    let cond = Condition { automation_id: Some(id.into()), role: None, name: None };
    desktop.find_all(hwnd, &cond).expect("find_all").into_iter().next().unwrap_or_else(|| panic!("no element {id}"))
}

fn center(rect: Rect) -> (i32, i32) {
    ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2)
}

struct Smoke<'a> {
    desktop: &'a dyn Desktop,
    bench: Child,
    target: isize,
    failures: u32,
}

impl Smoke<'_> {
    fn check(&mut self, name: &str, ok: bool, detail: impl std::fmt::Debug) {
        println!("{} {name}: {detail:?}", if ok { "ok  " } else { "FAIL" });
        if !ok {
            self.failures += 1;
        }
    }

    fn finish(&mut self, code: i32) -> ! {
        let _ = self.bench.kill();
        let _ = self.bench.wait();
        std::process::exit(code)
    }

    fn send(&mut self, op: Op) -> Dispatch<Result<(), InputBlocked>> {
        let fg = self.desktop.foreground().map(|w| w.hwnd);
        if fg != Some(self.target) {
            println!("ABORT foreground is not bench_target, nothing sent");
            self.finish(2);
        }
        self.desktop.send_input(&op)
    }
}

fn main() {
    let desktop = SystemDesktop::new(Arc::new(Gate::system())).expect("uia");
    let (bench, win) = launch_bench(&desktop);
    let mut s = Smoke { desktop: &desktop, bench, target: win.hwnd, failures: 0 };
    s.check("find window (case-insensitive)", true, (&win.process, &win.title, win.rect));
    let brought = desktop.bring_to_foreground(win.hwnd);
    sleep(Duration::from_millis(300));
    s.check("bring_to_foreground", brought.is_ok(), &brought);
    s.check("is_elevated false", !desktop.is_elevated(win.hwnd), ());

    let edit = by_id(&desktop, win.hwnd, "1001");
    let save = by_id(&desktop, win.hwnd, "1002");
    let edit_info = desktop.element_info(&edit).unwrap();
    let save_info = desktop.element_info(&save).unwrap();
    s.check("edit info", edit_info.rect.is_some(), (&edit_info.role, &edit_info.name, edit_info.rect));
    s.check("save info", teach_core::fold(&save_info.name) == "luu", (&save_info.role, &save_info.name));
    s.check("edit is_password Some(false)", desktop.is_password(&edit) == Some(false), desktop.is_password(&edit));

    let (sx, sy) = center(save_info.rect.unwrap());
    let at = desktop.element_at(sx, sy).and_then(|e| desktop.element_info(&e));
    s.check("element_at save center", at.as_ref().is_ok_and(|i| i.automation_id == "1002"), at.map(|i| i.name));

    pipe("reset");
    let (ex, ey) = center(edit_info.rect.unwrap());
    s.send(Op::Click { x: ex, y: ey, button: MouseButton::Left });
    sleep(Duration::from_millis(200));
    s.send(Op::Text(TEXT.into()));
    sleep(Duration::from_millis(200));
    s.send(Op::Click { x: sx, y: sy, button: MouseButton::Left });
    sleep(Duration::from_millis(300));
    let state = pipe("state");
    s.check("SendInput click+unicode text+save", state.contains(&format!("\"last_saved\":\"{TEXT}\"")), &state);

    let set = desktop.set_value(&edit, "qua SetValue".into());
    sleep(Duration::from_millis(200));
    s.check("SetValue via Gate", matches!(set, Dispatch::Sent(Ok(()))), desktop.value(&edit));

    let out = std::env::temp_dir().join("smoke_platform_capture.png");
    let mask = Rect { right: ex, bottom: ey, ..edit_info.rect.unwrap() };
    let cap = desktop.capture(win.hwnd, &[mask], &out);
    let [_, _, ww, wh] = win.rect.to_xywh();
    s.check(
        "capture size matches window rect",
        cap.as_ref().is_ok_and(|&(w, h)| (w as i32 - ww).abs() <= 2 && (h as i32 - wh).abs() <= 2),
        (&cap, &out),
    );

    let words = desktop.ocr_around(win.hwnd, (sx, sy), 60, &[]);
    let hit = words.as_ref().ok().and_then(|w| teach_core::platform::ocr::find_label(w, "Lưu").cloned());
    let near = hit.as_ref().is_some_and(|(_, r)| save_info.rect.unwrap().contains(center(*r).0, center(*r).1));
    s.check("ocr finds 'Lưu' inside save button", near, (&hit, words.map(|w| w.len())));

    desktop.gate().stop();
    let after_stop = s.send(Op::KeyDown(0x41));
    s.check("dispatch after stop NotSent", matches!(after_stop, Dispatch::NotSent), ());

    pipe("reset");
    println!("{} failure(s)", s.failures);
    let code = i32::from(s.failures > 0);
    s.finish(code);
}
