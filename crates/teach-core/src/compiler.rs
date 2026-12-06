//! Biên dịch bản ghi → skill nháp, tất định, không model (FR-009…FR-012, FR-054).
use crate::fold;
use crate::i18n::{self, Lang, Msg};
use crate::model::parse::Answer;
use crate::model::prompt::{Question, label_this};
use crate::model::redact::Redactor;
use crate::model::{CallLog, Client, Outcome};
use crate::skill::{Action, At, Condition, FieldError, Launch, Scroll, Selector, Skill, Step, WindowMatch};
use crate::store::{Store, StoreError, UpdateError};
use crate::trace::{ClipOp, ClipSource, ElementInfo, Event, EventKind, Uncertain, WindowInfo, read_events, read_meta};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

const MAX_SLUG_LEN: usize = 56;
const MAX_LABEL_NAME: usize = 60;
const MAX_INTENT: usize = 120;
const CENTER: [f64; 2] = [0.5, 0.5];

#[derive(Debug, PartialEq)]
pub struct Compiled {
    pub skill_name: String,
    pub skill: Skill,
    pub revision: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CompileError {
    /// `events.jsonl`/`meta.yaml` đọc không được hoặc vi phạm contract; thư mục trace được giữ nguyên.
    Trace(String),
    /// Không có bước nào: không tạo skill, thư mục trace đã bị xoá (FR-054).
    NoSteps,
    Invalid(Vec<FieldError>),
    Store(StoreError),
}

impl From<StoreError> for CompileError {
    fn from(e: StoreError) -> Self {
        CompileError::Store(e)
    }
}

struct Built {
    step: Step,
    shots: Vec<String>,
    op: Option<ClipOp>,
    unknown_clip: bool,
}

/// Biên dịch `trace_dir` thành skill nháp trong `store`; nhãn bước tất định theo `lang`.
/// Trace được giữ khi có skill (`source_trace` = `meta.id`).
pub fn compile(store: &Store, trace_dir: &Path, lang: Lang) -> Result<Compiled, CompileError> {
    let mut events = read_events(&trace_dir.join("events.jsonl")).map_err(CompileError::Trace)?;
    events.sort_by_key(|e| e.t_ms);
    let built = build(&events, lang);
    if built.is_empty() {
        fs::remove_dir_all(trace_dir).map_err(|e| StoreError::Io(e.to_string()))?;
        return Err(CompileError::NoSteps);
    }
    let meta = read_meta(&trace_dir.join("meta.yaml")).map_err(CompileError::Trace)?;

    let base = slug(&meta.goal);
    let mut skill = Skill {
        version: 1,
        name: base.clone(),
        description: meta.goal,
        source_trace: Some(meta.id),
        confirmed: None,
        inputs: Vec::new(),
        steps: built.iter().map(|b| b.step.clone()).collect(),
    };
    skill.refresh_warnings();
    apply_clipboard_warnings(&mut skill, &built);
    let errs = skill.validate();
    if !errs.is_empty() {
        return Err(CompileError::Invalid(errs));
    }

    for n in 1u32.. {
        skill.name = if n == 1 { base.clone() } else { format!("{base}-{n}") };
        match store.create_skill(&skill.name, &skill) {
            Ok(_) => break,
            Err(StoreError::Conflict) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let skill_dir = store.skill_dir(&skill.name);
    if let Err(e) = copy_shots(trace_dir, &skill_dir.join("shots"), built.iter().flat_map(|b| &b.shots)) {
        let _ = fs::remove_dir_all(&skill_dir);
        return Err(e);
    }
    let (_, revision) = store.load_skill(&skill.name)?;
    Ok(Compiled { skill_name: skill.name.clone(), skill, revision })
}

fn apply_clipboard_warnings(skill: &mut Skill, built: &[Built]) {
    let mut copied = false;
    for (s, b) in skill.steps.iter_mut().zip(built) {
        s.warnings.retain(|w| w != "clipboard_external");
        let external = b.unknown_clip || (b.op == Some(ClipOp::Paste) && !copied);
        copied |= matches!(b.op, Some(ClipOp::Copy | ClipOp::Cut));
        if external {
            let at = s.warnings.iter().position(|w| w == "suggest_approval").unwrap_or(s.warnings.len());
            s.warnings.insert(at, "clipboard_external".into());
        }
    }
}

fn copy_shots<'a>(trace_dir: &Path, to: &Path, names: impl Iterator<Item = &'a String>) -> Result<(), CompileError> {
    let io = |e: std::io::Error| CompileError::Store(StoreError::Io(e.to_string()));
    fs::create_dir_all(to).map_err(io)?;
    for n in names {
        if Path::new(n).file_name().is_none_or(|f| f != n.as_str()) {
            continue;
        }
        let from = trace_dir.join("shots").join(n);
        if from.is_file() {
            fs::copy(&from, to.join(n)).map_err(io)?;
        }
    }
    Ok(())
}

fn slug(goal: &str) -> String {
    let mut s = String::new();
    for c in fold(goal).chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c);
        } else if !s.ends_with('-') {
            s.push('-');
        }
    }
    s.truncate(MAX_SLUG_LEN);
    let s = s.trim_matches('-');
    if s.is_empty() { "skill".into() } else { s.into() }
}

