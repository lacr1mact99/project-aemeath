use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use teach_core::engine::{
    Choice, Command, Engine, EngineError, Event, PromptKind, RecordingState, Reply, RunFinished, Secret, Trigger,
    UserPrompt,
};
use teach_core::eval::Report;
use teach_core::i18n::Lang;
use teach_core::model::parse::{self, Kind};
use teach_core::model::prompt::{self, Question};
use teach_core::model::redact::Redactor;
use teach_core::model::{Client, Purpose, Thinking};
use teach_core::recorder::{PauseReason, Warning};
use teach_core::runner::Outcome;
use teach_core::skill::Status;
use teach_core::store::Store;
use teach_core::trace::StopReason;
use windows::Win32::System::Console::{
    CONSOLE_MODE, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
};

const USAGE: &str = "\
teach record \"<goal>\"
teach run <skill> [--input k=v]... [--trial] [--no-model] [--corrupt-step <step>] [--inject-dialog-at <step>]
teach skill list | show <skill> | patches <skill> [--keep|--undo <patch_id>]
teach skill set <skill> <step> [--approval on|off] [--repeat-safe on|off]
teach skill param <skill> <step> --from <i> --to <j> --name <n> [--description <d>] [--example <e>]
teach skill secret <skill> <step> --key <k>
teach skill confirm <skill> <run_id>
teach config set-model --url <u> --name <n> [--allow-plain-http] | set-key | accept-notice
teach secret set <key>
teach eval [--cases <file>] [--publish]
teach bench <dir> --mode 1|2|3
teach probe-model
teach schedule list | add | rm | history | watch";

#[derive(Debug, PartialEq)]
enum Cli {
    Record {
        goal: String,
    },
    Run {
        skill: String,
        inputs: Vec<(String, String)>,
        trial: bool,
        no_model: bool,
        corrupt_step: Option<u32>,
        inject_dialog_at: Option<u32>,
    },
    SkillList,
    SkillShow {
        skill: String,
    },
    SkillPatches {
        skill: String,
        keep: Option<String>,
        undo: Option<String>,
    },
    SkillSet {
        skill: String,
        step: u32,
        approval: Option<bool>,
        repeat_safe: Option<bool>,
    },
    SkillParam {
        skill: String,
        step: u32,
        from: u32,
        to: u32,
        name: String,
        description: Option<String>,
        example: Option<String>,
    },
    SkillSecret {
        skill: String,
        step: u32,
        key: String,
    },
    SkillConfirm {
        skill: String,
        run_id: String,
    },
    ConfigSetModel {
        url: String,
        name: String,
        allow_plain_http: bool,
    },
    ConfigSetKey,
    ConfigAcceptNotice,
    SecretSet {
        key: String,
    },
    Eval {
        cases: Option<String>,
        publish: bool,
    },
    Bench {
        dir: String,
        mode: u8,
    },
    ProbeModel,
    Schedule {
        sub: String,
        args: Vec<String>,
    },
}

struct Args(Vec<String>);

impl Args {
    fn flag(&mut self, name: &str) -> bool {
        let before = self.0.len();
        self.0.retain(|a| a != name);
        before != self.0.len()
    }

    fn opt(&mut self, name: &str) -> Result<Option<String>, String> {
        let Some(i) = self.0.iter().position(|a| a == name) else { return Ok(None) };
        if i + 1 >= self.0.len() {
            return Err(format!("{name} needs a value"));
        }
        let v = self.0.remove(i + 1);
        self.0.remove(i);
        Ok(Some(v))
    }

    fn opts(&mut self, name: &str) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        while let Some(v) = self.opt(name)? {
            out.push(v);
        }
        Ok(out)
    }

    fn req(&mut self, name: &str) -> Result<String, String> {
        self.opt(name)?.ok_or_else(|| format!("missing {name}"))
    }

    fn positional<const N: usize>(self) -> Result<[String; N], String> {
        if let Some(f) = self.0.iter().find(|a| a.starts_with("--")) {
            return Err(format!("unknown option {f}"));
        }
        let n = self.0.len();
        self.0.try_into().map_err(|_| format!("expected {N} argument(s), got {n}"))
    }
}

