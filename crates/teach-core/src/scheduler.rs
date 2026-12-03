use crate::skill::{FieldError, Skill};
use crate::store::{ScheduleSettings, Store, StoreError};
use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use croner::parser::{CronParser, Seconds, Year};
use croner::{Cron, CronError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Display;
use std::fs;
use std::io;

pub const DEFAULT_WAIT_WINDOW_MINUTES: u32 = 120;
const MAX_MISSED_BACKFILL: usize = 50;

fn default_wait_window() -> u32 {
    DEFAULT_WAIT_WINDOW_MINUTES
}

fn default_true() -> bool {
    true
}

/// Một mục của `schedules.yaml` (contracts/storage-files.md). `when`: cron 5 trường, giờ địa phương.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    pub id: String,
    pub skill: String,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    pub when: String,
    #[serde(default = "default_wait_window")]
    pub wait_window_minutes: u32,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn cron_parser() -> CronParser {
    CronParser::builder().seconds(Seconds::Disallowed).year(Year::Disallowed).build()
}

/// Cron đúng 5 trường (không giây, không năm).
pub fn parse_cron(expr: &str) -> Result<Cron, CronError> {
    cron_parser().parse(expr)
}

/// `n` lần đến hạn đầu tiên sau `from` (không gồm `from`).
pub fn preview_cron<Tz: TimeZone>(expr: &str, from: &DateTime<Tz>, n: usize) -> Result<Vec<DateTime<Tz>>, CronError> {
    let cron = parse_cron(expr)?;
    Ok(next_n(&cron, from, n))
}

fn next_n<Tz: TimeZone>(cron: &Cron, from: &DateTime<Tz>, n: usize) -> Vec<DateTime<Tz>> {
    let mut out = Vec::with_capacity(n);
    let mut cur = from.clone();
    while out.len() < n {
        match cron.find_next_occurrence(&cur, false) {
            Ok(next) => {
                out.push(next.clone());
                cur = next;
            }
            Err(_) => break,
        }
    }
    out
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Schedule {
    pub fn cron(&self) -> Result<Cron, CronError> {
        parse_cron(&self.when)
    }

    /// Lần đến hạn đầu tiên sau `after`; `None` khi cron sai hoặc không còn lần nào.
    pub fn next_due<Tz: TimeZone>(&self, after: &DateTime<Tz>) -> Option<DateTime<Tz>> {
        self.cron().ok()?.find_next_occurrence(after, false).ok()
    }

    pub fn preview<Tz: TimeZone>(&self, from: &DateTime<Tz>, n: usize) -> Vec<DateTime<Tz>> {
        self.cron().map(|c| next_n(&c, from, n)).unwrap_or_default()
    }

    /// `skill` = skill mà lịch trỏ tới (`None` → `unknown_skill`). Dùng cho cả lúc tải lẫn lúc lưu.
    pub fn validate(&self, skill: Option<&Skill>) -> Vec<FieldError> {
        let mut errs = Vec::new();
        let mut err = |field: String, code: &'static str| errs.push(FieldError { field, code });
        if !valid_id(&self.id) {
            err("id".into(), "invalid_id");
        }
        if self.cron().is_err() {
            err("when".into(), "invalid_cron");
        }
        if self.wait_window_minutes == 0 {
            err("wait_window_minutes".into(), "out_of_range");
        }
        match skill {
            None => err("skill".into(), "unknown_skill"),
            Some(sk) => {
                for inp in &sk.inputs {
                    if !self.inputs.contains_key(&inp.name) {
                        err(format!("inputs.{}", inp.name), "missing_input");
                    }
                }
                for k in self.inputs.keys() {
                    if !sk.inputs.iter().any(|i| &i.name == k) {
                        err(format!("inputs.{k}"), "unknown_input");
                    }
                }
            }
        }
        errs
    }
}

#[derive(Serialize)]
struct FileOut<'a> {
    version: u32,
    schedules: &'a [Schedule],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileIn {
    version: u32,
    #[serde(default)]
    schedules: Vec<serde_json::Value>,
}

/// Mục bị loại khi tải: `index` là vị trí trong file, `id` nếu đọc được.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejected {
    pub index: usize,
    pub id: Option<String>,
    pub errors: Vec<FieldError>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Loaded {
    pub schedules: Vec<Schedule>,
    pub rejected: Vec<Rejected>,
}

fn io_error(e: io::Error) -> StoreError {
    StoreError::Io(e.to_string())
}

fn entry_error(msg: &str) -> FieldError {
    let name = msg.split('`').nth(1).unwrap_or("").to_string();
    if msg.starts_with("unknown field") {
        FieldError { field: name, code: "unknown_field" }
    } else if msg.starts_with("missing field") {
        FieldError { field: name, code: "required" }
    } else {
        FieldError { field: String::new(), code: "invalid_field" }
    }
}

/// Chưa có file → rỗng. File hỏng ở mức file (YAML sai, `version` ≠ 1, trường lạ ở gốc) → `Invalid`.
/// Mục sai (trường lạ, cron sai, skill không tồn tại, thiếu input, trùng `id`) bị loại và báo trong `rejected`;
/// các mục còn lại vẫn dùng được (FR-047).
pub fn load_schedules(store: &Store) -> Result<Loaded, StoreError> {
    let text = match fs::read_to_string(store.schedules_path()) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Loaded { schedules: Vec::new(), rejected: Vec::new() });
        }
        Err(e) => return Err(io_error(e)),
    };
    let file: FileIn = serde_saphyr::from_str(&text)
        .map_err(|_| StoreError::Invalid("schedules.yaml: unknown or invalid field".into()))?;
    if file.version != 1 {
        return Err(StoreError::Invalid("schedules.yaml: unsupported version".into()));
    }
    let mut schedules: Vec<Schedule> = Vec::new();
    let mut rejected = Vec::new();
    let mut ids = HashSet::new();
    for (index, raw) in file.schedules.into_iter().enumerate() {
        let id = raw.get("id").and_then(|v| v.as_str()).map(String::from);
        let schedule = match serde_json::from_value::<Schedule>(raw) {
            Ok(s) => s,
            Err(e) => {
                rejected.push(Rejected { index, id, errors: vec![entry_error(&e.to_string())] });
                continue;
            }
        };
        let skill = store.load_skill(&schedule.skill).ok().map(|(s, _)| s);
        let mut errors = schedule.validate(skill.as_ref());
        if !ids.insert(schedule.id.clone()) {
            errors.push(FieldError { field: "id".into(), code: "duplicate" });
        }
        if errors.is_empty() {
            schedules.push(schedule);
        } else {
            rejected.push(Rejected { index, id, errors });
        }
    }
    Ok(Loaded { schedules, rejected })
}