/// Chuỗi chứa `{{` không biểu diễn được trong skill v1 (không có escape): coi như không có.
fn clean(s: &str) -> &str {
    if s.contains("{{") { "" } else { s.trim() }
}

fn some(s: &str) -> Option<String> {
    let s = clean(s);
    (!s.is_empty()).then(|| s.to_string())
}

fn short(s: &str, max: usize) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).take(max).collect()
}

fn title_fragment(title: &str) -> Option<String> {
    let t = clean(title);
    let frag = t.rsplit_once(" - ").map(|(_, app)| app.trim()).filter(|a| !a.is_empty()).unwrap_or(t);
    some(frag)
}

fn window_match(w: &WindowInfo) -> WindowMatch {
    WindowMatch {
        process: clean(&w.process).to_string(),
        title_contains: title_fragment(&w.title),
        process_path: some(&w.process_path),
    }
}

fn rel(x: i32, y: i32, rect: [i32; 4]) -> Option<[f64; 2]> {
    let [rx, ry, w, h] = rect;
    if w <= 0 || h <= 0 {
        return None;
    }
    let f = |v: i32, o: i32, len: i32| {
        let frac = ((f64::from(v) - f64::from(o)) / f64::from(len)).clamp(0.0, 1.0);
        (frac * 10_000.0).round() / 10_000.0
    };
    Some([f(x, rx, w), f(y, ry, h)])
}

fn element_selector(name: &str, role: &str, automation_id: &str) -> Option<Selector> {
    if let Some(id) = some(automation_id) {
        return Some(Selector { automation_id: Some(id), ..Default::default() });
    }
    let (role, name) = (some(role)?, some(name)?);
    Some(Selector { role: Some(role), name: Some(name), ..Default::default() })
}

fn target_selectors(
    el: Option<&ElementInfo>,
    ocr: Option<&str>,
    xy: Option<[f64; 2]>,
    fallback: [f64; 2],
) -> Vec<Selector> {
    let mut out = Vec::new();
    if let Some(e) = el {
        if let Some(id) = some(&e.automation_id) {
            out.push(Selector { automation_id: Some(id), ..Default::default() });
        }
        if let (Some(role), Some(name)) = (some(&e.role), some(&e.name)) {
            out.push(Selector { role: Some(role), name: Some(name), ..Default::default() });
        }
    }
    if let Some(t) = ocr.and_then(some) {
        out.push(Selector { ocr_text: Some(t), ..Default::default() });
    }
    let at = el.and_then(|e| some(&e.role).map(|role| At { role, name: some(&e.name) }));
    match xy {
        Some(p) => out.push(Selector { xy_in_window: Some(p), at, ..Default::default() }),
        None if out.is_empty() => out.push(Selector { xy_in_window: Some(fallback), ..Default::default() }),
        None => {}
    }
    out
}

fn expect_from_state(state: &Event, before_title: &str, before_elems: &[Selector]) -> (Vec<Condition>, Vec<Selector>) {
    let EventKind::State { focused_title, new_elements, uncertain, .. } = &state.kind else {
        return Default::default();
    };
    if uncertain.contains(&Uncertain::State) {
        return Default::default();
    }
    let mut conds = Vec::new();
    let title = clean(focused_title);
    if !title.is_empty() && !fold(before_title).contains(&fold(title)) {
        conds.push(Condition::WindowTitleContains(title.to_string()));
    }
    let elems: Vec<Selector> =
        new_elements.iter().filter_map(|e| element_selector(&e.name, &e.role, &e.automation_id)).collect();
    let mut seen: Vec<&Selector> = Vec::new();
    for s in &elems {
        if !before_elems.contains(s) && !seen.contains(&s) {
            seen.push(s);
            conds.push(Condition::ElementExists(s.clone()));
        }
    }
    (conds, elems)
}

fn key_op(keys: &str) -> Option<ClipOp> {
    match keys.split_whitespace().collect::<String>().to_lowercase().as_str() {
        "ctrl+c" => Some(ClipOp::Copy),
        "ctrl+x" => Some(ClipOp::Cut),
        "ctrl+v" => Some(ClipOp::Paste),
        _ => None,
    }
}

/// Trần tổng thời gian gắn nhãn bằng model cho một skill (FR-011).
pub const LABEL_BUDGET: Duration = Duration::from_secs(120);