fn num<T: std::str::FromStr>(s: &str, what: &str) -> Result<T, String> {
    s.parse().map_err(|_| format!("{what}: not a number: {s}"))
}

fn on_off(v: Option<String>, what: &str) -> Result<Option<bool>, String> {
    v.map(|s| match s.as_str() {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(format!("{what}: expected on|off")),
    })
    .transpose()
}

fn parse(argv: Vec<String>) -> Result<Cli, String> {
    let mut it = argv.into_iter();
    let cmd = it.next().ok_or("missing command")?;
    let sub = |it: &mut std::vec::IntoIter<String>| it.next().ok_or_else(|| format!("{cmd}: missing subcommand"));
    let cli = match cmd.as_str() {
        "record" => {
            let [goal] = Args(it.collect()).positional()?;
            Cli::Record { goal }
        }
        "run" => {
            let mut a = Args(it.collect());
            let inputs = a
                .opts("--input")?
                .into_iter()
                .map(|kv| {
                    kv.split_once('=')
                        .map(|(k, v)| (k.to_owned(), v.to_owned()))
                        .ok_or(format!("--input {kv}: expected k=v"))
                })
                .collect::<Result<_, _>>()?;
            let trial = a.flag("--trial");
            let no_model = a.flag("--no-model");
            let corrupt_step = a.opt("--corrupt-step")?.map(|s| num(&s, "--corrupt-step")).transpose()?;
            let inject_dialog_at = a.opt("--inject-dialog-at")?.map(|s| num(&s, "--inject-dialog-at")).transpose()?;
            let [skill] = a.positional()?;
            Cli::Run { skill, inputs, trial, no_model, corrupt_step, inject_dialog_at }
        }
        "skill" => {
            let s = sub(&mut it)?;
            let mut a = Args(it.collect());
            match s.as_str() {
                "list" => {
                    a.positional::<0>()?;
                    Cli::SkillList
                }
                "show" => {
                    let [skill] = a.positional()?;
                    Cli::SkillShow { skill }
                }
                "patches" => {
                    let keep = a.opt("--keep")?;
                    let undo = a.opt("--undo")?;
                    if keep.is_some() && undo.is_some() {
                        return Err("--keep and --undo are exclusive".into());
                    }
                    let [skill] = a.positional()?;
                    Cli::SkillPatches { skill, keep, undo }
                }
                "set" => {
                    let approval = on_off(a.opt("--approval")?, "--approval")?;
                    let repeat_safe = on_off(a.opt("--repeat-safe")?, "--repeat-safe")?;
                    let [skill, step] = a.positional()?;
                    Cli::SkillSet { skill, step: num(&step, "step")?, approval, repeat_safe }
                }
                "param" => {
                    let from = num(&a.req("--from")?, "--from")?;
                    let to = num(&a.req("--to")?, "--to")?;
                    let name = a.req("--name")?;
                    let description = a.opt("--description")?;
                    let example = a.opt("--example")?;
                    let [skill, step] = a.positional()?;
                    Cli::SkillParam { skill, step: num(&step, "step")?, from, to, name, description, example }
                }
                "secret" => {
                    let key = a.req("--key")?;
                    let [skill, step] = a.positional()?;
                    Cli::SkillSecret { skill, step: num(&step, "step")?, key }
                }
                "confirm" => {
                    let [skill, run_id] = a.positional()?;
                    Cli::SkillConfirm { skill, run_id }
                }
                _ => return Err(format!("skill {s}: unknown subcommand")),
            }
        }
        "config" => {
            let s = sub(&mut it)?;
            let mut a = Args(it.collect());
            match s.as_str() {
                "set-model" => {
                    let url = a.req("--url")?;
                    let name = a.req("--name")?;
                    let allow_plain_http = a.flag("--allow-plain-http");
                    a.positional::<0>()?;
                    Cli::ConfigSetModel { url, name, allow_plain_http }
                }
                "set-key" => {
                    a.positional::<0>()?;
                    Cli::ConfigSetKey
                }
                "accept-notice" => {
                    a.positional::<0>()?;
                    Cli::ConfigAcceptNotice
                }
                _ => return Err(format!("config {s}: unknown subcommand")),
            }
        }
        "secret" => match sub(&mut it)?.as_str() {
            "set" => {
                let [key] = Args(it.collect()).positional()?;
                Cli::SecretSet { key }
            }
            s => return Err(format!("secret {s}: unknown subcommand")),
        },
        "eval" => {
            let mut a = Args(it.collect());
            let cases = a.opt("--cases")?;
            let publish = a.flag("--publish");
            a.positional::<0>()?;
            Cli::Eval { cases, publish }
        }
        "bench" => {
            let mut a = Args(it.collect());
            let mode = num(&a.req("--mode")?, "--mode")?;
            if !(1..=3).contains(&mode) {
                return Err("--mode: expected 1|2|3".into());
            }
            let [dir] = a.positional()?;
            Cli::Bench { dir, mode }
        }
        "probe-model" => {
            Args(it.collect()).positional::<0>()?;
            Cli::ProbeModel
        }
        "schedule" => {
            let s = sub(&mut it)?;
            if !["list", "add", "rm", "history", "watch"].contains(&s.as_str()) {
                return Err(format!("schedule {s}: unknown subcommand"));
            }
            Cli::Schedule { sub: s, args: it.collect() }
        }
        _ => return Err(format!("{cmd}: unknown command")),
    };
    Ok(cli)
}