pub fn save_schedules(store: &Store, schedules: &[Schedule]) -> Result<(), StoreError> {
    let yaml =
        serde_saphyr::to_string(&FileOut { version: 1, schedules }).map_err(|e| StoreError::Invalid(e.to_string()))?;
    store.write_text(&store.schedules_path(), &yaml)
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Asking,
    WaitingUnlock,
    Postponed,
    Skipped,
    Missed,
    Queued,
    RunStarted,
    RunFinished,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    User,
    SkillNotReady,
}

/// Một dòng `schedule_history.jsonl`. `run` của `run_started` do bên khởi động lần chạy điền trước khi ghi
/// (máy trạng thái chưa biết run id).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Record {
    pub schedule: String,
    pub due: String,
    pub event: Event,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minutes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<SkipReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    pub at: String,
}

pub fn append_history(store: &Store, record: &Record) -> Result<(), StoreError> {
    store.append_jsonl(&store.schedule_history_path(), record)
}

/// Chưa có file → rỗng. Dòng không đọc được (ví dụ dòng cuối ghi dở khi mất điện) bị bỏ qua.
pub fn load_history(store: &Store) -> Result<Vec<Record>, StoreError> {
    let text = match fs::read_to_string(store.schedule_history_path()) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error(e)),
    };
    Ok(text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
}

/// Định danh một lần kích hoạt: `(schedule, due)`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    pub schedule: String,
    pub due: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    WaitingUnlock,
    Asking,
    Postponed,
    Queued,
    Running,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    Answered,
    Expired,
    Superseded,
    Invalidated,
}

/// Kết quả của máy trạng thái; bên gọi (T073) thực thi theo đúng thứ tự trả về.
#[derive(Clone, Debug, PartialEq)]
pub enum Output {
    Ask { prompt: u64, key: Key, skill: String, inputs: BTreeMap<String, String>, deadline: DateTime<Utc> },
    ClosePrompt { prompt: u64, key: Key, reason: CloseReason },
    StartRun { key: Key, skill: String, inputs: BTreeMap<String, String> },
    History(Record),
}

/// Trả lời cho prompt đã đóng, không phải prompt đang mở của lần kích hoạt nào (`invalid`, FR-041).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invalid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub idle_threshold: TimeDelta,
    pub ask_timeout: TimeDelta,
}