#[derive(serde::Serialize)]
struct LabelLogLine<'a> {
    step: u32,
    #[serde(flatten)]
    call: &'a CallLog,
}

/// Gắn nhãn nền sau khi skill nháp đã được trả (FR-011): mỗi bước tối đa 1 lời gọi (+1 hỏi lại), chỉ gửi bước đó.
/// Chỉ đặt `intent` khi bước cùng `id` còn và `intent` vẫn bằng nhãn tất định lúc bắt đầu; không đụng trường khác.
/// Skill bị xoá → dừng ngay. Lỗi model → giữ nhãn tất định và dừng (các bước sau cũng sẽ lỗi). Trả số bước đã đổi nhãn.
pub fn label_steps(
    store: &Store,
    name: &str,
    client: &Client,
    lang: Lang,
    budget: Duration,
) -> Result<usize, StoreError> {
    let started = Instant::now();
    let (skill, _) = store.load_skill(name)?;
    let typed = skill
        .steps
        .iter()
        .filter_map(|s| s.text.as_deref())
        .flat_map(|t| t.split("{{").map(|p| p.rsplit("}}").next().unwrap_or(p)));
    let examples = skill.inputs.iter().map(|i| i.example.as_str());
    let redactor = Redactor::new(typed.chain(examples).collect::<Vec<_>>(), []);
    let mut changed = 0;
    for step in &skill.steps {
        if started.elapsed() >= budget {
            break;
        }
        let deterministic = step.intent.clone();
        let mut calls = Vec::new();
        let outcome = client.ask(&Question::Label { this: label_this(step), lang }, &redactor, &mut |c| calls.push(c));
        struct Unchanged;
        let updated = match &outcome {
            Ok(Outcome::Answer(Answer::Intent(intent))) => match store.update_skill(name, |s| {
                let st =
                    s.steps.iter_mut().find(|st| st.id == step.id && st.intent == deterministic).ok_or(Unchanged)?;
                st.intent = intent.clone();
                Ok(())
            }) {
                Ok(_) => true,
                Err(UpdateError::Apply(Unchanged)) => false,
                Err(UpdateError::Store(StoreError::NotFound)) => return Ok(changed),
                Err(UpdateError::Store(e)) => return Err(e),
            },
            _ => false,
        };
        if !store.skill_path(name).is_file() {
            return Ok(changed);
        }
        for call in &calls {
            store.append_jsonl(&store.label_log_path(name), &LabelLogLine { step: step.id, call })?;
        }
        changed += usize::from(updated);
        if outcome.is_err() {
            break;
        }
    }
    Ok(changed)
}

fn new_step(id: u32, intent: String, action: Action, window: WindowMatch) -> Step {
    Step {
        id,
        intent,
        action,
        window: Some(window),
        target: None,
        text: None,
        keys: None,
        scroll: None,
        wait_ms: None,
        launch: None,
        expect: Vec::new(),
        approval: false,
        repeat_safe: false,
        double: false,
        skip_if: None,
        warnings: Vec::new(),
    }
}

