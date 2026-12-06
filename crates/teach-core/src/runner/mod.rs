//! Chạy skill theo bậc thang FR-018 (nấc 0, 1, 3, 5; nấc 2/4 cần model — US4). Log: contracts/storage-files.md `run.jsonl`.
pub mod candidates;
pub mod check;
pub mod resolve;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::engine::{Choice, PromptKind, PromptOutcome};
use crate::platform::Desktop;
use crate::platform::input::{Dispatch, MouseButton, Op};
use crate::platform::keys::Combo;
use crate::platform::uia::{self, ElementInfo, UiaError};
use crate::platform::window::{FindResult, WindowInfo};
use crate::skill::{self, Action, Placeholder, Skill, Step};
use crate::store::{Budget, Store};

use resolve::{Resolve, Resolved};

pub const LAUNCH_WAIT: Duration = Duration::from_secs(30);
pub const STABLE_FOR: Duration = Duration::from_millis(300);
pub const STABLE_MAX: Duration = Duration::from_secs(5);
pub const POLL: Duration = Duration::from_millis(50);
const LOCK_POLL: Duration = Duration::from_millis(250);
const WHEEL_DELTA: i32 = 120;

pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    fn sleep(&self, d: Duration);
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interrupt {
    UserTouch,
    InputGap,
    GuardLost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReason {
    User,
    EmergencyStop,
}

impl CancelReason {
    pub fn code(self) -> &'static str {
        match self {
            CancelReason::User => "user",
            CancelReason::EmergencyStop => "emergency_stop",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailReason {
    TimeBudget,
    ModelBudget,
    ApprovalTimeout,
    StuckTimeout,
    Rejected,
    LaunchFailed,
    NoResponder,
    DiskFull,
    InputGuardLost,
}

impl FailReason {
    pub fn code(self) -> &'static str {
        match self {
            FailReason::TimeBudget => "time_budget",
            FailReason::ModelBudget => "model_budget",
            FailReason::ApprovalTimeout => "approval_timeout",
            FailReason::StuckTimeout => "stuck_timeout",
            FailReason::Rejected => "rejected",
            FailReason::LaunchFailed => "launch_failed",
            FailReason::NoResponder => "no_responder",
            FailReason::DiskFull => "disk_full",
            FailReason::InputGuardLost => "input_guard_lost",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    Failed(FailReason),
    Cancelled(CancelReason),
}

impl Outcome {
    pub fn status(self) -> &'static str {
        match self {
            Outcome::Succeeded => "succeeded",
            Outcome::Failed(_) => "failed",
            Outcome::Cancelled(_) => "cancelled",
        }
    }
    pub fn reason(self) -> Option<&'static str> {
        match self {
            Outcome::Succeeded => None,
            Outcome::Failed(r) => Some(r.code()),
            Outcome::Cancelled(r) => Some(r.code()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseReason {
    UserInput,
    Approval,
    Stuck,
    MissingSecret,
}

impl PauseReason {
    fn of(kind: PromptKind) -> PauseReason {
        match kind {
            PromptKind::Approval => PauseReason::Approval,
            PromptKind::MissingSecret => PauseReason::MissingSecret,
            PromptKind::UserInput => PauseReason::UserInput,
            _ => PauseReason::Stuck,
        }
    }
    pub fn code(self) -> &'static str {
        match self {
            PauseReason::UserInput => "user_input",
            PauseReason::Approval => "approval",
            PauseReason::Stuck => "stuck",
            PauseReason::MissingSecret => "missing_secret",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunState {
    Running,
    Paused(PauseReason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    pub state: RunState,
    pub step: Option<u32>,
    pub rung: u8,
    pub model_calls: u32,
    pub active: Duration,
    /// Lệnh vừa gửi gần nhất của bước (để nêu `late_effect_possible` khi dừng khẩn cấp).
    pub op: Option<&'static str>,
}

/// Mọi thứ runner cần từ bên ngoài desktop: prompt, bí mật, tín hiệu hook, sự kiện.
pub trait Host {
    /// Prompt thuộc lần chạy; engine gắn hạn chót và chủ sở hữu.
    fn ask(&self, kind: PromptKind, context: Value) -> PromptOutcome;
    fn secret(&self, key: &str) -> Result<Option<String>, String>;
    /// Lấy và xoá tín hiệu đang chờ (người dùng chạm, khoảng hở, mất hook).
    fn take_interrupt(&self) -> Option<Interrupt>;
    /// Màn hình bảo mật (UAC) đang hiện.
    fn secure_desktop(&self) -> bool;
    /// Lý do khi cổng bị dừng: `stop_run` → `User`, phím tắt → `EmergencyStop`.
    fn stop_reason(&self) -> CancelReason;
    fn log(&self, line: &Value);
    fn progress(&self, p: &Progress);
}

pub struct Plan<'a> {
    pub run_id: &'a str,
    pub skill_name: &'a str,
    pub skill: &'a Skill,
    /// `manual` | `trial` | `schedule:<id>`
    pub trigger: &'a str,
    pub inputs: &'a HashMap<String, String>,
    pub budget: &'a Budget,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub verified: u32,
    pub executed_unverified: u32,
    pub confirmed_by_user: u32,
    pub skipped: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Finished {
    pub outcome: Outcome,
    pub counts: Counts,
    pub model_calls: u32,
    pub active: Duration,
    /// Lệnh còn dở lúc dừng khẩn cấp (FR-022): `click`, `type`…
    pub late_effects: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepResult {
    Verified,
    ExecutedUnverified,
    ConfirmedByUser,
    Skipped,
}

impl StepResult {
    fn code(self) -> &'static str {
        match self {
            StepResult::Verified => "verified",
            StepResult::ExecutedUnverified => "executed_unverified",
            StepResult::ConfirmedByUser => "confirmed_by_user",
            StepResult::Skipped => "skipped",
        }
    }
}

enum End {
    Failed(FailReason),
    Cancelled(CancelReason),
}

type Flow<T> = Result<T, End>;

#[derive(Default)]
struct Record {
    rung: u8,
    selector: Option<String>,
    dispatch: Option<&'static str>,
    attempts: u32,
    pre1: Vec<Option<bool>>,
    pre2: Option<Vec<Option<bool>>>,
    reason: Option<&'static str>,
}

enum Attempt {
    Sent,
    NotSent(&'static str),
    Unresponsive,
}

/// Bối cảnh của nấc 5: dùng khi người dùng chọn Tiếp tục (FR-024).
struct Stuck<'s> {
    step: &'s Step,
    window: Option<&'s WindowInfo>,
    reason: &'static str,
    accept_any: bool,
}

struct Runner<'a> {
    d: &'a dyn Desktop,
    host: &'a dyn Host,
    clock: &'a dyn Clock,
    store: &'a Store,
    plan: &'a Plan<'a>,
    log_path: PathBuf,
    dir: PathBuf,
    started: Instant,
    paused: Duration,
    secret_sent: bool,
    counts: Counts,
    step: Option<u32>,
    op: Option<&'static str>,
    window: Option<isize>,
}

pub fn run(d: &dyn Desktop, store: &Store, host: &dyn Host, clock: &dyn Clock, plan: &Plan) -> Finished {
    let dir = store.run_dir(plan.skill_name, plan.run_id);
    let mut r = Runner {
        d,
        host,
        clock,
        store,
        plan,
        log_path: dir.join("run.jsonl"),
        dir,
        started: clock.now(),
        paused: Duration::ZERO,
        secret_sent: false,
        counts: Counts::default(),
        step: None,
        op: None,
        window: None,
    };
    let b = plan.budget;
    r.log(json!({
        "type": "header", "run": plan.run_id, "skill": plan.skill_name, "trigger": plan.trigger,
        "skill_fingerprint": plan.skill.exec_fingerprint(), "inputs": plan.inputs,
        "budget": {"max_minutes": b.max_minutes, "max_model_calls": b.max_model_calls,
                   "max_repairs_per_step": b.max_repairs_per_step, "max_step_minutes": b.max_step_minutes},
        "app_version": env!("CARGO_PKG_VERSION"), "prompt_version": crate::model::prompt::PROMPT_VERSION,
    }));
    let outcome = match r.all_steps() {
        Ok(()) => Outcome::Succeeded,
        Err(End::Failed(f)) => Outcome::Failed(f),
        Err(End::Cancelled(c)) => Outcome::Cancelled(c),
    };
    let mut late_effects = Vec::new();
    if matches!(outcome, Outcome::Cancelled(_)) && d.gate().late_effect_possible() {
        let op = r.op.unwrap_or("unknown");
        late_effects.push(op.to_owned());
        r.log(json!({"type": "late_effect_possible", "step": r.step, "op": op}));
    }
    let c = r.counts;
    let active = r.active();
    r.log(json!({
        "type": "result", "status": outcome.status(), "reason": outcome.reason(), "model_calls": 0,
        "ms": active.as_millis() as u64,
        "steps": {"verified": c.verified, "executed_unverified": c.executed_unverified,
                  "confirmed_by_user": c.confirmed_by_user, "skipped": c.skipped},
    }));
    Finished { outcome, counts: c, model_calls: 0, active, late_effects }
}

fn secret_keys(step: &Step) -> Vec<String> {
    let Some(text) = &step.text else { return Vec::new() };
    skill::placeholders(text)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| match p {
            Placeholder::Secret(k) => Some(k.to_owned()),
            Placeholder::Input(_) => None,
        })
        .collect()
}

fn needs_target(a: Action) -> bool {
    matches!(a, Action::Click | Action::Type | Action::Scroll)
}

fn action_code(a: Action) -> &'static str {
    match a {
        Action::Click => "click",
        Action::Type => "type",
        Action::Hotkey => "hotkey",
        Action::Scroll => "scroll",
        Action::Wait => "wait",
        Action::Launch => "launch",
    }
}

impl Runner<'_> {
    fn active(&self) -> Duration {
        self.clock.now().saturating_duration_since(self.started).saturating_sub(self.paused)
    }

    fn log(&self, line: Value) {
        // ponytail: lỗi ghi log không làm hỏng lần chạy; dung lượng đã kiểm trước mỗi bước (FR-052).
        _ = self.store.append_jsonl(&self.log_path, &line);
        self.host.log(&line);
    }

    fn progress(&self, state: RunState, rung: u8) {
        self.host.progress(&Progress {
            state,
            step: self.step,
            rung,
            model_calls: 0,
            active: self.active(),
            op: self.op,
        });
    }

    fn stopped(&self) -> Flow<()> {
        if self.d.gate().is_stopped() { Err(End::Cancelled(self.host.stop_reason())) } else { Ok(()) }
    }

    fn tick(&self) -> Flow<()> {
        self.stopped()?;
        if self.active() > minutes(self.plan.budget.max_minutes) {
            return Err(End::Failed(FailReason::TimeBudget));
        }
        Ok(())
    }

    fn sleep(&self, total: Duration) -> Flow<()> {
        let until = self.clock.now() + total;
        loop {
            self.tick()?;
            let now = self.clock.now();
            if now >= until {
                return Ok(());
            }
            self.clock.sleep(POLL.min(until - now));
        }
    }

    fn all_steps(&mut self) -> Flow<()> {
        for step in &self.plan.skill.steps {
            self.step = Some(step.id);
            self.op = None;
            self.window = None;
            self.tick()?;
            if !self.store.free_space_ok() {
                return Err(End::Failed(FailReason::DiskFull));
            }
            self.progress(RunState::Running, 0);
            let started = self.clock.now();
            let mut rec = Record::default();
            let result = match self.step(step, &mut rec) {
                Ok(r) => r,
                Err(end) => {
                    let why = match &end {
                        End::Failed(f) => f.code(),
                        End::Cancelled(c) => c.code(),
                    };
                    self.log(json!({
                        "type": "step", "step": step.id, "rung": rec.rung, "selector": rec.selector, "dispatch": rec.dispatch,
                        "attempts": rec.attempts,
                        "pre_expect": {"before_rung1": rec.pre1, "before_dispatch": rec.pre2},
                        "result": "failed", "reason": why,
                        "ms": self.clock.now().saturating_duration_since(started).as_millis() as u64,
                    }));
                    return Err(end);
                }
            };
            match result {
                StepResult::Verified => self.counts.verified += 1,
                StepResult::ExecutedUnverified => self.counts.executed_unverified += 1,
                StepResult::ConfirmedByUser => self.counts.confirmed_by_user += 1,
                StepResult::Skipped => self.counts.skipped += 1,
            }
            let mut line = json!({
                "type": "step", "step": step.id, "rung": rec.rung, "selector": rec.selector, "dispatch": rec.dispatch,
                "attempts": rec.attempts,
                "pre_expect": {"before_rung1": rec.pre1, "before_dispatch": rec.pre2},
                "result": result.code(), "reason": rec.reason,
                "ms": self.clock.now().saturating_duration_since(started).as_millis() as u64,
            });
            match self.step_shot(step) {
                Some(name) => line["shot"] = json!(name),
                None if self.secret_sent => line["shot_omitted"] = json!("secret"),
                None => {}
            }
            self.log(line);
        }
        Ok(())
    }

    /// Ảnh sau bước; không bao giờ chụp từ lần gửi bí mật đầu tiên tới hết lần chạy (FR-016).
    fn step_shot(&self, step: &Step) -> Option<String> {
        self.shot(&format!("s{:02}.png", step.id))
    }

    /// Chỉ chụp cửa sổ đích của bước (không chụp cửa sổ khác đang ở trước).
    fn shot(&self, name: &str) -> Option<String> {
        if self.secret_sent {
            return None;
        }
        let hwnd = self.window?;
        fs::create_dir_all(&self.dir).ok()?;
        self.d.capture(hwnd, &[], &self.dir.join(name)).ok().map(|_| name.to_owned())
    }

    fn ask(&mut self, kind: PromptKind, context: Value) -> Flow<Choice> {
        let reason = PauseReason::of(kind);
        self.log(json!({"type": "pause", "step": self.step, "reason": reason.code()}));
        self.progress(RunState::Paused(reason), 5);
        let t = self.clock.now();
        let outcome = self.host.ask(kind, context);
        self.paused += self.clock.now().saturating_duration_since(t);
        self.stopped()?;
        let choice = match outcome {
            PromptOutcome::Answered(c) => c,
            PromptOutcome::Closed(_) => return Err(End::Cancelled(self.host.stop_reason())),
            PromptOutcome::Expired | PromptOutcome::NoResponder => {
                return Err(End::Failed(crate::engine::fail_reason(kind, outcome).unwrap_or(FailReason::NoResponder)));
            }
        };
        self.discard_touches()?;
        self.log(json!({"type": "resume", "step": self.step, "by": "user", "decision": choice.code()}));
        self.progress(RunState::Running, 0);
        if choice == Choice::Cancel {
            return Err(End::Cancelled(CancelReason::User));
        }
        Ok(choice)
    }

    /// Chạm/khoảng hở trong lúc chờ prompt là chính thao tác trả lời (bấm nút, gõ Enter): prompt đã bao trùm chúng.
    fn discard_touches(&self) -> Flow<()> {
        while let Some(i) = self.host.take_interrupt() {
            if i == Interrupt::GuardLost {
                return Err(End::Failed(FailReason::InputGuardLost));
            }
        }
        Ok(())
    }

    /// FR-022, FR-053: dừng, mất hook, người dùng chạm, khoá phiên/UAC. `true` khi đã tạm dừng (mọi phê duyệt
    /// trước đó hết hiệu lực — FR-021).
    fn interrupts(&mut self) -> Flow<bool> {
        self.stopped()?;
        let mut paused = false;
        if self.d.is_locked() || self.host.secure_desktop() {
            self.log(json!({"type": "pause", "step": self.step, "reason": "session_locked"}));
            self.progress(RunState::Paused(PauseReason::UserInput), 0);
            let t = self.clock.now();
            while self.d.is_locked() || self.host.secure_desktop() {
                self.stopped()?;
                self.clock.sleep(LOCK_POLL);
            }
            self.paused += self.clock.now().saturating_duration_since(t);
            self.log(json!({"type": "resume", "step": self.step, "by": "unlock"}));
            self.progress(RunState::Running, 0);
            paused = true;
        }
        while let Some(i) = self.host.take_interrupt() {
            let context = match i {
                Interrupt::GuardLost => return Err(End::Failed(FailReason::InputGuardLost)),
                Interrupt::UserTouch => "user_touch",
                Interrupt::InputGap => "input_gap",
            };
            self.ask(PromptKind::UserInput, json!({"reason": context, "step": self.step}))?;
            paused = true;
        }
        Ok(paused)
    }

    fn missing_secrets(&mut self, step: &Step) -> Flow<()> {
        for key in secret_keys(step) {
            while !matches!(self.host.secret(&key), Ok(Some(_))) {
                self.ask(PromptKind::MissingSecret, json!({"key": key, "step": step.id}))?;
            }
        }
        Ok(())
    }

    fn step(&mut self, step: &Step, rec: &mut Record) -> Flow<StepResult> {
        let inputs = self.plan.inputs;
        if let Some(c) = &step.skip_if {
            match check::eval(self.d, c, None, inputs) {
                Ok(Some(true)) => {
                    rec.reason = Some("skip_if");
                    return Ok(StepResult::Skipped);
                }
                Ok(_) => {}
                Err(_) => {
                    return self
                        .stuck(Stuck { step, window: None, reason: "target_unresponsive", accept_any: false }, rec);
                }
            }
        }
        self.missing_secrets(step)?;
        self.interrupts()?;

        let window = match (&step.window, step.action) {
            (Some(wm), Action::Launch) => return self.launch_step(step, wm, rec),
            (Some(wm), _) => match self.window(wm)? {
                Ok(w) => {
                    self.window = Some(w.hwnd);
                    Some(w)
                }
                Err(reason) => {
                    let accept_any = step.expect.is_empty();
                    return self.stuck(Stuck { step, window: None, reason, accept_any }, rec);
                }
            },
            (None, _) => None,
        };
        rec.pre1 = match check::eval_all(self.d, &step.expect, None, inputs) {
            Ok(v) => v,
            Err(_) => {
                return self.stuck(
                    Stuck { step, window: window.as_ref(), reason: "target_unresponsive", accept_any: false },
                    rec,
                );
            }
        };
        let verifiable = check::can_verify(&rec.pre1);
        let secret = !secret_keys(step).is_empty();
        let max_step = minutes(self.plan.budget.max_step_minutes);
        let step_started = self.active();
        let mut repairs = 0;
        loop {
            self.tick()?;
            let stuck = |reason, accept_any| Stuck { step, window: window.as_ref(), reason, accept_any };
            if self.active().saturating_sub(step_started) > max_step {
                return self.stuck(stuck("step_timeout", !verifiable), rec);
            }
            self.interrupts()?;
            rec.rung = 1;
            let resolved = match (&window, &step.target) {
                (Some(w), Some(target)) if needs_target(step.action) => {
                    match resolve::resolve(self.d, w, target, inputs, verifiable && !secret) {
                        Ok(Resolve::Found(r)) => Some(r),
                        Ok(Resolve::NotFound | Resolve::Ambiguous) => {
                            let reason = if secret {
                                "secret_step"
                            } else if step.expect.is_empty() {
                                "unverifiable_step"
                            } else if !verifiable {
                                "not_discriminating"
                            } else {
                                // ponytail: nấc 2 (model chọn phần tử) thuộc US4/T059; tới đó bước kiểm chứng được cũng dừng hỏi người dùng.
                                "repair_budget"
                            };
                            return self.stuck(stuck(reason, !verifiable), rec);
                        }
                        Err(_) => return self.stuck(stuck("target_unresponsive", !verifiable), rec),
                    }
                }
                _ => None,
            };
            rec.selector = resolved.as_ref().map(|r| r.selector.clone());
            rec.rung = 3;
            let pre2 =
                match check::eval_all(self.d, &step.expect, resolved.as_ref().and_then(|r| r.element.as_ref()), inputs)
                {
                    Ok(v) => v,
                    Err(_) => return self.stuck(stuck("target_unresponsive", !verifiable), rec),
                };
            let accept_any = !verifiable || check::all_true(&pre2);
            rec.pre2 = Some(pre2);
            if step.approval {
                let context = self.approval_context(step, window.as_ref(), resolved.as_ref());
                if self.ask(PromptKind::Approval, context)? == Choice::Reject {
                    return Err(End::Failed(FailReason::Rejected));
                }
            }
            if self.interrupts()? {
                continue;
            }
            rec.attempts += 1;
            match self.dispatch(step, window.as_ref(), resolved.as_ref())? {
                Attempt::Unresponsive => return self.stuck(stuck("target_unresponsive", accept_any), rec),
                Attempt::NotSent(why) => {
                    rec.dispatch = Some("not_sent");
                    rec.reason = Some(why);
                    if secret {
                        return self.stuck(stuck("focus_mismatch_secret", accept_any), rec);
                    }
                    if repairs < self.plan.budget.max_repairs_per_step {
                        repairs += 1;
                        if let Some(w) = &window {
                            _ = self.d.bring_to_foreground(w.hwnd);
                        }
                        continue;
                    }
                    return self.stuck(stuck("focus_mismatch", accept_any), rec);
                }
                Attempt::Sent => {
                    rec.dispatch = Some("sent");
                    rec.reason = None;
                    if secret {
                        self.secret_sent = true;
                    }
                }
            }
            let settle = window.as_ref().map(|w| w.hwnd).or_else(|| self.d.foreground().map(|w| w.hwnd));
            if let Some(hwnd) = settle
                && self.wait_stable(hwnd)?.is_err()
            {
                return self.stuck(stuck("target_unresponsive", accept_any), rec);
            }
            let post =
                match check::eval_all(self.d, &step.expect, resolved.as_ref().and_then(|r| r.element.as_ref()), inputs)
                {
                    Ok(v) => v,
                    Err(_) => return self.stuck(stuck("target_unresponsive", accept_any), rec),
                };
            if check::all_true(&post) {
                let pre2 = rec.pre2.as_deref().unwrap_or_default();
                return Ok(if check::had_false(pre2) { StepResult::Verified } else { StepResult::ExecutedUnverified });
            }
            let repeatable =
                matches!(step.action, Action::Scroll | Action::Wait) || (step.repeat_safe && !step.approval);
            let reason = if secret {
                "secret_step"
            } else if !verifiable {
                "not_discriminating"
            } else if !repeatable {
                "retry_unsafe"
            } else if repairs < self.plan.budget.max_repairs_per_step {
                repairs += 1;
                continue;
            } else {
                "repair_budget"
            };
            return self.stuck(stuck(reason, accept_any), rec);
        }
    }

    fn approval_context(&self, step: &Step, window: Option<&WindowInfo>, target: Option<&Resolved>) -> Value {
        let element = target.and_then(|r| r.info.as_ref()).map(|i| json!({"role": i.role, "name": i.name}));
        json!({
            "step": step.id, "intent": step.intent, "action": action_code(step.action), "keys": step.keys,
            "window": window.map(|w| json!({"process": w.process, "title": w.title})), "element": element,
        })
    }

    /// Nấc 0: tìm cửa sổ, mở ứng dụng khi chưa chạy, đưa lên trước. `Err` bên trong = lý do prompt `stuck`.
    fn window(&mut self, wm: &skill::WindowMatch) -> Flow<Result<WindowInfo, &'static str>> {
        let title = wm.title_contains.as_ref().map(|t| skill::substitute(t, self.plan.inputs));
        let w = match self.d.find_window(&wm.process, title.as_deref()) {
            FindResult::One(w) => w,
            // ponytail: nhiều cửa sổ khớp cần model chọn (nấc 2, US4); tới đó luôn hỏi người dùng.
            FindResult::Ambiguous(_) => return Ok(Err("window_ambiguous")),
            FindResult::NotFound => match &wm.process_path {
                Some(path) => {
                    self.set_op("launch");
                    if self.d.launch(path, &[]).is_err() {
                        self.stopped()?;
                        return Err(End::Failed(FailReason::LaunchFailed));
                    }
                    match self.wait_window(wm, title.as_deref())? {
                        Ok(w) => w,
                        Err(reason) => return Ok(Err(reason)),
                    }
                }
                None => return Ok(Err("window_not_found")),
            },
        };
        if self.d.is_elevated(w.hwnd) {
            return Ok(Err("target_elevated"));
        }
        self.set_op("activate");
        _ = self.d.bring_to_foreground(w.hwnd);
        self.stopped()?;
        Ok(Ok(w))
    }

    /// Chờ đúng một cửa sổ khớp sau khi mở ứng dụng. Hết hạn: không có cửa sổ → `launch_failed`; còn nhiều cửa sổ
    /// (ví dụ màn hình chờ + cửa sổ chính) → `Err("window_ambiguous")` để hỏi người dùng.
    fn wait_window(&self, wm: &skill::WindowMatch, title: Option<&str>) -> Flow<Result<WindowInfo, &'static str>> {
        let until = self.clock.now() + LAUNCH_WAIT;
        loop {
            self.tick()?;
            let found = self.d.find_window(&wm.process, title);
            if let FindResult::One(w) = found {
                return Ok(Ok(w));
            }
            if self.clock.now() >= until {
                return match found {
                    FindResult::Ambiguous(_) => Ok(Err("window_ambiguous")),
                    _ => Err(End::Failed(FailReason::LaunchFailed)),
                };
            }
            self.clock.sleep(POLL * 4);
        }
    }

    fn set_op(&mut self, op: &'static str) {
        self.op = Some(op);
        self.progress(RunState::Running, 0);
    }

    fn launch_step(&mut self, step: &Step, wm: &skill::WindowMatch, rec: &mut Record) -> Flow<StepResult> {
        let inputs = self.plan.inputs;
        rec.pre1 = check::eval_all(self.d, &step.expect, None, inputs).unwrap_or_default();
        rec.pre2 = Some(rec.pre1.clone());
        let launch = step.launch.as_ref().expect("validate: launch has launch");
        loop {
            if step.approval {
                let context = self.approval_context(step, None, None);
                if self.ask(PromptKind::Approval, context)? == Choice::Reject {
                    return Err(End::Failed(FailReason::Rejected));
                }
            }
            if !self.interrupts()? || !step.approval {
                break;
            }
        }
        self.set_op("launch");
        rec.rung = 3;
        rec.attempts = 1;
        if self.d.launch(&launch.path, &launch.args).is_err() {
            self.stopped()?;
            return Err(End::Failed(FailReason::LaunchFailed));
        }
        rec.dispatch = Some("sent");
        let title = wm.title_contains.as_ref().map(|t| skill::substitute(t, inputs));
        let w = match self.wait_window(wm, title.as_deref())? {
            Ok(w) => w,
            Err(reason) => {
                return self
                    .stuck(Stuck { step, window: None, reason, accept_any: !check::can_verify(&rec.pre1) }, rec);
            }
        };
        self.window = Some(w.hwnd);
        let accept_any = !check::can_verify(&rec.pre1);
        if self.wait_stable(w.hwnd)?.is_err() {
            return self.stuck(Stuck { step, window: Some(&w), reason: "target_unresponsive", accept_any }, rec);
        }
        match check::eval_all(self.d, &step.expect, None, inputs) {
            Ok(post) if check::all_true(&post) => {
                Ok(if check::had_false(&rec.pre1) { StepResult::Verified } else { StepResult::ExecutedUnverified })
            }
            Ok(_) => self.stuck(Stuck { step, window: Some(&w), reason: "retry_unsafe", accept_any }, rec),
            Err(_) => self.stuck(Stuck { step, window: Some(&w), reason: "target_unresponsive", accept_any }, rec),
        }
    }

    /// FR-049 rồi gửi qua `Gate`.
    fn dispatch(&mut self, step: &Step, window: Option<&WindowInfo>, target: Option<&Resolved>) -> Flow<Attempt> {
        self.set_op(action_code(step.action));
        if step.action == Action::Wait {
            self.sleep(Duration::from_millis(u64::from(step.wait_ms.unwrap_or(0))))?;
            return Ok(Attempt::Sent);
        }
        let Some(w) = window else { return Ok(Attempt::NotSent("focus_mismatch")) };
        let exact_window = target.is_none_or(|t| t.position_only);
        let fg_ok = self.d.foreground().is_some_and(|f| if exact_window { f.hwnd == w.hwnd } else { f.pid == w.pid });
        if !fg_ok {
            return Ok(Attempt::NotSent("focus_mismatch"));
        }
        let ops = match step.action {
            Action::Click | Action::Scroll => {
                let t = target.expect("click/scroll resolved a target");
                if !t.position_only {
                    match self.hit(t) {
                        Ok(true) => {}
                        Ok(false) => return Ok(Attempt::NotSent("occluded")),
                        Err(()) => return Ok(Attempt::Unresponsive),
                    }
                }
                let (x, y) = t.point;
                if step.action == Action::Click {
                    let click = Op::Click { x, y, button: MouseButton::Left };
                    if step.double { vec![click.clone(), click] } else { vec![click] }
                } else {
                    let dy = step.scroll.as_ref().map_or(0, |s| s.dy);
                    // ponytail: chỉ cuộn dọc (`dx` bỏ qua) — Op chưa có bánh xe ngang; thêm MOUSEEVENTF_HWHEEL khi có skill cần.
                    vec![Op::MouseMove { x, y }, Op::Scroll { delta: dy * WHEEL_DELTA }]
                }
            }
            Action::Type => {
                let t = target.expect("type resolved a target");
                if t.position_only && !secret_keys(step).is_empty() {
                    return Ok(Attempt::NotSent("wrong_focus"));
                }
                if !t.position_only {
                    match self.focused_is(t) {
                        Ok(true) => {}
                        Ok(false) => return Ok(Attempt::NotSent("wrong_focus")),
                        Err(()) => return Ok(Attempt::Unresponsive),
                    }
                }
                let text = skill::substitute(step.text.as_deref().unwrap_or(""), self.plan.inputs);
                match self.fill_secrets(&text) {
                    Some(t) => vec![Op::Text(t)],
                    None => return Ok(Attempt::NotSent("missing_secret")),
                }
            }
            Action::Hotkey => match step.keys.as_deref().and_then(Combo::parse) {
                Some(c) => {
                    let mut vks = c.mods.vks();
                    vks.push(c.vk);
                    vec![Op::Hotkey(vks)]
                }
                None => return Ok(Attempt::NotSent("bad_keys")),
            },
            Action::Wait | Action::Launch => unreachable!("handled above"),
        };
        for (i, op) in ops.iter().enumerate() {
            match self.d.send_input(op) {
                Dispatch::NotSent => return Err(End::Cancelled(self.host.stop_reason())),
                Dispatch::Sent(Err(b)) if i == 0 && b.sent == 0 => return Ok(Attempt::NotSent("blocked")),
                Dispatch::Sent(_) => {}
            }
        }
        Ok(Attempt::Sent)
    }

    fn hit(&self, t: &Resolved) -> Result<bool, ()> {
        let Some(target) = &t.info else { return Ok(false) };
        match self.d.element_at(t.point.0, t.point.1) {
            Ok(el) => match self.d.element_info(&el) {
                Ok(info) => Ok(resolve::same_or_within(target, &info)),
                Err(UiaError::TargetUnresponsive) => Err(()),
                Err(UiaError::Failed(_)) => Ok(false),
            },
            Err(UiaError::TargetUnresponsive) => Err(()),
            Err(UiaError::Failed(_)) => Ok(false),
        }
    }

    fn focused_is(&self, t: &Resolved) -> Result<bool, ()> {
        let Some(target) = &t.info else { return Ok(false) };
        match self.d.focused_element() {
            Ok(el) => match self.d.element_info(&el) {
                Ok(info) => Ok(resolve::same_or_within(target, &info)),
                Err(UiaError::TargetUnresponsive) => Err(()),
                Err(UiaError::Failed(_)) => Ok(false),
            },
            Err(UiaError::TargetUnresponsive) => Err(()),
            Err(UiaError::Failed(_)) => Ok(false),
        }
    }

    /// Đọc bí mật ngay trước khi gõ; giá trị chỉ sống trong chuỗi trả về.
    fn fill_secrets(&self, text: &str) -> Option<String> {
        let mut out = text.to_owned();
        for key in skill::placeholders(text).ok()?.into_iter().filter_map(|p| match p {
            Placeholder::Secret(k) => Some(k),
            Placeholder::Input(_) => None,
        }) {
            let value = self.host.secret(key).ok()??;
            out = out.replace(&format!("{{{{secret:{key}}}}}"), &value);
        }
        Some(out)
    }

    /// Cây phần tử + tiêu đề cửa sổ foreground không đổi trong 300 ms, tối đa 5 s. `Err(())` = ứng dụng không phản hồi.
    fn wait_stable(&self, fallback: isize) -> Flow<Result<(), ()>> {
        let read = || -> Result<Snapshot, UiaError> {
            let fg = self.d.foreground();
            let hwnd = fg.as_ref().map_or(fallback, |w| w.hwnd);
            let mut tree = Vec::new();
            for el in self.d.find_all(hwnd, &uia::Condition::default())? {
                let i: ElementInfo = self.d.element_info(&el)?;
                tree.push((i.role, i.name, i.automation_id));
            }
            tree.sort();
            Ok((hwnd, fg.map(|w| w.title).unwrap_or_default(), tree))
        };
        let started = self.clock.now();
        let Ok(mut last) = read() else { return Ok(Err(())) };
        let mut same_since = self.clock.now();
        loop {
            self.tick()?;
            let now = self.clock.now();
            if now.saturating_duration_since(same_since) >= STABLE_FOR
                || now.saturating_duration_since(started) >= STABLE_MAX
            {
                return Ok(Ok(()));
            }
            self.clock.sleep(POLL);
            match read() {
                Ok(cur) if cur != last => {
                    last = cur;
                    same_since = self.clock.now();
                }
                Ok(_) => {}
                Err(_) => return Ok(Err(())),
            }
        }
    }

    /// Nấc 5 (FR-024): hỏi tới khi người dùng Tiếp tục và `expect` đạt (hoặc bước không kiểm chứng được).
    fn stuck(&mut self, s: Stuck, rec: &mut Record) -> Flow<StepResult> {
        rec.rung = 5;
        rec.reason.get_or_insert(s.reason);
        let mut n = 0;
        loop {
            n += 1;
            let shot = self.shot(&format!("stuck-s{:02}-{n}.png", s.step.id));
            let context = json!({
                "reason": s.reason, "step": s.step.id, "intent": s.step.intent,
                "window": s.window.map(|w| json!({"process": w.process, "title": w.title})),
                "shot": shot.map(|n| self.dir.join(n)), "shot_omitted": self.secret_sent.then_some("secret"),
            });
            self.ask(PromptKind::Stuck, context)?;
            if s.accept_any || s.step.expect.is_empty() {
                return Ok(StepResult::ConfirmedByUser);
            }
            let target = self.retarget(s.step, s.window);
            let element = target.as_ref().and_then(|r| r.element.as_ref());
            if let Ok(post) = check::eval_all(self.d, &s.step.expect, element, self.plan.inputs)
                && check::all_true(&post)
            {
                return Ok(StepResult::ConfirmedByUser);
            }
        }
    }

    fn retarget(&self, step: &Step, window: Option<&WindowInfo>) -> Option<Resolved> {
        let (w, target) = (window?, step.target.as_ref()?);
        match resolve::resolve(self.d, w, target, self.plan.inputs, false) {
            Ok(Resolve::Found(r)) => Some(r),
            _ => None,
        }
    }
}

type Snapshot = (isize, String, Vec<(String, String, String)>);

fn minutes(m: u32) -> Duration {
    Duration::from_secs(u64::from(m) * 60)
}

/// Lần chạy chưa có dòng `result` (ứng dụng tắt giữa chừng) → thêm `result: interrupted`. Gọi khi đã giữ khoá worker
/// nên không có lần chạy nào đang diễn ra.
pub fn mark_interrupted(store: &Store) -> usize {
    let mut n = 0;
    let Ok(skills) = fs::read_dir(store.root().join("runs")) else { return 0 };
    for skill_dir in skills.filter_map(Result::ok) {
        let Ok(runs) = fs::read_dir(skill_dir.path()) else { continue };
        for run in runs.filter_map(Result::ok) {
            let log = run.path().join("run.jsonl");
            if needs_interrupted(&log)
                && store.append_jsonl(&log, &json!({"type": "result", "status": "interrupted"})).is_ok()
            {
                n += 1;
            }
        }
    }
    n
}

fn needs_interrupted(log: &Path) -> bool {
    let Ok(text) = fs::read_to_string(log) else { return false };
    let last = text.lines().rev().find(|l| !l.trim().is_empty());
    last.is_some_and(|l| serde_json::from_str::<Value>(l).map_or(true, |v| v["type"] != "result"))
}