impl From<&ScheduleSettings> for Config {
    fn from(s: &ScheduleSettings) -> Config {
        Config {
            idle_threshold: TimeDelta::minutes(s.idle_minutes.into()),
            ask_timeout: TimeDelta::minutes(s.ask_timeout_minutes.into()),
        }
    }
}

/// Trạng thái môi trường tại một thời điểm. `idle`: đã bao lâu người dùng không thao tác.
/// `locked`: máy khoá hoặc ngủ. `skill_ready`: skill tồn tại và `ready`.
pub struct Env<'a> {
    pub now: DateTime<Utc>,
    pub idle: TimeDelta,
    pub locked: bool,
    pub run_active: bool,
    pub skill_ready: &'a dyn Fn(&str) -> bool,
}

struct OpenPrompt {
    id: u64,
    deadline: DateTime<Utc>,
}

struct Occurrence {
    key: Key,
    skill: String,
    inputs: BTreeMap<String, String>,
    window_end: DateTime<Utc>,
    state: State,
    prompt: Option<OpenPrompt>,
    postponed_until: DateTime<Utc>,
    needs_idle: bool,
}

/// Máy trạng thái lần kích hoạt (data-model §Occurrence). Thuần: không đọc đồng hồ, không I/O; mọi thay đổi
/// đi qua `tick` (gọi mỗi 15 s) và các hành động `run_now` / `postpone` / `skip` / `run_finished`.
///
/// Mỗi lịch có một mốc `watermark` chỉ tăng: chỉ các mốc đến hạn sau nó mới được xét, nên mỗi `(schedule, due)`
/// xuất hiện đúng một lần dù đồng hồ nhảy tiến/lùi hay máy ngủ; mỗi tick tính lại từ `now` nên đổi múi giờ
/// cũng được tính theo giờ địa phương mới.
pub struct Machine<Tz: TimeZone> {
    tz: Tz,
    config: Config,
    occurrences: Vec<Occurrence>,
    watermark: HashMap<String, DateTime<Utc>>,
    next_prompt: u64,
}