fn t(lang: Lang, vi: &'static str, en: &'static str) -> &'static str {
    if lang == Lang::Vi { vi } else { en }
}

fn stdin_is_console() -> bool {
    let mut mode = CONSOLE_MODE(0);
    // SAFETY: handle chuẩn của tiến trình; `mode` sống qua lời gọi.
    unsafe { GetStdHandle(STD_INPUT_HANDLE).is_ok_and(|h| GetConsoleMode(h, &mut mode).is_ok()) }
}

fn read_line() -> Option<String> {
    let mut s = String::new();
    match io::stdin().lock().read_line(&mut s) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(s.trim_end_matches(['\r', '\n']).to_owned()),
    }
}

fn read_secret_line() -> Option<String> {
    let mut mode = CONSOLE_MODE(0);
    // SAFETY: handle chuẩn của tiến trình; chế độ cũ được khôi phục ngay sau khi đọc.
    let console = unsafe { GetStdHandle(STD_INPUT_HANDLE).ok().filter(|h| GetConsoleMode(*h, &mut mode).is_ok()) };
    if let Some(h) = console {
        unsafe { _ = SetConsoleMode(h, mode & !ENABLE_ECHO_INPUT) };
    }
    let line = read_line();
    if let Some(h) = console {
        unsafe { _ = SetConsoleMode(h, mode) };
        eprintln!();
    }
    line.filter(|s| !s.is_empty())
}

fn print_prompt(lang: Lang, p: &UserPrompt) {
    let deadline = p.deadline.map(|d| d.format(" (%H:%M)").to_string()).unwrap_or_default();
    eprintln!("[{}] {}{deadline}", p.id, p.kind.code());
    if !p.context.is_null() {
        eprintln!("{}", serde_json::to_string_pretty(&p.context).unwrap_or_default());
    }
    eprint!("{} ({}): ", t(lang, "Chọn", "Choose"), p.choices.join(" / "));
    _ = io::stderr().flush();
}

#[derive(Debug, PartialEq)]
enum UiNote {
    RecordingStopped,
    TraceCleanupDone,
    RunFinished(RunFinished),
}

