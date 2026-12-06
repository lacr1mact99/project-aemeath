//! Bề mặt điều khiển (contracts/control-surface.md): `Engine::call(Command) -> Reply`, sự kiện qua `Receiver<Event>`.
use crate::compiler::{self, CompileError};
use crate::eval::{self, Report};
use crate::i18n::{self, ErrorCode, Msg};
use crate::model::{Client, ModelError, Purpose};
use crate::platform::Desktop;
use crate::platform::hooks::{self, Hooks, Signal};
use crate::platform::input::Gate;
use crate::platform::keys::Combo;
use crate::platform::{SystemDesktop, window};
use crate::recorder::{self, Note, PauseReason, Warning};
use crate::runner::{self, CancelReason, Clock, Interrupt, Outcome, Progress};
use crate::secrets::{self, Account};
use crate::skill::{self, FieldError, Skill, Status};
use crate::store::{Settings, Store, StoreError};
use crate::trace::{Screen, StopReason};
use chrono::{DateTime, Local, TimeDelta};
use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread;
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::core::PCWSTR;

/// Khoá liên tiến trình dùng chung cho ghi và chạy trong một phiên người dùng (FR-025).
pub const WORKER_LOCK: &str = "Local\\teach-core-worker";

/// Giá trị bí mật đi vào lõi; `Debug` không in giá trị.
pub struct Secret(pub String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

#[derive(Debug)]
pub enum Command {
    ListSkills,
    GetSkill {
        name: String,
    },
    SaveSkill {
        name: String,
        skill: Box<Skill>,
        revision: String,
    },
    AnswerPrompt {
        id: PromptId,
        choice: Choice,
    },
    SetSecret {
        key: String,
        value: Secret,
    },
    DeleteSecret {
        key: String,
    },
    SecretExists {
        key: String,
    },
    GetSettings,
    SaveSettings(Box<Settings>),
    SetApiKey(Secret),
    ApiKeySet,
    DataNotice,
    AcceptDataNotice,
    TestConnection,
    /// Đổi thư mục dữ liệu (FR-038); có hiệu lực ở lần mở lõi sau.
    SetDataDir {
        path: PathBuf,
    },
    /// Chạy bộ câu hỏi mẫu trên luồng worker; tiến độ qua `eval_progress` / `eval_done`.
    RunEval,
    /// FR-001: `goal` bắt buộc, ≤ 500 ký tự; `busy` khi đang ghi/chạy ở bất kỳ tiến trình nào trong phiên.
    StartRecording {
        goal: String,
    },
    PauseRecording,
    ResumeRecording,
    /// Dừng (nếu còn ghi), chờ biên dịch: `Reply::Text(tên skill)` hoặc `Reply::NoSteps`.
    StopRecording,
    /// FR-054: xoá thư mục trace gốc của skill, đặt `source_trace: null`, không đổi `status`.
    DeleteTrace {
        name: String,
    },
    /// `Reply::Text(run_id)`; thiếu input → `invalid` (mỗi input thiếu một `FieldError` `inputs.<tên>`).
    StartRun {
        name: String,
        inputs: HashMap<String, String>,
        trigger: Trigger,
    },
    /// Huỷ lần chạy đang diễn ra: `cancelled(user)`.
    StopRun,
    ListRuns {
        name: String,
    },
    GetRunLog {
        name: String,
        run_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trigger {
    Manual,
    Trial,
    Schedule(String),
}

impl Trigger {
    pub fn code(&self) -> String {
        match self {
            Trigger::Manual => "manual".into(),
            Trigger::Trial => "trial".into(),
            Trigger::Schedule(id) => format!("schedule:{id}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RunSummary {
    pub id: String,
    pub trigger: String,
    /// `None` khi chưa có dòng `result` (đang chạy).
    pub status: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStatus {
    Running,
    Paused(runner::PauseReason),
    Stopping,
    Finished(Outcome),
}

#[derive(Clone, Debug, PartialEq)]
pub struct RunState {
    pub run_id: String,
    pub skill: String,
    pub status: RunStatus,
    pub step: Option<u32>,
    pub rung: u8,
    pub model_calls: u32,
    pub max_model_calls: u32,
    pub active_ms: u64,
    pub max_minutes: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RunFinished {
    pub run_id: String,
    pub skill: String,
    pub outcome: Outcome,
    pub trial: bool,
    pub pending_patches: usize,
    pub late_effects: Vec<String>,
}

/// Desktop + tín hiệu hook cho một lần chạy; tạo trên luồng worker. `gate` phải là cổng của `desktop`.
pub struct RunEnv {
    pub desktop: Box<dyn Desktop>,
    pub gate: Arc<Gate>,
    pub signals: Receiver<Signal>,
    pub clock: Box<dyn Clock>,
    /// Giữ sống tới hết lần chạy (hook).
    pub keep: Box<dyn Any>,
}

pub type RunEnvFactory = Arc<dyn Fn(&Settings) -> Result<RunEnv, String> + Send + Sync>;

fn system_run_env(settings: &Settings) -> Result<RunEnv, String> {
    let gate = Arc::new(Gate::system());
    let desktop = SystemDesktop::new(Arc::clone(&gate)).map_err(|e| e.to_string())?;
    let h = &settings.hotkeys;
    let (hooks, signals) =
        Hooks::start(Arc::clone(&gate), hooks::bindings_from(&h.emergency_stop, &h.record_pause, &h.record_stop))
            .map_err(|e| format!("hooks: {e:?}"))?;
    hooks.set_watching(true);
    Ok(RunEnv {
        desktop: Box::new(desktop),
        gate,
        signals,
        clock: Box::new(runner::SystemClock),
        keep: Box::new(hooks),
    })
}

#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    Done,
    Bool(bool),
    Skills(Vec<SkillSummary>),
    Skill { skill: Box<Skill>, revision: String },
    Saved { revision: String, status_changed: bool },
    Settings(Box<Settings>),
    Text(String),
    NoSteps,
    Runs(Vec<RunSummary>),
    RunLog(Vec<serde_json::Value>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    /// `None`: `skill.yaml` không đọc hoặc không hợp lệ.
    pub status: Option<Status>,
    pub steps: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineError {
    pub code: ErrorCode,
    pub message: String,
    pub fields: Vec<FieldError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Activity {
    Recording,
    Running { run_id: String },
    Evaluating,
    TestingConnection,
}

pub type PromptId = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Approval,
    Stuck,
    UserInput,
    MissingSecret,
    ScheduleAsk,
    TraceCleanup,
}

impl PromptKind {
    /// Mã lựa chọn hợp lệ, cùng dạng `Choice::code`.
    pub fn choices(self) -> &'static [&'static str] {
        match self {
            PromptKind::Approval => &["approve", "reject"],
            PromptKind::Stuck | PromptKind::UserInput | PromptKind::MissingSecret => &["continue", "cancel"],
            PromptKind::ScheduleAsk => &["run_now", "postpone", "skip"],
            PromptKind::TraceCleanup => &["delete", "keep"],
        }
    }

    pub fn allows(self, c: Choice) -> bool {
        self.choices().contains(&c.code()) && c != Choice::Postpone(0)
    }

    pub fn code(self) -> &'static str {
        match self {
            PromptKind::Approval => "approval",
            PromptKind::Stuck => "stuck",
            PromptKind::UserInput => "user_input",
            PromptKind::MissingSecret => "missing_secret",
            PromptKind::ScheduleAsk => "schedule_ask",
            PromptKind::TraceCleanup => "trace_cleanup",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Approve,
    Reject,
    Continue,
    Cancel,
    RunNow,
    /// Số phút, ≥ 1.
    Postpone(u32),
    Skip,
    Delete,
    Keep,
}

impl Choice {
    pub fn code(self) -> &'static str {
        match self {
            Choice::Approve => "approve",
            Choice::Reject => "reject",
            Choice::Continue => "continue",
            Choice::Cancel => "cancel",
            Choice::RunNow => "run_now",
            Choice::Postpone(_) => "postpone",
            Choice::Skip => "skip",
            Choice::Delete => "delete",
            Choice::Keep => "keep",
        }
    }

    /// `approve`, `postpone 15`, `postpone(15)`…
    pub fn parse(s: &str) -> Option<Choice> {
        let s = s.trim();
        if let Some(rest) = s.strip_prefix("postpone") {
            let n = rest.trim().trim_start_matches('(').trim_end_matches(')').trim();
            return n.parse().ok().filter(|m| *m >= 1).map(Choice::Postpone);
        }
        [
            Choice::Approve,
            Choice::Reject,
            Choice::Continue,
            Choice::Cancel,
            Choice::RunNow,
            Choice::Skip,
            Choice::Delete,
            Choice::Keep,
        ]
        .into_iter()
        .find(|c| c.code() == s)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UserPrompt {
    pub id: PromptId,
    pub kind: PromptKind,
    pub context: serde_json::Value,
    pub choices: &'static [&'static str],
    pub deadline: Option<DateTime<Local>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    Answered,
    Expired,
    Superseded,
    RunEnded,
    Invalidated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptOutcome {
    Answered(Choice),
    Expired,
    NoResponder,
    Closed(CloseReason),
}

pub use crate::runner::FailReason;

/// FR-050: prompt không có câu trả lời không bao giờ thành đồng ý. Trả lý do thất bại của lần chạy sở hữu prompt;
/// `None` khi lần chạy không thất bại vì prompt này (đã trả lời, đã đóng vì lý do khác, hoặc prompt không thuộc lần chạy:
/// `trace_cleanup` → giữ, `schedule_ask` → không chạy).
pub fn fail_reason(kind: PromptKind, outcome: PromptOutcome) -> Option<FailReason> {
    let owned_by_run = !matches!(kind, PromptKind::ScheduleAsk | PromptKind::TraceCleanup);
    match outcome {
        _ if !owned_by_run => None,
        PromptOutcome::NoResponder => Some(FailReason::NoResponder),
        PromptOutcome::Expired if kind == PromptKind::Approval => Some(FailReason::ApprovalTimeout),
        PromptOutcome::Expired => Some(FailReason::StuckTimeout),
        PromptOutcome::Answered(_) | PromptOutcome::Closed(_) => None,
    }
}

/// Hạn chót của prompt thuộc lần chạy (FR-024, FR-044).
pub fn run_prompt_timeout(settings: &Settings, scheduled: bool) -> Duration {
    let minutes = if scheduled {
        settings.schedule.approval_timeout_minutes
    } else {
        settings.budget.manual_prompt_timeout_minutes
    };
    Duration::from_secs(u64::from(minutes) * 60)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Prompt(UserPrompt),
    PromptClosed { id: PromptId, reason: CloseReason },
    EvalProgress { done: usize, total: usize },
    EvalDone(Result<Box<Report>, EngineError>),
    ConnectionTested(Result<(), EngineError>),
    RecordingState { state: RecordingState, recorded_ms: u64 },
    RecordingWarning { kind: Warning, t_ms: u64 },
    RunState(RunState),
    RunLog { run_id: String, line: serde_json::Value },
    RunFinished(RunFinished),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingState {
    Recording,
    Paused(PauseReason),
    Stopped(StopReason),
}

pub const MAX_GOAL_CHARS: usize = 500;

type RecordingResult = Result<Option<String>, EngineError>;

struct RecordingCtl {
    tx: Sender<recorder::Msg>,
    done: Receiver<RecordingResult>,
}

struct OpenPrompt {
    kind: PromptKind,
    owner: Option<String>,
    reply: Sender<PromptOutcome>,
}

#[derive(Default)]
struct Prompts {
    last_id: PromptId,
    open: HashMap<PromptId, OpenPrompt>,
}

struct Inner {
    store: Store,
    worker_lock: Vec<u16>,
    settings: RwLock<Settings>,
    events: Sender<Event>,
    prompts: Mutex<Prompts>,
    activity: Mutex<Option<Activity>>,
    recording: Mutex<Option<RecordingCtl>>,
    run_env: RunEnvFactory,
    current_run: Mutex<Option<Arc<LiveRun>>>,
}

/// Trạng thái dùng chung giữa worker, luồng tín hiệu hook và luồng gọi `stop_run`.
struct LiveRun {
    run_id: String,
    skill: String,
    trial: bool,
    scheduled: bool,
    budget: crate::store::Budget,
    gate: Arc<Gate>,
    finished: AtomicBool,
    user_stop: AtomicBool,
    secure: AtomicBool,
    pending: Mutex<VecDeque<Interrupt>>,
    progress: Mutex<Progress>,
}

impl LiveRun {
    fn state(&self, status: RunStatus) -> RunState {
        let p = lock(&self.progress);
        RunState {
            run_id: self.run_id.clone(),
            skill: self.skill.clone(),
            status,
            step: p.step,
            rung: p.rung,
            model_calls: p.model_calls,
            max_model_calls: self.budget.max_model_calls,
            active_ms: p.active.as_millis() as u64,
            max_minutes: self.budget.max_minutes,
        }
    }
}

struct RunHost<'a> {
    engine: &'a Engine,
    live: &'a LiveRun,
}

impl runner::Host for RunHost<'_> {
    fn ask(&self, kind: PromptKind, context: serde_json::Value) -> PromptOutcome {
        let timeout = run_prompt_timeout(&self.engine.settings(), self.live.scheduled);
        self.engine.ask(kind, context, Some(&self.live.run_id), Some(timeout))
    }
    fn secret(&self, key: &str) -> Result<Option<String>, String> {
        secrets::get(Account::Secret(key)).map_err(|e| e.0)
    }
    fn take_interrupt(&self) -> Option<Interrupt> {
        let mut q = lock(&self.live.pending);
        match q.iter().position(|i| *i == Interrupt::GuardLost) {
            Some(i) => q.remove(i),
            None => q.pop_front(),
        }
    }
    fn secure_desktop(&self) -> bool {
        self.live.secure.load(Ordering::SeqCst)
    }
    fn stop_reason(&self) -> CancelReason {
        if self.live.user_stop.load(Ordering::SeqCst) { CancelReason::User } else { CancelReason::EmergencyStop }
    }
    fn log(&self, line: &serde_json::Value) {
        if !self.live.finished.load(Ordering::SeqCst) {
            self.engine.emit(Event::RunLog { run_id: self.live.run_id.clone(), line: line.clone() });
        }
    }
    fn progress(&self, p: &Progress) {
        *lock(&self.live.progress) = p.clone();
        if !self.live.finished.load(Ordering::SeqCst) {
            let status = match p.state {
                runner::RunState::Running => RunStatus::Running,
                runner::RunState::Paused(r) => RunStatus::Paused(r),
            };
            self.engine.emit(Event::RunState(self.live.state(status)));
        }
    }
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct WorkerLock(HANDLE);

impl WorkerLock {
    fn try_acquire(name: &[u16]) -> Result<Option<WorkerLock>, String> {
        // SAFETY: `name` kết thúc bằng NUL và sống qua lời gọi.
        let h = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }.map_err(|e| e.to_string())?;
        // SAFETY: `h` là handle mutex hợp lệ vừa tạo.
        let r = unsafe { WaitForSingleObject(h, 0) };
        if r == WAIT_OBJECT_0 || r == WAIT_ABANDONED {
            Ok(Some(WorkerLock(h)))
        } else {
            // SAFETY: đóng handle ta vừa mở.
            unsafe { _ = CloseHandle(h) };
            Ok(None)
        }
    }
}

impl Drop for WorkerLock {
    fn drop(&mut self) {
        // SAFETY: Windows mutex thuộc luồng đã chờ nó; `WorkerLock` chỉ sống trên luồng worker đó.
        unsafe {
            _ = ReleaseMutex(self.0);
            _ = CloseHandle(self.0);
        }
    }
}

struct ActivitySlot<'a> {
    engine: &'a Engine,
    lock: Option<WorkerLock>,
}

impl Drop for ActivitySlot<'_> {
    fn drop(&mut self) {
        drop(self.lock.take());
        *lock(&self.engine.inner.activity) = None;
    }
}

impl Engine {
    pub fn open(store: Store) -> Result<(Engine, Receiver<Event>), EngineError> {
        Engine::with_worker_lock(store, WORKER_LOCK)
    }

    /// Như `open` với tên khoá worker khác (test chạy song song không giành khoá thật).
    pub fn with_worker_lock(store: Store, worker_lock: &str) -> Result<(Engine, Receiver<Event>), EngineError> {
        Engine::with_run_env(store, worker_lock, Arc::new(system_run_env))
    }

    /// Như `with_worker_lock`, với desktop/hook do `run_env` tạo cho mỗi lần chạy (test dùng `FakeDesktop`).
    pub fn with_run_env(
        store: Store,
        worker_lock: &str,
        run_env: RunEnvFactory,
    ) -> Result<(Engine, Receiver<Event>), EngineError> {
        let settings = store.load_settings().map_err(|e| store_error(i18n::Lang::default_from_windows(), e))?;
        let (tx, rx) = mpsc::channel();
        let inner = Inner {
            store,
            worker_lock: worker_lock.encode_utf16().chain(Some(0)).collect(),
            settings: RwLock::new(settings),
            events: tx,
            prompts: Mutex::default(),
            activity: Mutex::new(None),
            recording: Mutex::new(None),
            run_env,
            current_run: Mutex::new(None),
        };
        Ok((Engine { inner: Arc::new(inner) }, rx))
    }

    pub fn settings(&self) -> Settings {
        self.inner.settings.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn lang(&self) -> i18n::Lang {
        self.inner.settings.read().unwrap_or_else(|e| e.into_inner()).language
    }

    fn error(&self, code: ErrorCode) -> EngineError {
        EngineError { code, message: i18n::text(self.lang(), &Msg::Error(code)), fields: Vec::new() }
    }

    fn invalid(&self, fields: Vec<FieldError>) -> EngineError {
        EngineError { fields, ..self.error(ErrorCode::Invalid) }
    }

    fn emit(&self, e: Event) {
        _ = self.inner.events.send(e);
    }

    pub fn call(&self, cmd: Command) -> Result<Reply, EngineError> {
        let st = &self.inner.store;
        let lang = self.lang();
        let se = |e| store_error(lang, e);
        match cmd {
            Command::ListSkills => self.list_skills().map(Reply::Skills).map_err(se),
            Command::GetSkill { name } => {
                let (skill, revision) = st.load_skill(&name).map_err(se)?;
                Ok(Reply::Skill { skill: Box::new(skill), revision })
            }
            Command::SaveSkill { name, skill, revision } => self.save_skill(&name, *skill, &revision),
            Command::AnswerPrompt { id, choice } => self.answer_prompt(id, choice).map(|()| Reply::Done),
            Command::SetSecret { key, value } => {
                self.check_secret_key(&key)?;
                self.check_non_empty("value", &value.0)?;
                secrets::set(Account::Secret(&key), &value.0).map_err(|e| self.secret_error(e))?;
                Ok(Reply::Done)
            }
            Command::DeleteSecret { key } => {
                self.check_secret_key(&key)?;
                secrets::delete(Account::Secret(&key)).map_err(|e| self.secret_error(e))?;
                Ok(Reply::Done)
            }
            Command::SecretExists { key } => {
                self.check_secret_key(&key)?;
                secrets::exists(Account::Secret(&key)).map(Reply::Bool).map_err(|e| self.secret_error(e))
            }
            Command::GetSettings => Ok(Reply::Settings(Box::new(self.settings()))),
            Command::SaveSettings(s) => self.save_settings(*s).map(|()| Reply::Done),
            Command::SetApiKey(value) => {
                self.check_non_empty("value", &value.0)?;
                secrets::set(Account::ModelApiKey, &value.0).map_err(|e| self.secret_error(e))?;
                Ok(Reply::Done)
            }
            Command::ApiKeySet => {
                secrets::exists(Account::ModelApiKey).map(Reply::Bool).map_err(|e| self.secret_error(e))
            }
            Command::DataNotice => {
                let s = self.settings();
                Ok(Reply::Text(i18n::data_notice(s.language, s.model.base_url.starts_with("http://"))))
            }
            Command::AcceptDataNotice => {
                let mut s = self.settings();
                if s.model.base_url.is_empty() || s.model.name.is_empty() {
                    return Err(self.model_error(ModelError::NotConfigured));
                }
                s.model.data_notice_accepted = true;
                self.store_settings(s).map(|()| Reply::Done)
            }
            Command::TestConnection => {
                let client = Client::from_settings(&self.settings().model, Purpose::Synthetic)
                    .map_err(|e| self.model_error(e))?;
                self.start_job(Activity::TestingConnection, move |e| {
                    let result = client.test_connection().map_err(|err| e.model_error(err));
                    e.emit(Event::ConnectionTested(result));
                })
                .map(|()| Reply::Done)
            }
            Command::SetDataDir { path } => {
                Store::write_location(&Store::default_root().map_err(se)?, &path).map_err(se)?;
                Ok(Reply::Done)
            }
            Command::StartRecording { goal } => self.start_recording(goal).map(|()| Reply::Done),
            Command::PauseRecording => self.send_recording(recorder::Msg::Pause).map(|()| Reply::Done),
            Command::ResumeRecording => self.send_recording(recorder::Msg::Resume).map(|()| Reply::Done),
            Command::StopRecording => self.stop_recording(),
            Command::DeleteTrace { name } => self.delete_trace(&name).map(|()| Reply::Done).map_err(se),
            Command::StartRun { name, inputs, trigger } => self.start_run(&name, inputs, trigger).map(Reply::Text),
            Command::StopRun => {
                let live = lock(&self.inner.current_run).clone().ok_or_else(|| self.error(ErrorCode::Invalid))?;
                live.user_stop.store(true, Ordering::SeqCst);
                live.gate.stop();
                self.end_early(&live, CancelReason::User);
                Ok(Reply::Done)
            }
            Command::ListRuns { name } => self.list_runs(&name).map(Reply::Runs).map_err(se),
            Command::GetRunLog { name, run_id } => self.run_log(&name, &run_id).map(Reply::RunLog).map_err(se),
            Command::RunEval => self
                .start_job(Activity::Evaluating, |e| {
                    let result = e.run_eval(None).map(Box::new);
                    e.emit(Event::EvalDone(result));
                })
                .map(|()| Reply::Done),
        }
    }

    fn start_run(&self, name: &str, inputs: HashMap<String, String>, trigger: Trigger) -> Result<String, EngineError> {
        let se = |e| store_error(self.lang(), e);
        let (skill, _) = self.inner.store.load_skill(name).map_err(se)?;
        let errs = skill.validate();
        if !errs.is_empty() {
            return Err(self.invalid(errs));
        }
        let missing: Vec<&skill::Input> =
            skill.inputs.iter().filter(|i| inputs.get(&i.name).is_none_or(|v| v.is_empty())).collect();
        let unknown = inputs.keys().filter(|k| !skill.inputs.iter().any(|i| &i.name == *k));
        let mut fields: Vec<FieldError> =
            missing.iter().map(|i| field(&format!("inputs.{}", i.name), "required")).collect();
        fields.extend(unknown.map(|k| field(&format!("inputs.{k}"), "unknown")));
        if !fields.is_empty() {
            let mut err = self.invalid(fields);
            let examples: Vec<String> = missing
                .iter()
                .map(|i| if i.example.is_empty() { i.name.clone() } else { format!("{}={}", i.name, i.example) })
                .collect();
            if !examples.is_empty() {
                err.message = format!("{}: {}", err.message, examples.join(", "));
            }
            return Err(err);
        }
        if !self.inner.store.free_space_ok() {
            return Err(self.io_error("disk_full".into()));
        }
        let mut run_id = Local::now().format("%Y%m%d-%H%M%S").to_string();
        let base = run_id.clone();
        let mut n = 1;
        while self.inner.store.run_dir(name, &run_id).exists() {
            n += 1;
            run_id = format!("{base}-{n}");
        }
        let (ready_tx, ready) = mpsc::sync_channel::<Result<(), String>>(1);
        let (name, id) = (name.to_owned(), run_id.clone());
        self.start_job(Activity::Running { run_id: run_id.clone() }, move |e| {
            e.run(&name, &id, skill, inputs, trigger, &ready_tx)
        })?;
        match ready.recv() {
            Ok(Ok(())) => Ok(run_id),
            Ok(Err(detail)) => Err(self.io_error(detail)),
            Err(_) => Err(self.io_error("runner_exited".into())),
        }
    }

    /// Luồng worker: desktop + hook, chạy, phát kết quả (nếu luồng tín hiệu chưa phát trước — dừng khẩn cấp).
    fn run(
        &self,
        name: &str,
        run_id: &str,
        skill: Skill,
        inputs: HashMap<String, String>,
        trigger: Trigger,
        ready: &mpsc::SyncSender<Result<(), String>>,
    ) {
        let settings = self.settings();
        let env = match (self.inner.run_env)(&settings) {
            Ok(env) => env,
            Err(e) => {
                _ = ready.send(Err(e));
                return;
            }
        };
        runner::mark_interrupted(&self.inner.store);
        env.gate.reset();
        let live = Arc::new(LiveRun {
            run_id: run_id.to_owned(),
            skill: name.to_owned(),
            trial: trigger == Trigger::Trial,
            scheduled: matches!(trigger, Trigger::Schedule(_)),
            budget: settings.budget.clone(),
            gate: Arc::clone(&env.gate),
            finished: AtomicBool::new(false),
            user_stop: AtomicBool::new(false),
            secure: AtomicBool::new(false),
            pending: Mutex::default(),
            progress: Mutex::new(Progress {
                state: runner::RunState::Running,
                step: None,
                rung: 0,
                model_calls: 0,
                active: Duration::ZERO,
                op: None,
            }),
        });
        *lock(&self.inner.current_run) = Some(Arc::clone(&live));
        let worker_done = Arc::new(AtomicBool::new(false));
        let watcher = {
            let (e, live, done) = (self.clone(), Arc::clone(&live), Arc::clone(&worker_done));
            let signals = env.signals;
            thread::spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    match signals.recv_timeout(Duration::from_millis(50)) {
                        Ok(sig) => e.on_signal(&live, sig),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
        };
        _ = ready.send(Ok(()));
        self.emit(Event::RunState(live.state(RunStatus::Running)));
        let trigger_code = trigger.code();
        let plan = runner::Plan {
            run_id,
            skill_name: name,
            skill: &skill,
            trigger: &trigger_code,
            inputs: &inputs,
            budget: &settings.budget,
        };
        let host = RunHost { engine: self, live: &live };
        let finished = runner::run(&*env.desktop, &self.inner.store, &host, &*env.clock, &plan);
        self.close_run_prompts(run_id);
        if !live.finished.swap(true, Ordering::SeqCst) {
            self.emit(Event::RunState(live.state(RunStatus::Finished(finished.outcome))));
            self.emit(Event::RunFinished(RunFinished {
                run_id: run_id.to_owned(),
                skill: name.to_owned(),
                outcome: finished.outcome,
                trial: live.trial,
                pending_patches: self.pending_patch_count(name),
                late_effects: finished.late_effects,
            }));
        }
        worker_done.store(true, Ordering::SeqCst);
        _ = watcher.join();
        *lock(&self.inner.current_run) = None;
        _ = self.inner.store.prune_runs(name, settings.keep_runs_per_skill as usize, &[]);
        drop(env.keep);
    }

    fn on_signal(&self, live: &LiveRun, sig: Signal) {
        let push = |i| lock(&live.pending).push_back(i);
        match sig {
            Signal::EmergencyStop(_) => {
                live.gate.stop();
                self.end_early(live, CancelReason::EmergencyStop);
            }
            Signal::Input { event, .. } if !event.from_core() => push(Interrupt::UserTouch),
            Signal::InputGap => push(Interrupt::InputGap),
            Signal::InputGuardLost => push(Interrupt::GuardLost),
            Signal::SecureDesktop(on) => live.secure.store(on, Ordering::SeqCst),
            _ => {}
        }
    }

    /// FR-022: phát `stopping` rồi `cancelled` ngay, không chờ worker đang kẹt trong lời gọi UIA/model.
    fn end_early(&self, live: &LiveRun, reason: CancelReason) {
        if live.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        self.emit(Event::RunState(live.state(RunStatus::Stopping)));
        self.close_run_prompts(&live.run_id);
        let outcome = Outcome::Cancelled(reason);
        let op = lock(&live.progress).op.unwrap_or("unknown");
        let late_effects = if live.gate.late_effect_possible() { vec![op.to_owned()] } else { Vec::new() };
        self.emit(Event::RunState(live.state(RunStatus::Finished(outcome))));
        self.emit(Event::RunFinished(RunFinished {
            run_id: live.run_id.clone(),
            skill: live.skill.clone(),
            outcome,
            trial: live.trial,
            pending_patches: self.pending_patch_count(&live.skill),
            late_effects,
        }));
    }

    fn pending_patch_count(&self, name: &str) -> usize {
        self.inner.store.load_skill(name).map_or(0, |(s, _)| {
            s.steps
                .iter()
                .flat_map(|st| st.target.iter().flatten())
                .filter(|t| t.patch.as_ref().is_some_and(|p| p.pending_review))
                .count()
        })
    }

    fn list_runs(&self, name: &str) -> Result<Vec<RunSummary>, StoreError> {
        let st = &self.inner.store;
        st.load_skill(name)?;
        let entries = match fs::read_dir(st.runs_dir(name)) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(StoreError::Io(e.to_string())),
        };
        let mut ids: Vec<String> =
            entries.filter_map(Result::ok).filter_map(|e| e.file_name().into_string().ok()).collect();
        ids.sort_unstable_by(|a, b| b.cmp(a));
        Ok(ids
            .into_iter()
            .map(|id| {
                let lines = self.run_log(name, &id).unwrap_or_default();
                let header = lines.iter().find(|l| l["type"] == "header");
                let result = lines.iter().rev().find(|l| l["type"] == "result");
                let text = |v: Option<&serde_json::Value>, k: &str| v.and_then(|v| v[k].as_str()).map(str::to_owned);
                RunSummary {
                    trigger: text(header, "trigger").unwrap_or_default(),
                    status: text(result, "status"),
                    reason: text(result, "reason"),
                    id,
                }
            })
            .collect())
    }

    fn run_log(&self, name: &str, run_id: &str) -> Result<Vec<serde_json::Value>, StoreError> {
        let st = &self.inner.store;
        st.load_skill(name)?;
        if run_id.is_empty() || !run_id.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
            return Err(StoreError::NotFound);
        }
        let text = match fs::read_to_string(st.run_dir(name, run_id).join("run.jsonl")) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(StoreError::NotFound),
            Err(e) => return Err(StoreError::Io(e.to_string())),
        };
        Ok(text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
    }

    fn check_secret_key(&self, key: &str) -> Result<(), EngineError> {
        if skill::valid_secret_key(key) { Ok(()) } else { Err(self.invalid(vec![field("key", "secret_key")])) }
    }

    fn check_non_empty(&self, name: &str, v: &str) -> Result<(), EngineError> {
        if v.is_empty() { Err(self.invalid(vec![field(name, "required")])) } else { Ok(()) }
    }

    fn secret_error(&self, e: secrets::SecretError) -> EngineError {
        let mut err = self.error(ErrorCode::Io);
        err.message = format!("{}: {}", err.message, e.0);
        err
    }

    fn list_skills(&self) -> Result<Vec<SkillSummary>, StoreError> {
        let st = &self.inner.store;
        let entries = match fs::read_dir(st.skills_dir()) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(StoreError::Io(e.to_string())),
        };
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| crate::store::valid_skill_name(n) && st.skill_path(n).is_file())
            .collect();
        names.sort();
        Ok(names
            .into_iter()
            .map(|name| match st.load_skill(&name) {
                Ok((s, _)) => {
                    SkillSummary { status: Some(s.status()), description: s.description, steps: s.steps.len(), name }
                }
                Err(_) => SkillSummary { name, description: String::new(), status: None, steps: 0 },
            })
            .collect())
    }

    fn save_skill(&self, name: &str, mut skill: Skill, revision: &str) -> Result<Reply, EngineError> {
        let se = |e| store_error(self.lang(), e);
        if skill.name != name {
            return Err(self.invalid(vec![field("name", "mismatch")]));
        }
        skill.refresh_warnings();
        let errs = skill.validate();
        if !errs.is_empty() {
            return Err(self.invalid(errs));
        }
        let (before, _) = self.inner.store.load_skill(name).map_err(se)?;
        let revision = self.inner.store.save_skill(name, &skill, revision).map_err(se)?;
        let status_changed = before.status() == Status::Ready && skill.status() == Status::Draft;
        Ok(Reply::Saved { revision, status_changed })
    }

    pub fn model_error(&self, e: ModelError) -> EngineError {
        let mut err = self.error(ErrorCode::Model);
        err.message = format!("{}: {e}", err.message);
        err
    }

    /// Chạy bộ câu hỏi mẫu đồng bộ trên luồng gọi (CLI; `Command::RunEval` gọi hàm này trên worker).
    /// `release_set` chỉ khi đúng bộ nhúng: không `extra` và không có `eval\*.jsonl` trong thư mục dữ liệu.
    /// Kết quả ghi vào `eval\results\<model>-<thời điểm>.json`.
    pub fn run_eval(&self, extra: Option<(String, String)>) -> Result<Report, EngineError> {
        let client = Client::from_settings(&self.settings().model, Purpose::UiData).map_err(|e| self.model_error(e))?;
        let bad = |m: String| EngineError { message: m, ..self.error(ErrorCode::Invalid) };
        let mut cases = eval::parse_cases("default.jsonl", eval::DEFAULT_CASES).map_err(bad)?;
        let mut release_set = extra.is_none();
        let dir = self.inner.store.root().join("eval");
        let mut user_files: Vec<PathBuf> = fs::read_dir(&dir)
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                    .collect()
            })
            .unwrap_or_default();
        user_files.sort();
        for f in user_files {
            let text = fs::read_to_string(&f).map_err(|e| self.io_error(e.to_string()))?;
            cases.extend(eval::parse_cases(&f.to_string_lossy(), &text).map_err(bad)?);
            release_set = false;
        }
        if let Some((source, text)) = extra {
            cases.extend(eval::parse_cases(&source, &text).map_err(bad)?);
        }
        let report =
            eval::run(&client, &cases, release_set, &mut |done, total| self.emit(Event::EvalProgress { done, total }))
                .map_err(|e| self.model_error(e))?;
        let json = serde_json::to_string_pretty(&report).map_err(|e| self.io_error(e.to_string()))?;
        let path = dir.join("results").join(eval::result_file_name(&report.model_name, Local::now()));
        self.inner.store.write_text(&path, &json).map_err(|e| store_error(self.lang(), e))?;
        Ok(report)
    }

    fn start_recording(&self, goal: String) -> Result<(), EngineError> {
        let goal = goal.trim().to_owned();
        if goal.is_empty() {
            return Err(self.invalid(vec![field("goal", "required")]));
        }
        if goal.chars().count() > MAX_GOAL_CHARS {
            return Err(self.invalid(vec![field("goal", "too_long")]));
        }
        if !self.inner.store.free_space_ok() {
            return Err(self.io_error("disk_full".into()));
        }
        let (tx, rx) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let (ready_tx, ready) = mpsc::sync_channel::<Result<(), String>>(1);
        self.start_job(Activity::Recording, move |e| {
            let result = e.record(goal, rx, &ready_tx);
            if let Ok(Some(name)) = &result {
                e.after_compile(name);
            }
            _ = done_tx.send(result);
        })?;
        match ready.recv() {
            Ok(Ok(())) => {
                *lock(&self.inner.recording) = Some(RecordingCtl { tx, done });
                Ok(())
            }
            Ok(Err(detail)) => Err(self.io_error(detail)),
            Err(_) => Err(self.io_error("recorder_exited".into())),
        }
    }

    /// Luồng worker: hook + desktop + recorder, rồi biên dịch. `ready` nhận kết quả khởi động.
    // ponytail: mỗi lần ghi khởi động hook riêng; runner (T085) sẽ cần hook sống suốt lần chạy — gom về một chủ khi đó.
    fn record(
        &self,
        goal: String,
        rx: Receiver<recorder::Msg>,
        ready: &mpsc::SyncSender<Result<(), String>>,
    ) -> RecordingResult {
        let st = &self.inner.store;
        let gate = Arc::new(Gate::system());
        let desktop = match SystemDesktop::new(Arc::clone(&gate)) {
            Ok(d) => d,
            Err(e) => {
                _ = ready.send(Err(e.to_string()));
                return Ok(None);
            }
        };
        let h = self.settings().hotkeys;
        let (hooks, signals) =
            match Hooks::start(gate, hooks::bindings_from(&h.emergency_stop, &h.record_pause, &h.record_stop)) {
                Ok(x) => x,
                Err(e) => {
                    _ = ready.send(Err(format!("hooks: {e:?}")));
                    return Ok(None);
                }
            };
        hooks.set_watching(true);
        let forward = {
            let (fwd_tx, fwd_rx) = mpsc::channel::<recorder::Msg>();
            let inbox = rx;
            let to_recorder = fwd_tx.clone();
            thread::spawn(move || {
                while let Ok(s) = signals.recv() {
                    if to_recorder.send(recorder::Msg::Signal(s)).is_err() {
                        break;
                    }
                }
            });
            thread::spawn(move || {
                while let Ok(m) = inbox.recv() {
                    if fwd_tx.send(m).is_err() {
                        break;
                    }
                }
            });
            fwd_rx
        };
        let id = Local::now().format("%Y%m%d-%H%M%S-%3f").to_string();
        let dir = st.trace_dir(&id);
        let (width, height, scale) = window::screen();
        let free = || st.free_space_ok();
        let notify = |n: Note| {
            self.emit(match n {
                Note::Recording { recorded_ms } => {
                    Event::RecordingState { state: RecordingState::Recording, recorded_ms }
                }
                Note::Paused { reason, recorded_ms } => {
                    Event::RecordingState { state: RecordingState::Paused(reason), recorded_ms }
                }
                Note::Warning { kind, t_ms } => Event::RecordingWarning { kind, t_ms },
            })
        };
        _ = ready.send(Ok(()));
        let setup = recorder::Setup {
            dir: dir.clone(),
            id,
            goal,
            screen: Screen { width, height, scale },
            free_space_ok: &free,
            notify: &notify,
            ignore_windows: window::console_windows(),
        };
        let outcome = recorder::record(&desktop, setup, &forward);
        drop(hooks);
        let outcome = outcome.map_err(|e| self.io_error(e.to_string()))?;
        self.emit(Event::RecordingState {
            state: RecordingState::Stopped(outcome.stop_reason),
            recorded_ms: outcome.recorded_ms,
        });
        match compiler::compile(st, &dir, self.lang()) {
            Ok(c) => Ok(Some(c.skill_name)),
            Err(CompileError::NoSteps) => Ok(None),
            Err(CompileError::Store(e)) => Err(store_error(self.lang(), e)),
            Err(CompileError::Trace(m)) => Err(self.io_error(m)),
            Err(CompileError::Invalid(fields)) => Err(self.invalid(fields)),
        }
    }

    /// Sau khi có skill nháp: gắn nhãn nền bằng model (FR-011, T092) và hỏi xoá trace gốc (FR-054). Cả hai chạy
    /// ngoài luồng worker; không trả lời / không ai nhận → giữ trace.
    fn after_compile(&self, name: &str) {
        let e = self.clone();
        let label_name = name.to_owned();
        thread::spawn(move || {
            if let Ok(client) = Client::from_settings(&e.settings().model, Purpose::UiData) {
                _ = compiler::label_steps(&e.inner.store, &label_name, &client, e.lang(), compiler::LABEL_BUDGET);
            }
        });
        let e = self.clone();
        let name = name.to_owned();
        thread::spawn(move || {
            let outcome = e.ask(PromptKind::TraceCleanup, serde_json::json!({ "skill": name }), None, None);
            if outcome == PromptOutcome::Answered(Choice::Delete) {
                _ = e.delete_trace(&name);
            }
        });
    }

    fn send_recording(&self, msg: recorder::Msg) -> Result<(), EngineError> {
        let ctl = lock(&self.inner.recording);
        match ctl.as_ref() {
            Some(c) if self.activity() == Some(Activity::Recording) => {
                c.tx.send(msg).map_err(|_| self.error(ErrorCode::Invalid))
            }
            _ => Err(self.error(ErrorCode::Invalid)),
        }
    }

    fn stop_recording(&self) -> Result<Reply, EngineError> {
        let ctl = lock(&self.inner.recording).take().ok_or_else(|| self.error(ErrorCode::Invalid))?;
        _ = ctl.tx.send(recorder::Msg::Stop);
        match ctl.done.recv() {
            Ok(Ok(Some(name))) => Ok(Reply::Text(name)),
            Ok(Ok(None)) => Ok(Reply::NoSteps),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(self.io_error("recorder_exited".into())),
        }
    }

    fn delete_trace(&self, name: &str) -> Result<(), StoreError> {
        let st = &self.inner.store;
        let (skill, _) = st.load_skill(name)?;
        let Some(trace) = skill.source_trace else { return Ok(()) };
        match fs::remove_dir_all(st.trace_dir(&trace)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::Io(e.to_string())),
        }
        st.update_skill(name, |s| {
            s.source_trace = None;
            Ok::<(), ()>(())
        })
        .map(|_| ())
        .map_err(|e| match e {
            crate::store::UpdateError::Store(e) => e,
            crate::store::UpdateError::Apply(()) => StoreError::Io("unreachable".into()),
        })
    }

    fn store_settings(&self, s: Settings) -> Result<(), EngineError> {
        let lang = self.lang();
        let mut cached = self.inner.settings.write().unwrap_or_else(|e| e.into_inner());
        self.inner.store.save_settings(&s).map_err(|e| store_error(lang, e))?;
        *cached = s;
        Ok(())
    }

    fn save_settings(&self, mut s: Settings) -> Result<(), EngineError> {
        let errs = validate_settings(&s);
        if !errs.is_empty() {
            return Err(self.invalid(errs));
        }
        let cur = self.settings();
        let same_model = s.model.base_url == cur.model.base_url
            && s.model.name == cur.model.name
            && s.model.allow_plain_http == cur.model.allow_plain_http;
        s.model.data_notice_accepted = same_model && cur.model.data_notice_accepted;
        self.store_settings(s)
    }

    pub fn activity(&self) -> Option<Activity> {
        lock(&self.inner.activity).clone()
    }

    /// Chạy `job` trên luồng worker duy nhất, giữ khoá liên tiến trình tới khi `job` trả về (kể cả panic).
    /// Đang có việc ở tiến trình này hoặc tiến trình khác cùng phiên → `busy` (FR-025).
    pub fn start_job(&self, activity: Activity, job: impl FnOnce(&Engine) + Send + 'static) -> Result<(), EngineError> {
        if self.activity().is_some() {
            return Err(self.error(ErrorCode::Busy));
        }
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<bool, String>>(1);
        let engine = self.clone();
        thread::Builder::new()
            .name("teach-worker".into())
            .spawn(move || {
                let lock_handle = match WorkerLock::try_acquire(&engine.inner.worker_lock) {
                    Ok(Some(l)) => l,
                    Ok(None) => {
                        _ = ready_tx.send(Ok(false));
                        return;
                    }
                    Err(e) => {
                        _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                *lock(&engine.inner.activity) = Some(activity);
                let _slot = ActivitySlot { engine: &engine, lock: Some(lock_handle) };
                _ = ready_tx.send(Ok(true));
                job(&engine);
            })
            .map_err(|e| self.io_error(e.to_string()))?;
        match ready_rx.recv() {
            Ok(Ok(true)) => Ok(()),
            Ok(Err(e)) => Err(self.io_error(e)),
            Ok(Ok(false)) | Err(_) => Err(self.error(ErrorCode::Busy)),
        }
    }

    fn io_error(&self, detail: String) -> EngineError {
        let mut err = self.error(ErrorCode::Io);
        err.message = format!("{}: {detail}", err.message);
        err
    }

    /// Phát prompt và chờ câu trả lời. Không ai nhận sự kiện → `NoResponder`; quá `timeout` → `Expired` và
    /// `prompt_closed(expired)`. `owner`: run_id sở hữu prompt, để `close_run_prompts` đóng khi lần chạy kết thúc.
    pub fn ask(
        &self,
        kind: PromptKind,
        context: serde_json::Value,
        owner: Option<&str>,
        timeout: Option<Duration>,
    ) -> PromptOutcome {
        let (tx, rx) = mpsc::channel();
        let deadline =
            timeout.and_then(|t| TimeDelta::from_std(t).ok()).and_then(|d| Local::now().checked_add_signed(d));
        let prompt = {
            let mut p = lock(&self.inner.prompts);
            p.last_id += 1;
            let id = p.last_id;
            p.open.insert(id, OpenPrompt { kind, owner: owner.map(str::to_owned), reply: tx });
            UserPrompt { id, kind, context, choices: kind.choices(), deadline }
        };
        let id = prompt.id;
        if self.inner.events.send(Event::Prompt(prompt)).is_err() {
            lock(&self.inner.prompts).open.remove(&id);
            return PromptOutcome::NoResponder;
        }
        let got = match timeout {
            Some(t) => rx.recv_timeout(t),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match got {
            Ok(o) => o,
            Err(RecvTimeoutError::Timeout) => {
                if self.take_prompt(id).is_some() {
                    self.emit(Event::PromptClosed { id, reason: CloseReason::Expired });
                    PromptOutcome::Expired
                } else {
                    rx.recv().unwrap_or(PromptOutcome::NoResponder)
                }
            }
            Err(RecvTimeoutError::Disconnected) => PromptOutcome::NoResponder,
        }
    }

    fn take_prompt(&self, id: PromptId) -> Option<OpenPrompt> {
        lock(&self.inner.prompts).open.remove(&id)
    }

    fn answer_prompt(&self, id: PromptId, choice: Choice) -> Result<(), EngineError> {
        let open = {
            let mut p = lock(&self.inner.prompts);
            match p.open.get(&id) {
                Some(o) if o.kind.allows(choice) => p.open.remove(&id),
                _ => None,
            }
        };
        let open = open.ok_or_else(|| self.error(ErrorCode::Invalid))?;
        _ = open.reply.send(PromptOutcome::Answered(choice));
        self.emit(Event::PromptClosed { id, reason: CloseReason::Answered });
        Ok(())
    }

    /// Đóng prompt còn mở; người đang chờ nhận `Closed(reason)`. Trả `false` nếu prompt đã đóng.
    pub fn close_prompt(&self, id: PromptId, reason: CloseReason) -> bool {
        let Some(open) = self.take_prompt(id) else { return false };
        _ = open.reply.send(PromptOutcome::Closed(reason));
        self.emit(Event::PromptClosed { id, reason });
        true
    }

    pub fn close_run_prompts(&self, run_id: &str) {
        let ids: Vec<PromptId> = lock(&self.inner.prompts)
            .open
            .iter()
            .filter(|(_, o)| o.owner.as_deref() == Some(run_id))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.close_prompt(id, CloseReason::RunEnded);
        }
    }

    /// Bên hiển thị không trả lời được (stdin đóng, không phải console): người chờ nhận `NoResponder` (FR-050).
    pub fn no_responder(&self, id: PromptId) {
        if let Some(open) = self.take_prompt(id) {
            _ = open.reply.send(PromptOutcome::NoResponder);
        }
    }
}

fn field(name: &str, code: &'static str) -> FieldError {
    FieldError { field: name.to_owned(), code }
}

fn store_error(lang: i18n::Lang, e: StoreError) -> EngineError {
    let (code, detail) = match e {
        StoreError::NotFound => (ErrorCode::NotFound, None),
        StoreError::Conflict => (ErrorCode::Conflict, None),
        StoreError::Invalid(m) => (ErrorCode::Invalid, Some(m)),
        StoreError::Io(m) => (ErrorCode::Io, Some(m)),
        StoreError::DiskFull => (ErrorCode::Io, Some("disk_full".to_owned())),
    };
    let base = i18n::text(lang, &Msg::Error(code));
    let message = detail.map_or(base.clone(), |d| format!("{base}: {d}"));
    EngineError { code, message, fields: Vec::new() }
}

fn validate_settings(s: &Settings) -> Vec<FieldError> {
    let mut errs = Vec::new();
    if s.version != 1 {
        errs.push(field("version", "unsupported"));
    }
    if !s.model.base_url.is_empty() && !crate::model::allowed_base_url(&s.model.base_url, s.model.allow_plain_http) {
        errs.push(field("model.base_url", "url"));
    }
    let positive = [
        ("model.timeout_seconds", s.model.timeout_seconds),
        ("budget.max_minutes", s.budget.max_minutes),
        ("budget.max_model_calls", s.budget.max_model_calls),
        ("budget.max_step_minutes", s.budget.max_step_minutes),
        ("budget.manual_prompt_timeout_minutes", s.budget.manual_prompt_timeout_minutes),
        ("schedule.idle_minutes", s.schedule.idle_minutes),
        ("schedule.ask_timeout_minutes", s.schedule.ask_timeout_minutes),
        ("schedule.approval_timeout_minutes", s.schedule.approval_timeout_minutes),
        ("keep_runs_per_skill", s.keep_runs_per_skill),
    ];
    errs.extend(positive.into_iter().filter(|(_, v)| *v == 0).map(|(n, _)| field(n, "range")));
    let keys = [
        ("hotkeys.emergency_stop", &s.hotkeys.emergency_stop),
        ("hotkeys.record_pause", &s.hotkeys.record_pause),
        ("hotkeys.record_stop", &s.hotkeys.record_stop),
    ];
    let parsed: Vec<Option<Combo>> = keys.iter().map(|(_, v)| Combo::parse(v)).collect();
    for (i, (name, key)) in keys.iter().enumerate() {
        if key.trim().is_empty() {
            errs.push(field(name, "required"));
        } else if parsed[i].is_none() {
            errs.push(field(name, "hotkey"));
        } else if parsed[..i].contains(&parsed[i]) {
            errs.push(field(name, "duplicate"));
        }
    }
    errs
}