impl<Tz: TimeZone> Machine<Tz>
where
    Tz::Offset: Display,
{
    pub fn new(tz: Tz, config: Config) -> Machine<Tz> {
        Machine { tz, config, occurrences: Vec::new(), watermark: HashMap::new(), next_prompt: 1 }
    }

    /// Nạp `schedule_history.jsonl` khi khởi động: mốc đã có `run_started`/`skipped`/`missed` không bao giờ được
    /// hỏi lại; mốc chỉ mới `asking` (ứng dụng tắt giữa chừng) vẫn được xét lại theo quy tắc khởi động.
    pub fn restore(&mut self, records: &[Record]) {
        for r in records {
            let Ok(due) = DateTime::parse_from_rfc3339(&r.due) else { continue };
            let due = due.with_timezone(&Utc);
            let settled = matches!(r.event, Event::RunStarted | Event::RunFinished | Event::Skipped | Event::Missed);
            let mark = if settled { due } else { due - TimeDelta::seconds(1) };
            self.watermark.entry(r.schedule.clone()).and_modify(|w| *w = (*w).max(mark)).or_insert(mark);
        }
    }

    pub fn state_of(&self, key: &Key) -> Option<State> {
        self.occurrences.iter().find(|o| &o.key == key).map(|o| o.state)
    }

    pub fn open_prompt_of(&self, key: &Key) -> Option<u64> {
        self.occurrences.iter().find(|o| &o.key == key).and_then(|o| o.prompt.as_ref().map(|p| p.id))
    }

    pub fn tick(&mut self, schedules: &[Schedule], env: &Env) -> Vec<Output> {
        let mut out = Vec::new();
        self.advance_existing(schedules, env, &mut out);
        for s in schedules {
            self.fire_due(s, env, &mut out);
        }
        out
    }

    pub fn run_now(&mut self, prompt: u64, env: &Env) -> Result<Vec<Output>, Invalid> {
        let mut o = self.take_by_prompt(prompt, env.now)?;
        let mut out = vec![close(&o, prompt, CloseReason::Answered)];
        o.prompt = None;
        if env.now >= o.window_end {
            out.push(self.history(&o.key, Event::Missed, env.now));
        } else if !(env.skill_ready)(&o.skill) {
            out.push(self.skipped(&o.key, SkipReason::SkillNotReady, env.now));
        } else if env.locked {
            o.state = State::WaitingUnlock;
            out.push(self.history(&o.key, Event::WaitingUnlock, env.now));
            self.occurrences.push(o);
        } else if self.busy(env) {
            o.state = State::Queued;
            out.push(self.history(&o.key, Event::Queued, env.now));
            self.occurrences.push(o);
        } else {
            o.state = State::Running;
            out.push(self.history(&o.key, Event::RunStarted, env.now));
            out.push(Output::StartRun { key: o.key.clone(), skill: o.skill.clone(), inputs: o.inputs.clone() });
            self.occurrences.push(o);
        }
        Ok(out)
    }

    /// `minutes` = 0 → `Invalid`.
    pub fn postpone(&mut self, prompt: u64, minutes: u32, now: DateTime<Utc>) -> Result<Vec<Output>, Invalid> {
        if minutes == 0 {
            return Err(Invalid);
        }
        let mut o = self.take_by_prompt(prompt, now)?;
        o.prompt = None;
        o.state = State::Postponed;
        o.postponed_until = now + TimeDelta::minutes(minutes.into());
        let record = Record { minutes: Some(minutes), ..self.record(&o.key, Event::Postponed, now) };
        let out = vec![close(&o, prompt, CloseReason::Answered), Output::History(record)];
        self.occurrences.push(o);
        Ok(out)
    }

    pub fn skip(&mut self, prompt: u64, now: DateTime<Utc>) -> Result<Vec<Output>, Invalid> {
        let o = self.take_by_prompt(prompt, now)?;
        Ok(vec![close(&o, prompt, CloseReason::Answered), self.skipped(&o.key, SkipReason::User, now)])
    }

    /// Lần chạy của `key` kết thúc (`status` = `succeeded` | `failed`…). Không có lần `running` đó → rỗng.
    pub fn run_finished(&mut self, key: &Key, status: &str, now: DateTime<Utc>) -> Vec<Output> {
        let Some(i) = self.occurrences.iter().position(|o| &o.key == key && o.state == State::Running) else {
            return Vec::new();
        };
        self.occurrences.remove(i);
        let record = Record { status: Some(status.to_string()), ..self.record(key, Event::RunFinished, now) };
        vec![Output::History(record)]
    }

    /// The occurrence whose prompt `prompt` is still open at `now`; a prompt past its deadline is already
    /// expired even before the next tick closes it.
    fn take_by_prompt(&mut self, prompt: u64, now: DateTime<Utc>) -> Result<Occurrence, Invalid> {
        let i = self
            .occurrences
            .iter()
            .position(|o| o.prompt.as_ref().is_some_and(|p| p.id == prompt && now < p.deadline))
            .ok_or(Invalid)?;
        Ok(self.occurrences.remove(i))
    }

    fn busy(&self, env: &Env) -> bool {
        env.run_active || self.occurrences.iter().any(|o| o.state == State::Running)
    }

    fn stamp(&self, t: DateTime<Utc>) -> String {
        t.with_timezone(&self.tz).to_rfc3339()
    }

    fn record(&self, key: &Key, event: Event, at: DateTime<Utc>) -> Record {
        Record {
            schedule: key.schedule.clone(),
            due: self.stamp(key.due),
            event,
            minutes: None,
            reason: None,
            run: None,
            status: None,
            at: self.stamp(at),
        }
    }

    fn history(&self, key: &Key, event: Event, at: DateTime<Utc>) -> Output {
        Output::History(self.record(key, event, at))
    }

    fn skipped(&self, key: &Key, reason: SkipReason, at: DateTime<Utc>) -> Output {
        Output::History(Record { reason: Some(reason), ..self.record(key, Event::Skipped, at) })
    }

    fn drop_occurrence(&self, o: Occurrence, reason: CloseReason, last: Option<Output>, out: &mut Vec<Output>) {
        if let Some(p) = &o.prompt {
            out.push(close(&o, p.id, reason));
        }
        out.extend(last);
    }

    fn advance_existing(&mut self, schedules: &[Schedule], env: &Env, out: &mut Vec<Output>) {
        let (running, rest): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.occurrences).into_iter().partition(|o| o.state == State::Running);
        self.occurrences = running;
        for mut o in rest {
            let active = schedules.iter().any(|s| s.id == o.key.schedule && s.enabled);
            if !active {
                self.drop_occurrence(o, CloseReason::Invalidated, None, out);
            } else if !(env.skill_ready)(&o.skill) {
                let last = self.skipped(&o.key, SkipReason::SkillNotReady, env.now);
                self.drop_occurrence(o, CloseReason::Invalidated, Some(last), out);
            } else if env.now >= o.window_end {
                let last = self.history(&o.key, Event::Missed, env.now);
                self.drop_occurrence(o, CloseReason::Expired, Some(last), out);
            } else {
                match o.state {
                    State::WaitingUnlock if !env.locked => self.gate(&mut o, env, out),
                    State::Queued if !self.busy(env) => self.gate(&mut o, env, out),
                    State::Postponed if env.now >= o.postponed_until => self.gate(&mut o, env, out),
                    State::Asking => self.advance_asking(&mut o, env, out),
                    _ => {}
                }
                self.occurrences.push(o);
            }
        }
    }

    fn advance_asking(&mut self, o: &mut Occurrence, env: &Env, out: &mut Vec<Output>) {
        if let Some(p) = &o.prompt {
            if env.now < p.deadline {
                return;
            }
            out.push(close(o, p.id, CloseReason::Expired));
            o.prompt = None;
            o.needs_idle = true;
        }
        let user_away = !o.needs_idle || env.idle >= self.config.idle_threshold;
        if !env.locked && !self.busy(env) && user_away {
            self.ask(o, env.now, out);
        }
    }

    fn ask(&mut self, o: &mut Occurrence, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let id = self.next_prompt;
        self.next_prompt += 1;
        let deadline = (now + self.config.ask_timeout).min(o.window_end);
        o.state = State::Asking;
        o.needs_idle = false;
        o.prompt = Some(OpenPrompt { id, deadline });
        out.push(Output::Ask {
            prompt: id,
            key: o.key.clone(),
            skill: o.skill.clone(),
            inputs: o.inputs.clone(),
            deadline,
        });
        out.push(self.history(&o.key, Event::Asking, now));
    }

    fn gate(&mut self, o: &mut Occurrence, env: &Env, out: &mut Vec<Output>) {
        if env.locked {
            self.settle(o, State::WaitingUnlock, Event::WaitingUnlock, env.now, out);
        } else if self.busy(env) {
            self.settle(o, State::Queued, Event::Queued, env.now, out);
        } else {
            self.ask(o, env.now, out);
        }
    }

    fn settle(&self, o: &mut Occurrence, state: State, event: Event, now: DateTime<Utc>, out: &mut Vec<Output>) {
        if o.state != state {
            o.state = state;
            out.push(self.history(&o.key, event, now));
        }
    }

    fn fire_due(&mut self, s: &Schedule, env: &Env, out: &mut Vec<Output>) {
        let now = env.now;
        let mark = *self.watermark.entry(s.id.clone()).or_insert(now);
        let Ok(cron) = s.cron() else { return };
        if !s.enabled || !(env.skill_ready)(&s.skill) {
            self.watermark.insert(s.id.clone(), mark.max(now));
            return;
        }
        let Ok(latest) = cron.find_previous_occurrence(&now.with_timezone(&self.tz), true) else { return };
        let latest_utc = latest.with_timezone(&Utc);
        if latest_utc <= mark {
            return;
        }
        let mut older = Vec::new();
        let mut cur = latest;
        while older.len() < MAX_MISSED_BACKFILL {
            let Ok(prev) = cron.find_previous_occurrence(&cur, false) else { break };
            if prev.with_timezone(&Utc) <= mark {
                break;
            }
            older.push(prev.with_timezone(&Utc));
            cur = prev;
        }
        for due in older.into_iter().rev() {
            let key = Key { schedule: s.id.clone(), due };
            out.push(self.history(&key, Event::Missed, now));
        }
        self.watermark.insert(s.id.clone(), latest_utc);

        let key = Key { schedule: s.id.clone(), due: latest_utc };
        let window = TimeDelta::minutes(s.wait_window_minutes.into());
        if now >= latest_utc + window {
            out.push(self.history(&key, Event::Missed, now));
            return;
        }
        self.supersede(&s.id, now, out);
        let mut o = Occurrence {
            key,
            skill: s.skill.clone(),
            inputs: s.inputs.clone(),
            window_end: latest_utc + window,
            state: State::Postponed,
            prompt: None,
            postponed_until: now,
            needs_idle: false,
        };
        self.gate(&mut o, env, out);
        self.occurrences.push(o);
    }

    fn supersede(&mut self, schedule: &str, now: DateTime<Utc>, out: &mut Vec<Output>) {
        for o in std::mem::take(&mut self.occurrences) {
            if o.key.schedule != schedule || o.state == State::Running {
                self.occurrences.push(o);
                continue;
            }
            let last = self.history(&o.key, Event::Missed, now);
            self.drop_occurrence(o, CloseReason::Superseded, Some(last), out);
        }
    }
}

fn close(o: &Occurrence, prompt: u64, reason: CloseReason) -> Output {
    Output::ClosePrompt { prompt, key: o.key.clone(), reason }
}