fn print_run_line(line: &serde_json::Value) {
    match line["type"].as_str() {
        Some("step") => {
            let reason = line["reason"].as_str().map(|r| format!(" ({r})")).unwrap_or_default();
            eprintln!("  #{:<3} {}{reason}", line["step"], line["result"].as_str().unwrap_or(""));
        }
        Some("late_effect_possible") => eprintln!("  ! late_effect_possible: {}", line["op"].as_str().unwrap_or("")),
        _ => {}
    }
}

fn print_recording(lang: Lang, state: RecordingState, recorded_ms: u64) {
    let secs = recorded_ms / 1000;
    match state {
        RecordingState::Recording => eprintln!("● {} ({secs}s)", t(lang, "Đang ghi", "Recording")),
        RecordingState::Paused(PauseReason::User) => eprintln!("‖ {} ({secs}s)", t(lang, "Tạm dừng", "Paused")),
        RecordingState::Paused(PauseReason::SessionLocked) => {
            eprintln!(
                "‖ {} ({secs}s)",
                t(lang, "Tạm dừng: phiên bị khoá / màn hình bảo mật", "Paused: session locked / secure desktop")
            )
        }
        RecordingState::Stopped(reason) => {
            let why = match reason {
                StopReason::User => t(lang, "theo yêu cầu", "by request"),
                StopReason::TimeLimit => t(lang, "đủ 10 phút", "10-minute limit"),
                StopReason::DiskFull => t(lang, "ổ đĩa sắp đầy", "disk almost full"),
                StopReason::InputGuardLost => t(lang, "mất theo dõi bàn phím/chuột", "lost the keyboard/mouse hook"),
            };
            eprintln!("■ {}: {why}", t(lang, "Đã dừng ghi", "Recording stopped"));
        }
    }
}

fn print_warning(lang: Lang, kind: Warning, t_ms: u64) {
    let text = match kind {
        Warning::CoordinatesOnly => t(
            lang,
            "chỉ ghi được vị trí bấm (không đọc được tên phần tử)",
            "only the click position was recorded (no element name)",
        ),
        Warning::TextNotRecorded => t(
            lang,
            "ô bí mật hoặc không xác định: không ghi chữ đã gõ",
            "secret or unknown field: typed text not recorded",
        ),
        Warning::TargetElevated => t(
            lang,
            "ứng dụng chạy quyền Administrator: không ghi thao tác trên nó",
            "app runs as Administrator: actions on it are not recorded",
        ),
    };
    eprintln!("  ! {:>4}s {text}", t_ms / 1000);
}

/// `trace_cleanup` (FR-054): hỏi y/N; không phải console / stdin đóng → giữ.
fn answer_trace_cleanup(engine: &Engine, lang: Lang, p: &UserPrompt, interactive: bool) {
    let delete = interactive && {
        eprint!("{} [y/N]: ", t(lang, "Xoá bản ghi gốc ngay?", "Delete the original recording now?"));
        _ = io::stderr().flush();
        read_line().is_some_and(|l| matches!(l.trim().to_lowercase().as_str(), "y" | "yes" | "c" | "có"))
    };
    let choice = if delete { Choice::Delete } else { Choice::Keep };
    _ = engine.call(Command::AnswerPrompt { id: p.id, choice });
}

