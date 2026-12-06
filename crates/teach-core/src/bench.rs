//! Bộ đo `teach bench` (SC-002, SC-005). Chế độ 1: model tắt, giao diện không đổi.
//! Mỗi skill chạy trên bản sao trong thư mục dữ liệu tạm; skill gốc không bao giờ bị sửa.
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Proc;
use std::time::Duration;

use crate::engine::{Command, Engine, Event, Reply, RunEnvFactory, Trigger};
use crate::runner::Outcome;
use crate::skill::Skill;
use crate::store::Store;

/// Mục tiêu p95 thời gian mỗi bước ở nấc 1 (chỉ là thông tin, không ảnh hưởng mã thoát).
pub const STEP_P95_TARGET_MS: u64 = 2000;
const RUN_TIMEOUT: Duration = Duration::from_secs(45 * 60);

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub skill: String,
    /// `succeeded` | `failed: <lý do>` | `cancelled: <lý do>` | `reset_failed` | `error: …`
    pub result: String,
    pub succeeded: bool,
    pub check_ok: bool,
    pub model_calls: u64,
    pub ms: u64,
    pub step_p95_ms: u64,
}

impl Row {
    pub fn passed(&self) -> bool {
        self.succeeded && self.check_ok
    }
    /// SC-005: lõi báo thành công nhưng `check.ps1` trượt.
    pub fn false_success(&self) -> bool {
        self.succeeded && !self.check_ok
    }
}

pub fn passes_mode1(rows: &[Row]) -> bool {
    !rows.is_empty() && rows.iter().all(|r| r.passed() && r.model_calls == 0)
}

fn powershell(script: &Path) -> bool {
    Proc::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(script)
        .current_dir(script.parent().unwrap_or(Path::new(".")))
        .status()
        .is_ok_and(|s| s.success())
}

fn p95(mut v: Vec<u64>) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[(v.len() * 95).div_ceil(100) - 1]
}

/// Thư mục con có `skill.yaml`, theo tên.
pub fn skill_dirs(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.join("skill.yaml").is_file())
        .collect();
    dirs.sort();
    Ok(dirs)
}

/// Chạy mọi skill trong `dir`: `reset.ps1` → chạy bản sao → `check.ps1`. `run_env`: `None` = desktop thật.
pub fn mode1(
    dir: &Path,
    data_root: &Path,
    run_env: Option<RunEnvFactory>,
    worker_lock: &str,
) -> Result<Vec<Row>, String> {
    let store = Store::open(data_root);
    let (engine, events) = match run_env {
        Some(f) => Engine::with_run_env(store, worker_lock, f),
        None => Engine::with_worker_lock(store, worker_lock),
    }
    .map_err(|e| e.message)?;
    let mut rows = Vec::new();
    for skill_dir in skill_dirs(dir)? {
        rows.push(one(&engine, &events, data_root, &skill_dir));
    }
    Ok(rows)
}

fn row(skill: &str, result: String) -> Row {
    Row { skill: skill.to_owned(), result, succeeded: false, check_ok: false, model_calls: 0, ms: 0, step_p95_ms: 0 }
}

fn one(engine: &Engine, events: &std::sync::mpsc::Receiver<Event>, data_root: &Path, skill_dir: &Path) -> Row {
    let label = skill_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let skill = match fs::read_to_string(skill_dir.join("skill.yaml"))
        .map_err(|e| e.to_string())
        .and_then(|t| Skill::from_yaml(&t))
    {
        Ok(s) => s,
        Err(e) => return row(&label, format!("error: {e}")),
    };
    let name = skill.name.clone();
    if !crate::store::valid_skill_name(&name) {
        return row(&label, format!("error: invalid skill name {name:?}"));
    }
    let store = Store::open(data_root);
    _ = fs::remove_dir_all(store.skill_dir(&name));
    if let Err(e) = store.create_skill(&name, &skill) {
        return row(&name, format!("error: {e:?}"));
    }
    let reset = skill_dir.join("reset.ps1");
    if reset.is_file() && !powershell(&reset) {
        return row(&name, "reset_failed".into());
    }
    let inputs: HashMap<String, String> = skill.inputs.iter().map(|i| (i.name.clone(), i.example.clone())).collect();
    let run_id = match engine.call(Command::StartRun { name: name.clone(), inputs, trigger: Trigger::Manual }) {
        Ok(Reply::Text(id)) => id,
        Ok(_) => return row(&name, "error: no run id".into()),
        Err(e) => return row(&name, format!("error: {}", e.message)),
    };
    let outcome = loop {
        match events.recv_timeout(RUN_TIMEOUT) {
            Ok(Event::Prompt(p)) => engine.no_responder(p.id),
            Ok(Event::RunFinished(f)) if f.run_id == run_id => break f.outcome,
            Ok(_) => {}
            Err(_) => return row(&name, "error: timeout".into()),
        }
    };
    while engine.activity().is_some() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let lines = match engine.call(Command::GetRunLog { name: name.clone(), run_id }) {
        Ok(Reply::RunLog(l)) => l,
        _ => Vec::new(),
    };
    let result_line = lines.iter().rev().find(|l| l["type"] == "result");
    let steps = lines.iter().filter(|l| l["type"] == "step" && l["rung"].as_u64().is_some_and(|r| r <= 3));
    let check = skill_dir.join("check.ps1");
    let check_ok = check.is_file() && powershell(&check);
    Row {
        skill: name,
        result: match outcome.reason() {
            Some(r) => format!("{}: {r}", outcome.status()),
            None => outcome.status().to_owned(),
        },
        succeeded: outcome == Outcome::Succeeded,
        check_ok,
        model_calls: result_line.and_then(|l| l["model_calls"].as_u64()).unwrap_or(0),
        ms: result_line.and_then(|l| l["ms"].as_u64()).unwrap_or(0),
        step_p95_ms: p95(steps.filter_map(|l| l["ms"].as_u64()).collect()),
    }
}

pub fn table(rows: &[Row]) -> String {
    let mut out =
        format!("{:<28} {:<28} {:<6} {:>5} {:>8} {:>8}\n", "skill", "result", "check", "model", "ms", "p95/step");
    for r in rows {
        let over = if r.step_p95_ms > STEP_P95_TARGET_MS { " >2s" } else { "" };
        let check = if r.check_ok { "ok" } else { "FAIL" };
        out += &format!(
            "{:<28} {:<28} {:<6} {:>5} {:>8} {:>8}{over}\n",
            r.skill, r.result, check, r.model_calls, r.ms, r.step_p95_ms
        );
    }
    let passed = rows.iter().filter(|r| r.passed()).count();
    let false_ok = rows.iter().filter(|r| r.false_success()).count();
    out += &format!("{passed}/{} passed · {false_ok} false success\n", rows.len());
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn p95_picks_rank() {
        assert_eq!(super::p95(vec![]), 0);
        assert_eq!(super::p95((1..=100).collect()), 95);
        assert_eq!(super::p95(vec![5]), 5);
    }
}
