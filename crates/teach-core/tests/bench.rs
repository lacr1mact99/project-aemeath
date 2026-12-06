//! T045: `bench` chế độ 1 — bản sao, `reset.ps1`/`check.ps1`, đếm "thành công giả" (SC-005).
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;

use support::FakeDesktop;
use teach_core::bench;
use teach_core::engine::{RunEnv, RunEnvFactory};
use teach_core::runner::SystemClock;

struct Tmp(PathBuf);
impl Drop for Tmp {
    fn drop(&mut self) {
        _ = fs::remove_dir_all(&self.0);
    }
}

fn skill(dir: &Path, name: &str, check_exit: u8) {
    let d = dir.join(name);
    fs::create_dir_all(&d).unwrap();
    fs::write(
        d.join("skill.yaml"),
        format!("version: 1\nname: {name}\nsteps:\n  - id: 1\n    intent: wait\n    action: wait\n    wait_ms: 10\n"),
    )
    .unwrap();
    fs::write(d.join("reset.ps1"), "exit 0\n").unwrap();
    fs::write(d.join("check.ps1"), format!("exit {check_exit}\n")).unwrap();
}

#[test]
fn mode1_runs_copies_and_counts_false_success() {
    let tmp = Tmp(std::env::temp_dir().join(format!("teach-bench-test-{}", std::process::id())));
    let src = tmp.0.join("skills");
    skill(&src, "good", 0);
    skill(&src, "liar", 1);
    let before = fs::read(src.join("good").join("skill.yaml")).unwrap();
    let desktop = Arc::new(FakeDesktop::default());
    let factory: RunEnvFactory = Arc::new(move |_| {
        let (_tx, rx) = mpsc::channel();
        Ok(RunEnv {
            desktop: Box::new((*desktop).clone()),
            gate: desktop.shared_gate(),
            signals: rx,
            clock: Box::new(SystemClock),
            keep: Box::new(()),
        })
    });
    let lock = format!("Local\\teach-bench-test-{}", std::process::id());
    let rows = bench::mode1(&src, &tmp.0.join("data"), Some(factory), &lock).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].passed(), "{rows:?}");
    assert!(rows[1].false_success());
    assert!(!bench::passes_mode1(&rows));
    assert!(bench::table(&rows).contains("1/2 passed · 1 false success"));
    assert_eq!(fs::read(src.join("good").join("skill.yaml")).unwrap(), before);
}