/// FR-050: stdin không phải console hoặc đã đóng → không bao giờ đồng ý, báo `no_responder` cho lõi.
fn console_responder(engine: Engine, events: Receiver<Event>, ui: Sender<UiNote>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let lang = engine.settings().language;
        let interactive = stdin_is_console();
        for ev in events {
            let p = match ev {
                Event::Prompt(p) => p,
                Event::RecordingState { state, recorded_ms } => {
                    print_recording(lang, state, recorded_ms);
                    if matches!(state, RecordingState::Stopped(_)) {
                        _ = ui.send(UiNote::RecordingStopped);
                    }
                    continue;
                }
                Event::RecordingWarning { kind, t_ms } => {
                    print_warning(lang, kind, t_ms);
                    continue;
                }
                Event::RunLog { line, .. } => {
                    print_run_line(&line);
                    continue;
                }
                Event::RunFinished(f) => {
                    _ = ui.send(UiNote::RunFinished(f));
                    continue;
                }
                _ => continue,
            };
            if p.kind == PromptKind::TraceCleanup {
                answer_trace_cleanup(&engine, lang, &p, interactive);
                _ = ui.send(UiNote::TraceCleanupDone);
                continue;
            }
            if !interactive {
                engine.no_responder(p.id);
                continue;
            }
            // ponytail: đọc stdin chặn; prompt hết hạn trong lúc chờ thì câu trả lời sau đó nhận `invalid`. Cần đọc không chặn nếu CLI phải đóng hộp hỏi ngay khi có prompt_closed.
            loop {
                print_prompt(lang, &p);
                let Some(line) = read_line() else {
                    engine.no_responder(p.id);
                    break;
                };
                let Some(choice) = Choice::parse(&line).filter(|c| p.kind.allows(*c)) else { continue };
                if engine.call(Command::AnswerPrompt { id: p.id, choice }).is_err() {
                    eprintln!("{}", t(lang, "Yêu cầu này đã đóng.", "This request is already closed."));
                }
                break;
            }
        }
    })
}

fn status_code(s: Option<Status>) -> &'static str {
    match s {
        Some(Status::Ready) => "ready",
        Some(Status::Draft) => "draft",
        None => "invalid",
    }
}