fn build(events: &[Event], lang: Lang) -> Vec<Built> {
    let mut clip: HashMap<u64, ClipOp> = HashMap::new();
    let mut states: HashMap<u64, &Event> = HashMap::new();
    for e in events {
        match &e.kind {
            EventKind::Clipboard { op, source, cause_t_ms } if *source != ClipSource::Unknown => {
                clip.insert(*cause_t_ms, *op);
            }
            EventKind::State { after_t_ms, .. } => {
                states.entry(*after_t_ms).or_insert(e);
            }
            _ => {}
        }
    }

    let mut out: Vec<Built> = Vec::new();
    let mut seen_apps: HashSet<String> = HashSet::new();
    let mut last_window: Option<WindowInfo> = None;
    let mut last_click: Option<(String, [f64; 2])> = None;
    let mut prev_elems: Vec<Selector> = Vec::new();
    let mut elems_before_last: Vec<Selector> = Vec::new();
    let mut pending_unknown_clip = false;

    for e in events {
        if let Some(w) = &e.window
            && seen_apps.is_empty()
        {
            seen_apps.insert(w.process.to_lowercase());
        }
        let (c, action, point) = match &e.kind {
            EventKind::WindowFocus {} => {
                if let Some(w) = &e.window {
                    last_window = Some(w.clone());
                }
                continue;
            }
            EventKind::Clipboard { op: ClipOp::Paste, source: ClipSource::Unknown, .. } => {
                pending_unknown_clip = true;
                continue;
            }
            EventKind::Clipboard { .. } | EventKind::State { .. } => continue,
            EventKind::Click { x, y, c, .. } => (c, Action::Click, Some((*x, *y))),
            EventKind::Scroll { x, y, c, .. } => (c, Action::Scroll, Some((*x, *y))),
            EventKind::Type { c, .. } => (c, Action::Type, None),
            EventKind::Hotkey { c, .. } => (c, Action::Hotkey, None),
        };
        let first_click = match &e.kind {
            EventKind::Click { double: true, .. }
                if out.last().is_some_and(|b| b.step.action == Action::Click && !b.step.double) =>
            {
                prev_elems = std::mem::take(&mut elems_before_last);
                out.pop()
            }
            _ => None,
        };
        let Some(window) = e.window.clone().or_else(|| last_window.clone()) else { continue };
        last_window = Some(window.clone());
        let process = window.process.to_lowercase();

        if seen_apps.insert(process.clone())
            && let Some(path) = some(&window.process_path)
        {
            let wm = WindowMatch {
                process: clean(&window.process).to_string(),
                title_contains: None,
                process_path: Some(path.clone()),
            };
            let intent = i18n::text(lang, &Msg::Launch { app: short(clean(&window.process), MAX_LABEL_NAME) });
            let mut step = new_step(out.len() as u32 + 1, intent, Action::Launch, wm);
            step.launch = Some(Launch { path, args: Vec::new() });
            step.expect = vec![Condition::FocusedProcess(clean(&window.process).to_string())];
            out.push(Built { step, shots: Vec::new(), op: None, unknown_clip: false });
        }

        let el = c.element.as_ref().filter(|_| !c.uncertain.contains(&Uncertain::Element));
        let ocr = c.ocr_text.as_deref();
        let xy = point.and_then(|(x, y)| rel(x, y, window.rect));
        let fallback = last_click.as_ref().filter(|(p, _)| *p == process).map_or(CENTER, |(_, xy)| *xy);
        if action == Action::Click
            && let Some(p) = xy
        {
            last_click = Some((process.clone(), p));
        }

        let name = el
            .and_then(|e| some(&e.name).or_else(|| some(&e.automation_id)))
            .or_else(|| ocr.and_then(some))
            .map(|n| short(&n, MAX_LABEL_NAME));
        let wm = window_match(&window);
        let mut step = new_step(out.len() as u32 + 1, String::new(), action, wm);
        step.double = first_click.is_some();
        let msg = match (&e.kind, action) {
            (EventKind::Type { text, secret, .. }, _) => {
                let typed = match text.as_deref() {
                    Some(t) if !*secret && !t.contains("{{") => t,
                    _ => "",
                };
                step.text = Some(typed.to_string());
                Msg::TypeInto { name: name.unwrap_or_else(|| "?".into()) }
            }
            (EventKind::Hotkey { keys, .. }, _) => {
                step.keys = Some(keys.clone());
                Msg::Press { keys: short(keys, MAX_LABEL_NAME) }
            }
            (EventKind::Scroll { dx, dy, .. }, _) => {
                step.scroll = Some(Scroll { dx: *dx, dy: *dy });
                let name = name.or_else(|| title_fragment(&window.title)).unwrap_or_else(|| window.process.clone());
                Msg::Scroll { name: short(&name, MAX_LABEL_NAME) }
            }
            _ => match name {
                Some(name) => Msg::Click { name, role: el.and_then(|e| some(&e.role)).unwrap_or_else(|| "OCR".into()) },
                None => {
                    let [px, py] = xy.unwrap_or(CENTER);
                    Msg::ClickAt { x_pct: (px * 100.0).round() as u32, y_pct: (py * 100.0).round() as u32 }
                }
            },
        };
        step.intent = short(&i18n::text(lang, &msg), MAX_INTENT);
        if matches!(action, Action::Click | Action::Type | Action::Scroll) {
            step.target = Some(target_selectors(el, ocr, xy, fallback));
        }

        let state = states.get(&e.t_ms).filter(|_| !c.uncertain.contains(&Uncertain::State));
        let (expect, elems) = state.map_or_else(Default::default, |s| expect_from_state(s, &window.title, &prev_elems));
        step.expect = expect;
        elems_before_last = std::mem::replace(&mut prev_elems, elems);

        let op = clip.get(&e.t_ms).copied().or_else(|| step.keys.as_deref().and_then(key_op));
        let (first_shots, first_unknown_clip) =
            first_click.map_or_else(Default::default, |b| (b.shots, b.unknown_clip));
        let shots = first_shots
            .into_iter()
            .chain(c.shot_before.iter().filter(|_| !c.uncertain.contains(&Uncertain::ShotBefore)).cloned())
            .chain(c.shot_after.iter().cloned())
            .collect();
        let unknown_clip = std::mem::take(&mut pending_unknown_clip) || first_unknown_clip;
        out.push(Built { step, shots, op, unknown_clip });
    }
    out
}