fn exec(engine: &Engine, cli: Cli, ui: &Receiver<UiNote>) -> Result<ExitCode, EngineError> {
    let lang = engine.settings().language;
    match cli {
        Cli::Record { goal } => {
            let h = engine.settings().hotkeys;
            engine.call(Command::StartRecording { goal })?;
            eprintln!(
                "{} {} · {} {}",
                h.record_pause,
                t(lang, "tạm dừng/tiếp tục", "pause/resume"),
                h.record_stop,
                t(lang, "dừng và tạo skill", "stop and build the skill")
            );
            while ui.recv().is_ok_and(|n| n != UiNote::RecordingStopped) {}
            return match engine.call(Command::StopRecording)? {
                Reply::Text(name) => {
                    while ui.recv().is_ok_and(|n| n != UiNote::TraceCleanupDone) {}
                    println!("{name}");
                    Ok(ExitCode::SUCCESS)
                }
                _ => {
                    eprintln!(
                        "{}",
                        t(lang, "Không có bước nào — không tạo skill.", "No steps — no skill was created.")
                    );
                    Ok(ExitCode::from(3))
                }
            };
        }
        Cli::Run { skill, inputs, trial, no_model: _, corrupt_step: None, inject_dialog_at: None } => {
            let trigger = if trial { Trigger::Trial } else { Trigger::Manual };
            let reply = engine.call(Command::StartRun {
                name: skill.clone(),
                inputs: inputs.into_iter().collect(),
                trigger,
            })?;
            let Reply::Text(run_id) = reply else { return Ok(ExitCode::from(1)) };
            eprintln!(
                "run {run_id} · {} {}",
                engine.settings().hotkeys.emergency_stop,
                t(lang, "dừng khẩn cấp", "emergency stop")
            );
            let f = loop {
                match ui.recv() {
                    Ok(UiNote::RunFinished(f)) if f.run_id == run_id => break f,
                    Ok(_) => {}
                    Err(_) => return Ok(ExitCode::from(1)),
                }
            };
            let reason = f.outcome.reason().map(|r| format!(": {r}")).unwrap_or_default();
            println!("{} {}{reason}", run_id, f.outcome.status());
            if !f.late_effects.is_empty() {
                eprintln!(
                    "{} {}",
                    t(
                        lang,
                        "Kiểm tra ứng dụng đích — lệnh có thể còn tác dụng muộn:",
                        "Check the target app — these commands may still take effect:"
                    ),
                    f.late_effects.join(", ")
                );
            }
            if f.pending_patches > 0 {
                eprintln!("{}: {}", t(lang, "Tự vá chờ duyệt", "Self-patches to review"), f.pending_patches);
            }
            // ponytail: hỏi xác nhận sẵn sàng ngay trong lệnh chạy thử chờ `confirm_trial` (T050); tới đó in lệnh xác nhận.
            if f.trial && f.outcome == Outcome::Succeeded {
                eprintln!("teach skill confirm {skill} {run_id}");
            }
            return Ok(ExitCode::from(match f.outcome {
                Outcome::Succeeded => 0,
                Outcome::Failed(_) => 1,
                Outcome::Cancelled(_) => 2,
            }));
        }
        Cli::Bench { dir, mode: 1 } => {
            let root =
                std::env::temp_dir().join(format!("teach-bench-{}", chrono::Local::now().format("%Y%m%d-%H%M%S")));
            let rows =
                teach_core::bench::mode1(std::path::Path::new(&dir), &root, None, teach_core::engine::WORKER_LOCK)
                    .map_err(|m| EngineError {
                        code: teach_core::i18n::ErrorCode::Io,
                        message: m,
                        fields: Vec::new(),
                    })?;
            print!("{}", teach_core::bench::table(&rows));
            eprintln!("logs: {}", root.join("runs").display());
            return Ok(ExitCode::from(if teach_core::bench::passes_mode1(&rows) { 0 } else { 1 }));
        }
        Cli::SkillList => {
            if let Reply::Skills(list) = engine.call(Command::ListSkills)? {
                for s in list {
                    println!("{:<32} {:<8} {:>3}  {}", s.name, status_code(s.status), s.steps, s.description);
                }
            }
        }
        Cli::SkillShow { skill } => {
            if let Reply::Skill { skill, revision } = engine.call(Command::GetSkill { name: skill })? {
                println!("# status: {}  revision: {revision}", status_code(Some(skill.status())));
                match skill.to_yaml() {
                    Ok(yaml) => print!("{yaml}"),
                    Err(e) => {
                        eprintln!("teach: {e}");
                        return Ok(ExitCode::from(1));
                    }
                }
            }
        }
        Cli::ConfigSetModel { url, name, allow_plain_http } => {
            let mut s = engine.settings();
            s.model.base_url = url;
            s.model.name = name;
            s.model.allow_plain_http = allow_plain_http;
            engine.call(Command::SaveSettings(Box::new(s)))?;
        }
        Cli::ConfigSetKey => {
            eprint!("API key: ");
            let Some(v) = read_secret_line() else { return Ok(ExitCode::from(1)) };
            engine.call(Command::SetApiKey(Secret(v)))?;
        }
        Cli::ConfigAcceptNotice => {
            if let Reply::Text(notice) = engine.call(Command::DataNotice)? {
                eprintln!(
                    "{notice}
"
                );
            }
            eprint!("{}", t(lang, "Gõ yes để chấp nhận: ", "Type yes to accept: "));
            _ = io::stderr().flush();
            if !stdin_is_console() || read_line().as_deref().map(str::trim) != Some("yes") {
                eprintln!("{}", t(lang, "Chưa chấp nhận.", "Not accepted."));
                return Ok(ExitCode::from(1));
            }
            engine.call(Command::AcceptDataNotice)?;
        }
        Cli::Eval { cases, publish } => {
            let extra = match cases {
                Some(path) => match std::fs::read_to_string(&path) {
                    Ok(text) => Some((path, text)),
                    Err(e) => {
                        eprintln!("teach: {path}: {e}");
                        return Ok(ExitCode::from(1));
                    }
                },
                None => None,
            };
            let report = engine.run_eval(extra)?;
            print_report(&report);
            if publish {
                if !report.publishable() {
                    eprintln!(
                        "teach: --publish needs the built-in set only (no --cases, no eval\\*.jsonl) and >= 90% in total and per kind"
                    );
                    return Ok(ExitCode::from(1));
                }
                let json = serde_json::to_string_pretty(&report).unwrap_or_default();
                let repo = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/eval"));
                let path = if repo.is_dir() {
                    repo.join("last_result.json")
                } else {
                    std::path::PathBuf::from("last_result.json")
                };
                if let Err(e) = std::fs::write(
                    &path,
                    json + "
",
                ) {
                    eprintln!("teach: {}: {e}", path.display());
                    return Ok(ExitCode::from(1));
                }
                println!("published: {}", path.display());
                if !repo.is_dir() {
                    println!("copy it to crates/teach-core/assets/eval/last_result.json in the repo");
                }
            }
            if !report.passes() {
                return Ok(ExitCode::from(1));
            }
        }
        Cli::ProbeModel => {
            let client = Client::from_settings(&engine.settings().model, Purpose::Synthetic)
                .map_err(|e| engine.model_error(e))?;
            if !probe(&client) {
                return Ok(ExitCode::from(1));
            }
        }
        Cli::SecretSet { key } => {
            eprint!("{key}: ");
            let Some(v) = read_secret_line() else { return Ok(ExitCode::from(1)) };
            engine.call(Command::SetSecret { key, value: Secret(v) })?;
        }
        other => {
            eprintln!(
                "{}: {other:?}",
                t(
                    lang,
                    "Lệnh này chưa có trong bản lõi hiện tại",
                    "This command is not available in this core build yet"
                )
            );
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_report(r: &Report) {
    let s = &r.scores;
    println!("model: {}  fingerprint: {}  release_set: {}", r.model_name, r.fingerprint, r.release_set);
    println!(
        "pick_element {:>5.1}%  diagnose {:>5.1}%  label_step {:>5.1}%  total {:>5.1}%",
        s.pick_element * 100.0,
        s.diagnose * 100.0,
        s.label_step * 100.0,
        s.total * 100.0
    );
    for c in r.cases.iter().filter(|c| !c.ok) {
        println!("  fail: {}", c.id);
    }
    println!("{}", if r.passes() { "PASS" } else { "FAIL" });
}

const PROBE_QUESTION: &str = "STEP: Click the Save button
ACTION: click
WINDOW: \"Report - Editor\" (editor.exe)
RECORDED TARGET: role=Button name=\"Save\" automation_id=btnSave
CANDIDATES:
1. Button \"Save draft\" id=btnDraft [enabled]
2. Button \"Save\" id=btnSave2 [enabled]
3. Button \"Close\" id=btnClose [enabled]";

fn percentile(sorted: &[u64], p: f64) -> u64 {
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted.get(rank.clamp(1, sorted.len().max(1)) - 1).copied().unwrap_or(0)
}

/// Phép đo M0 0.10 thay spike T012: nội dung cố định tổng hợp (FR-037), không ghi log nội dung.
fn probe(client: &Client) -> bool {
    const N: usize = 20;
    let user = format!(
        "{PROBE_QUESTION}
{}",
        prompt::answer_line(Kind::PickElement)
    );
    let Some(built) = prompt::build(&Question::Raw { kind: Kind::PickElement, user }, &Redactor::default()) else {
        return false;
    };
    let compat = client.test_connection();
    let schema = serde_json::json!({"type": "json_schema", "json_schema": {"name": "pick", "strict": true, "schema": {
        "type": "object", "properties": {"choice": {"type": "integer", "minimum": 1, "maximum": 3}}, "required": ["choice"], "additionalProperties": false}}});
    let json_schema = client
        .send(&built.messages, Some(schema))
        .ok()
        .and_then(|r| r.content.ok())
        .is_some_and(|c| parse::parse(Kind::PickElement, &c, 3).is_ok());
    let (mut ok, mut ms, mut thinking) = (0, Vec::new(), Thinking::None);
    for i in 1..=N {
        match client.send(&built.messages, None) {
            Ok(r) => {
                ms.push(r.ms);
                if r.thinking != Thinking::None {
                    thinking = r.thinking;
                }
                let valid = r.content.as_deref().map_err(|e| *e).and_then(|c| parse::parse(Kind::PickElement, c, 3));
                ok += usize::from(valid.is_ok());
                eprintln!(
                    "  {i:>2}/{N} {} ms {}",
                    r.ms,
                    valid.map(|a| a.to_json().to_string()).unwrap_or_else(|e| e.code().to_owned())
                );
            }
            Err(e) => eprintln!("  {i:>2}/{N} {e}"),
        }
    }
    ms.sort_unstable();
    let pass = ok * 20 >= N * 19;
    let thinking = match thinking {
        Thinking::Tag => "think_tag",
        Thinking::Field => "reasoning_field",
        Thinking::None => "none",
    };
    println!(
        "probe-model: openai={} json_schema={} thinking={thinking} p50_ms={} p95_ms={} json_ok={ok}/{N} {}",
        match compat {
            Ok(()) => "yes".to_owned(),
            Err(e) => format!("no({e})"),
        },
        if json_schema { "yes" } else { "no" },
        percentile(&ms, 50.0),
        percentile(&ms, 95.0),
        if pass { "PASS" } else { "FAIL" }
    );
    pass
}

fn main() -> ExitCode {
    let args: Result<Vec<String>, _> = std::env::args_os().skip(1).map(|a| a.into_string()).collect();
    let Ok(args) = args else {
        eprintln!(
            "teach: argument is not valid Unicode

{USAGE}"
        );
        return ExitCode::from(2);
    };
    let cli = match parse(args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("teach: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let opened =
        Store::open_default().map_err(|e| e.to_string()).and_then(|st| Engine::open(st).map_err(|e| e.message));
    let (engine, events) = match opened {
        Ok(x) => x,
        Err(m) => {
            eprintln!("teach: {m}");
            return ExitCode::from(1);
        }
    };
    let (ui_tx, ui) = mpsc::channel();
    let _responder = console_responder(engine.clone(), events, ui_tx);
    match exec(&engine, cli, &ui) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("teach: {}", e.message);
            for f in &e.fields {
                eprintln!("  {}: {}", f.field, f.code);
            }
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Cli, String> {
        parse(s.split_whitespace().map(String::from).collect())
    }

    #[test]
    fn parses_contract_commands() {
        assert_eq!(
            p("run demo --input a=1 --input b=x=y --trial --corrupt-step 3"),
            Ok(Cli::Run {
                skill: "demo".into(),
                inputs: vec![("a".into(), "1".into()), ("b".into(), "x=y".into())],
                trial: true,
                no_model: false,
                corrupt_step: Some(3),
                inject_dialog_at: None,
            })
        );
        assert_eq!(
            p("skill set demo 2 --approval on"),
            Ok(Cli::SkillSet { skill: "demo".into(), step: 2, approval: Some(true), repeat_safe: None })
        );
        assert_eq!(
            p("config set-model --name m --url https://x/v1"),
            Ok(Cli::ConfigSetModel { url: "https://x/v1".into(), name: "m".into(), allow_plain_http: false })
        );
        assert_eq!(
            p("config set-model --url http://llm.corp/v1 --name m --allow-plain-http"),
            Ok(Cli::ConfigSetModel { url: "http://llm.corp/v1".into(), name: "m".into(), allow_plain_http: true })
        );
        assert_eq!(p("bench skills --mode 2"), Ok(Cli::Bench { dir: "skills".into(), mode: 2 }));
        assert_eq!(p("skill list"), Ok(Cli::SkillList));

        for bad in [
            "",
            "run",
            "run demo --bogus",
            "skill set demo x",
            "skill set demo 1 --approval yes",
            "bench d --mode 4",
            "skill patches d --keep 1 --undo 2",
            "skill list extra",
            "config set-model --url u",
        ] {
            assert!(p(bad).is_err(), "{bad:?} should fail");
        }
    }
}
